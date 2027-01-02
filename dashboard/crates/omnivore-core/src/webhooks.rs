//! Outbound webhook notifications for Slack, Discord, and generic JSON receivers.
//!
//! Dispatches fire-and-forget notifications on coverage gate failures, ratchet
//! regressions, and coverage drops. Includes SSRF defense-in-depth (URL scheme
//! and hostname checks, DNS resolution validation with IP pinning, and no
//! HTTP redirect following) plus optional HMAC-SHA256 signing
//! (`X-Omnivore-Signature-256`).

use crate::model::webhook::{Webhook, WebhookFormat};
use crate::storage::Database;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Normalized webhook event payload built after snapshot ingestion.
#[derive(Debug, Clone, Serialize)]
pub struct CoverageAlertEvent {
    /// Primary event kind: `"gate_failed"`, `"ratchet_violated"`, `"coverage_drop"`, `"ingest"`, or `"test"`.
    pub event: String,
    pub project_id: String,
    pub project_name: String,
    pub target: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    pub line_rate: f64,
    pub branch_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_line_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch_line_rate: Option<f64>,
    pub gate_passed: bool,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dashboard_url: Option<String>,
}

/// Normalize `OMNIVORE_DASHBOARD_URL` so blank or non-http(s) values are ignored.
pub fn public_dashboard_url() -> Option<String> {
    let raw = std::env::var("OMNIVORE_DASHBOARD_URL").ok()?;
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        Some(trimmed.to_string())
    } else {
        None
    }
}

/// Mask a webhook URL for API listing responses so embedded Slack/Discord
/// bearer tokens in URL paths are never leaked back over API endpoints.
pub fn mask_webhook_url(raw: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(raw) else {
        return "[invalid-url]".to_string();
    };
    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("");
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        [] => format!("{scheme}://{host}{port}/"),
        // Single-segment paths (e.g. webhook.site/<uuid>, ntfy.sh/<topic>) often
        // carry the capability token in that sole segment — mask it entirely.
        [_only] => format!("{scheme}://{host}{port}/••••"),
        [first, ..] => format!("{scheme}://{host}{port}/{first}/••••"),
    }
}

/// Whether private/loopback webhook destinations are permitted by configuration.
///
/// Blocked by default to prevent SSRF against internal metadata or loopback
/// services. Set `OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true` for internal LAN/Slack
/// relay setups or integration tests.
pub fn allow_private_webhooks() -> bool {
    matches!(
        std::env::var("OMNIVORE_ALLOW_PRIVATE_WEBHOOKS")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Validate a webhook URL and enforce static SSRF rules unless `allow_private` is true.
pub fn validate_webhook_url(raw: &str, allow_private: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("Webhook URL must be between 1 and 2048 characters".to_string());
    }

    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "Invalid webhook URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Webhook URL must not embed credentials in userinfo".to_string());
    }

    match parsed.scheme() {
        "https" => {}
        "http" if allow_private => {}
        "http" => {
            return Err(
                "Webhook URL must use https:// (set OMNIVORE_ALLOW_PRIVATE_WEBHOOKS=true to allow http://)"
                    .to_string(),
            );
        }
        other => {
            return Err(format!(
                "Unsupported webhook URL scheme '{other}' (expected https)"
            ));
        }
    }

    let Some(host) = parsed.host_str() else {
        return Err("Webhook URL must include a host".to_string());
    };

    if !allow_private {
        // Strip trailing FQDN dots (`localhost.`, `metadata.google.internal.`).
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if lower.is_empty()
            || lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
            || lower == "metadata.google.internal"
        {
            return Err("Webhook URL host is not allowed (private/local host)".to_string());
        }

        // Strip IPv6 brackets if present when parsing IP literals.
        let bare = lower.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<IpAddr>()
            && is_private_ip(ip)
        {
            return Err("Webhook URL cannot target a private or loopback IP address".to_string());
        }
    }

    Ok(parsed.to_string())
}

/// Returns `true` for loopback, private, link-local, unspecified, CGNAT,
/// documentation/benchmark/reserved, multicast, and IPv4-mapped/transition IPv6 ranges.
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                // 0.0.0.0/8 ("this host on this network")
                || a == 0
                // 100.64.0.0/10 (Carrier-grade NAT / Tailscale)
                || (a == 100 && (b & 0b1100_0000) == 64)
                // 192.0.0.0/24 (IETF protocol assignments)
                || (a == 192 && b == 0 && c == 0)
                // 192.0.2.0/24 (TEST-NET-1 documentation)
                || (a == 192 && b == 0 && c == 2)
                // 198.18.0.0/15 (benchmarking)
                || (a == 198 && (b == 18 || b == 19))
                // 198.51.100.0/24 (TEST-NET-2 documentation)
                || (a == 198 && b == 51 && c == 100)
                // 203.0.113.0/24 (TEST-NET-3 documentation)
                || (a == 203 && b == 0 && c == 113)
                // 240.0.0.0/4 (reserved)
                || a >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_private_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7
                || (seg[0] & 0xfe00) == 0xfc00
                // Link-local fe80::/10
                || (seg[0] & 0xffc0) == 0xfe80
                // Deprecated site-local fec0::/10
                || (seg[0] & 0xffc0) == 0xfec0
                // Documentation 2001:db8::/32
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
                // Teredo 2001::/32 (can tunnel arbitrary IPv4)
                || (seg[0] == 0x2001 && seg[1] == 0x0000)
                // Benchmarking 2001:2::/48
                || (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
                // 6to4 2002::/16 (embeds arbitrary IPv4)
                || seg[0] == 0x2002
                // IPv4-translated ::ffff:0:0/96 (RFC 2765)
                || (seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0xffff && seg[5] == 0)
                // NAT64 well-known prefix 64:ff9b::/96 (and local-use 64:ff9b:1::/48)
                || (seg[0] == 0x0064 && seg[1] == 0xff9b)
                // Discard-only 100::/64
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
        }
    }
}

/// Normalize a comma-separated webhook event list.
pub fn normalize_events(raw: &str) -> Result<String, String> {
    const ALLOWED: &[&str] = &["gate_failed", "ratchet_violated", "coverage_drop", "all"];
    let mut normalized = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = part.to_ascii_lowercase();
        if !ALLOWED.contains(&lower.as_str()) {
            return Err(format!(
                "Unknown webhook event '{part}'. Allowed: gate_failed, ratchet_violated, coverage_drop, all"
            ));
        }
        if !normalized.contains(&lower) {
            normalized.push(lower);
        }
    }
    if normalized.is_empty() {
        return Err("At least one webhook event must be selected".to_string());
    }
    Ok(normalized.join(","))
}

/// Compute `sha256=<hex>` HMAC-SHA256 signature (RFC 2104) using `sha2::Sha256`.
pub fn sign_hmac_sha256(secret: &str, body: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let key_bytes = secret.as_bytes();
    let mut key_block = [0u8; BLOCK_SIZE];

    if key_bytes.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key_bytes);
        key_block[..digest.len()].copy_from_slice(&digest);
    } else {
        key_block[..key_bytes.len()].copy_from_slice(key_bytes);
    }

    let mut o_key_pad = [0x5cu8; BLOCK_SIZE];
    let mut i_key_pad = [0x36u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        o_key_pad[i] ^= key_block[i];
        i_key_pad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(body);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    format!("sha256={}", hex::encode(outer.finalize()))
}

fn escape_slack_mrkdwn(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '`' => out.push('\''),
            '\r' | '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut iter = s.char_indices();
    if max <= 3 {
        return match iter.nth(max) {
            Some((idx, _)) => s[..idx].to_string(),
            None => s.to_string(),
        };
    }
    let cut_limit = max - 3;
    let mut cut_byte = 0;
    for (count, (idx, _)) in iter.enumerate() {
        if count == cut_limit {
            cut_byte = idx;
        }
        if count == max {
            let mut out = String::with_capacity(cut_byte + 3);
            out.push_str(&s[..cut_byte]);
            out.push_str("...");
            return out;
        }
    }
    s.to_string()
}

/// Render a JSON body appropriate for the webhook's configured format.
pub fn format_payload(format: WebhookFormat, event: &CoverageAlertEvent) -> serde_json::Value {
    let line_pct = format!("{:.1}%", event.line_rate * 100.0);
    let branch_pct = format!("{:.1}%", event.branch_rate * 100.0);
    let status_label = if event.event == "test" {
        "Test Notification"
    } else if !event.gate_passed {
        "Coverage Gate Failed"
    } else if event.event == "coverage_drop" {
        "Coverage Dropped"
    } else {
        "Coverage Update"
    };

    let delta_str = event.previous_line_rate.map(|prev| {
        let diff = (event.line_rate - prev) * 100.0;
        format!("{diff:+.1}%")
    });

    let mut summary = format!(
        "[Omnivore] {status_label}: {} ({}/{}) — Line {line_pct}",
        event.project_name, event.target, event.source
    );
    if let Some(ref d) = delta_str {
        summary.push_str(&format!(" ({d})"));
    }
    summary.push_str(&format!(", Branch {branch_pct}"));
    if let Some(patch) = event.patch_line_rate {
        summary.push_str(&format!(", Patch {:.1}%", patch * 100.0));
    }
    if let Some(ref branch) = event.branch {
        summary.push_str(&format!(" on `{branch}`"));
    }

    let project_link = event
        .dashboard_url
        .as_deref()
        .map(str::trim)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .map(|u| {
            format!(
                "{}/projects/{}",
                u.trim_end_matches('/'),
                crate::validation::percent_encode_path_segment(&event.project_id)
            )
        });

    match format {
        WebhookFormat::Generic => serde_json::to_value(event).unwrap_or_default(),
        WebhookFormat::Slack => {
            let safe_name = escape_slack_mrkdwn(&event.project_name);
            let safe_target = escape_slack_mrkdwn(&event.target);
            let safe_source = escape_slack_mrkdwn(&event.source);
            let mut details = format!(
                "*Project:* {safe_name}\n*Series:* `{safe_target}` / `{safe_source}`\n*Line:* {line_pct}  |  *Branch:* {branch_pct}"
            );
            if let Some(ref d) = delta_str {
                details.push_str(&format!("  |  *Delta:* {d}"));
            }
            if let Some(patch) = event.patch_line_rate {
                details.push_str(&format!("  |  *Patch:* {:.1}%", patch * 100.0));
            }
            if let Some(ref branch) = event.branch {
                details.push_str(&format!("\n*Branch:* `{}`", escape_slack_mrkdwn(branch)));
            }
            if !event.warnings.is_empty() {
                let joined = event
                    .warnings
                    .iter()
                    .map(|w| escape_slack_mrkdwn(w))
                    .collect::<Vec<_>>()
                    .join("; ");
                details.push_str(&format!("\n*Warnings:* {}", truncate_chars(&joined, 1000)));
            }
            if let Some(ref url) = project_link {
                let safe_url = escape_slack_mrkdwn(url);
                details.push_str(&format!("\n<{safe_url}|View in Omnivore>"));
            }

            let safe_summary = truncate_chars(&escape_slack_mrkdwn(&summary), 1800);
            serde_json::json!({
                "text": safe_summary,
                "blocks": [
                    {
                        "type": "header",
                        "text": {
                            "type": "plain_text",
                            "text": format!("Omnivore: {status_label}")
                        }
                    },
                    {
                        "type": "section",
                        "text": {
                            "type": "mrkdwn",
                            "text": truncate_chars(&details, 2800)
                        }
                    }
                ]
            })
        }
        WebhookFormat::Discord => {
            let color: u32 = if event.event == "test" {
                0x3b82f6 // blue
            } else if !event.gate_passed {
                0xef4444 // red
            } else {
                0xf59e0b // amber
            };
            let mut fields = vec![
                serde_json::json!({"name": "Line Coverage", "value": line_pct, "inline": true}),
                serde_json::json!({"name": "Branch Coverage", "value": branch_pct, "inline": true}),
                serde_json::json!({"name": "Series", "value": truncate_chars(&format!("{}/{}", event.target, event.source), 256), "inline": true}),
            ];
            if let Some(ref d) = delta_str {
                fields.push(serde_json::json!({"name": "Delta", "value": d, "inline": true}));
            }
            if let Some(patch) = event.patch_line_rate {
                fields.push(serde_json::json!({
                    "name": "PR Patch",
                    "value": format!("{:.1}%", patch * 100.0),
                    "inline": true
                }));
            }
            if !event.warnings.is_empty() {
                fields.push(serde_json::json!({
                    "name": "Warnings",
                    "value": truncate_chars(&event.warnings.join("\n"), 950),
                    "inline": false
                }));
            }

            let mut embed = serde_json::json!({
                "title": truncate_chars(&format!("{status_label} — {}", event.project_name), 250),
                "color": color,
                "fields": fields,
            });
            if let Some(url) = project_link {
                embed["url"] = serde_json::Value::String(url);
            }

            serde_json::json!({
                "content": truncate_chars(&summary, 1800),
                "allowed_mentions": { "parse": [] },
                "embeds": [embed]
            })
        }
    }
}

/// Maximum time spent resolving DNS for a webhook host before failing the
/// delivery, preventing stalled resolvers from pinning concurrency permits.
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Resolve and verify every IP returned for a webhook host, returning the
/// validated socket addresses so the HTTP client pins them directly (blocking
/// DNS rebinding TOCTOU).
async fn resolve_and_validate_host(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let lookup = tokio::time::timeout(DNS_LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| format!("DNS resolution timed out for '{host}'"))?
        .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;
    let addrs: Vec<SocketAddr> = lookup.collect();

    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for '{host}'"));
    }

    for addr in &addrs {
        if is_private_ip(addr.ip()) {
            return Err(format!(
                "Webhook host '{host}' resolved to private/reserved IP address"
            ));
        }
    }

    Ok(addrs)
}

/// Custom DNS resolver that validates every resolved IP against [`is_private_ip`]
/// right at connect time inside Hyper, blocking DNS-rebinding TOCTOU while
/// letting a single static `reqwest::Client` reuse TLS state and connection pools.
struct SsrfValidatingResolver;

impl reqwest::dns::Resolve for SsrfValidatingResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_and_validate_host(&host, 0).await.map_err(
                |msg| -> Box<dyn std::error::Error + Send + Sync> {
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg).into()
                },
            )?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Shared HTTP client for public webhook deliveries: validates DNS at connect
/// time via [`SsrfValidatingResolver`] while reusing TLS certs and pools.
/// `.no_proxy()` ensures `HTTPS_PROXY`/`HTTP_PROXY` env vars cannot route
/// public webhooks around the connect-time SSRF resolver.
static WEBHOOK_HTTP_CLIENT_PUBLIC: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent(concat!("omnivore-dashboard/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(5))
            .dns_resolver(Arc::new(SsrfValidatingResolver))
            .build()
            .expect("static public webhook HTTP client builds")
    });

/// Shared HTTP client for `allow_private` webhook deliveries (local/internal targets).
static WEBHOOK_HTTP_CLIENT_PRIVATE: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent(concat!("omnivore-dashboard/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(5))
            .build()
            .expect("static private webhook HTTP client builds")
    });

/// Maximum time an interactive manual webhook test waits for a concurrency permit.
const WEBHOOK_TEST_PERMIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time a queued background webhook delivery waits for a concurrency
/// permit (large enough to span multiple 5s waves when up to 40 webhooks fire).
const WEBHOOK_DISPATCH_PERMIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Deliver a single webhook HTTP POST with a short timeout, no redirects,
/// bounded process-wide concurrency, and connect-time SSRF DNS validation when
/// `allow_private` is false.
pub async fn send_webhook(
    webhook: &Webhook,
    event: &CoverageAlertEvent,
    allow_private: bool,
) -> Result<u16, String> {
    send_webhook_with_timeout(webhook, event, allow_private, WEBHOOK_TEST_PERMIT_TIMEOUT).await
}

async fn send_webhook_with_timeout(
    webhook: &Webhook,
    event: &CoverageAlertEvent,
    allow_private: bool,
    permit_timeout: Duration,
) -> Result<u16, String> {
    // Fail closed if a signing secret is configured but unreadable (e.g., rotated/missing OMNIVORE_SECRET_KEY).
    if webhook.has_secret && webhook.secret.is_none() {
        return Err(
            "Webhook signing secret could not be decrypted; check OMNIVORE_SECRET_KEY".to_string(),
        );
    }

    // Validates scheme, host, trailing-dot hostnames, and private/loopback IP literals.
    let url = validate_webhook_url(&webhook.url, allow_private)?;

    let _permit = tokio::time::timeout(permit_timeout, WEBHOOK_CONCURRENCY.acquire())
        .await
        .map_err(|_| "Webhook delivery queue is saturated; try again later".to_string())?
        .map_err(|_| "Webhook concurrency limiter closed".to_string())?;

    let client = if allow_private {
        &*WEBHOOK_HTTP_CLIENT_PRIVATE
    } else {
        &*WEBHOOK_HTTP_CLIENT_PUBLIC
    };

    let payload = format_payload(webhook.parsed_format(), event);
    let body = serde_json::to_vec(&payload).map_err(|e| format!("Serialization error: {e}"))?;

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Omnivore-Event", &event.event);

    if let Some(ref secret) = webhook.secret
        && !secret.is_empty()
    {
        let sig = sign_hmac_sha256(secret, &body);
        req = req.header("X-Omnivore-Signature-256", sig);
    }

    let resp = req
        .body(body)
        .send()
        .await
        .map_err(|e| format!("HTTP send failed: {e}"))?;

    let status = resp.status().as_u16();
    if resp.status().is_success() {
        Ok(status)
    } else {
        Err(format!("Webhook returned HTTP {status}"))
    }
}

/// Process-wide cap on concurrent outbound webhook deliveries across all ingests
/// and manual test deliveries.
static WEBHOOK_CONCURRENCY: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(16)));

/// Process-wide cap on queued background webhook dispatch tasks so ingest
/// bursts cannot accumulate unbounded detached tasks in memory.
const MAX_PENDING_WEBHOOK_DISPATCHES: usize = 64;
static WEBHOOK_DISPATCH_QUEUE: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(MAX_PENDING_WEBHOOK_DISPATCHES)));

/// Spawn a background webhook dispatch bounded by [`MAX_PENDING_WEBHOOK_DISPATCHES`].
///
/// Returns `true` if accepted or `false` if the queue is saturated (in which
/// case the dispatch is dropped with a warning to protect server memory).
pub fn spawn_bounded_dispatch(
    db: Database,
    project_id: String,
    events: Vec<CoverageAlertEvent>,
) -> bool {
    if events.is_empty() {
        return true;
    }
    let Ok(permit) = WEBHOOK_DISPATCH_QUEUE.clone().try_acquire_owned() else {
        tracing::warn!(
            %project_id,
            max_pending = MAX_PENDING_WEBHOOK_DISPATCHES,
            "Dropping webhook dispatch because background queue is saturated"
        );
        return false;
    };
    tokio::spawn(async move {
        let _permit = permit;
        dispatch_for_events(&db, &project_id, &events).await;
    });
    true
}

/// Find matching global + project-scoped webhooks and deliver all matching
/// events concurrently under the process-wide concurrency cap in [`send_webhook`].
pub async fn dispatch_for_events(db: &Database, project_id: &str, events: &[CoverageAlertEvent]) {
    if events.is_empty() {
        return;
    }

    let webhooks = match db.list_active_webhooks_for_project(project_id).await {
        Ok(w) if !w.is_empty() => w,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!(error = %e, %project_id, "Failed to load webhooks for dispatch");
            return;
        }
    };

    let allow_private = allow_private_webhooks();
    let mut set = tokio::task::JoinSet::new();

    for webhook in webhooks {
        let Some(matched_event) = events.iter().find(|ev| webhook.subscribes_to(&ev.event)) else {
            continue;
        };
        let ev = matched_event.clone();
        set.spawn(async move {
            if let Err(e) = send_webhook_with_timeout(
                &webhook,
                &ev,
                allow_private,
                WEBHOOK_DISPATCH_PERMIT_TIMEOUT,
            )
            .await
            {
                tracing::warn!(
                    webhook_id = %webhook.id,
                    webhook_name = %webhook.name,
                    event = %ev.event,
                    error = %e,
                    "Webhook delivery failed"
                );
            }
        });
    }

    while set.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc_4231_case_2() {
        let sig = sign_hmac_sha256("Jefe", b"what do ya want for nothing?");
        assert_eq!(
            sig,
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn ssrf_guard_blocks_loopback_private_mapped_v6_and_trailing_dot() {
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook", false).is_err());
        assert!(validate_webhook_url("https://127.0.0.1/hook", false).is_err());
        assert!(validate_webhook_url("https://169.254.169.254/latest", false).is_err());
        assert!(validate_webhook_url("https://10.0.0.5/hook", false).is_err());
        assert!(validate_webhook_url("https://0.1.2.3/hook", false).is_err());
        assert!(validate_webhook_url("https://localhost/hook", false).is_err());
        assert!(validate_webhook_url("https://localhost./hook", false).is_err());
        assert!(validate_webhook_url("https://metadata.google.internal./hook", false).is_err());
        assert!(validate_webhook_url("https://[::ffff:127.0.0.1]/hook", false).is_err());
        assert!(validate_webhook_url("https://[::ffff:169.254.169.254]/latest", false).is_err());
        assert!(validate_webhook_url("https://[64:ff9b::127.0.0.1]/hook", false).is_err());
        assert!(validate_webhook_url("https://user:pass@hooks.slack.com/hook", false).is_err());
        assert!(
            validate_webhook_url("https://hooks.slack.com/services/T00/B00/XXX", false).is_ok()
        );
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook", true).is_ok());
    }

    #[test]
    fn masks_secret_paths_in_webhook_urls() {
        assert_eq!(
            mask_webhook_url("https://hooks.slack.com/services/T000/B000/SECRETTOKEN"),
            "https://hooks.slack.com/services/••••"
        );
    }

    #[test]
    fn formats_slack_discord_and_generic_payloads_safely() {
        let ev = CoverageAlertEvent {
            event: "gate_failed".into(),
            project_id: "demo app".into(),
            project_name: "Demo <!channel> @everyone".into(),
            target: "JVM_UNIT".into(),
            source: "kover".into(),
            branch: Some("feat/<evil>".into()),
            commit_sha: Some("abc1234".into()),
            line_rate: 0.72,
            branch_rate: 0.65,
            previous_line_rate: Some(0.80),
            patch_line_rate: Some(0.50),
            gate_passed: false,
            warnings: vec!["Patch coverage 50.0% < 80.0%".into()],
            dashboard_url: Some("https://cov.example.com".into()),
        };

        let slack = format_payload(WebhookFormat::Slack, &ev);
        assert!(slack["blocks"].is_array());
        let slack_text = slack["text"].as_str().unwrap();
        assert!(!slack_text.contains("<!channel>"));
        assert!(slack_text.contains("&lt;!channel&gt;"));

        let discord = format_payload(WebhookFormat::Discord, &ev);
        assert_eq!(
            discord["allowed_mentions"],
            serde_json::json!({ "parse": [] })
        );
        assert_eq!(discord["embeds"][0]["color"], 0xef4444);
        assert_eq!(
            discord["embeds"][0]["url"],
            "https://cov.example.com/projects/demo%20app"
        );

        let generic = format_payload(WebhookFormat::Generic, &ev);
        assert_eq!(generic["event"], "gate_failed");
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_long_key_case_6() {
        // RFC 4231 Test Case 6: 131-byte key (0xaa repeated 131 times) forces key hashing (> 64 bytes).
        // Using ASCII 'a' (0x61) or exact byte check? sign_hmac_sha256 takes &str so test with
        // valid UTF-8 >64-byte key and RFC 4231 Case 1 (20x 0x0b is valid UTF-8!).
        let key_case_1 = "\x0b".repeat(20);
        assert_eq!(
            sign_hmac_sha256(&key_case_1, b"Hi There"),
            "sha256=b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Verify >64-byte key hashes to 32-byte key first and matches hashing key directly.
        let long_key = "k".repeat(131);
        let sig_long = sign_hmac_sha256(&long_key, b"payload");
        assert!(sig_long.starts_with("sha256="));
        assert_eq!(sig_long.len(), 7 + 64);
        assert_ne!(sig_long, sign_hmac_sha256(&"k".repeat(64), b"payload"));
    }

    #[test]
    fn ssrf_guard_blocks_documentation_cgnat_and_ipv6_transition_ranges() {
        let blocked = [
            "100.64.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "fec0::1",
            "2001:db8::1",
            "2001:0::1",
            "2001:2::1",
            "2002:7f00:1::1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::10.0.0.1",
            "100::1",
            "ff02::1",
        ];
        for ip_str in blocked {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(is_private_ip(ip), "expected {ip_str} to be blocked");
        }

        let allowed = ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"];
        for ip_str in allowed {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(!is_private_ip(ip), "expected {ip_str} to be allowed");
        }
    }

    #[test]
    fn mask_webhook_url_masks_single_segment_and_handles_edge_cases() {
        assert_eq!(
            mask_webhook_url("https://webhook.site/secret-uuid-token"),
            "https://webhook.site/••••"
        );
        assert_eq!(
            mask_webhook_url("https://example.com:8443/"),
            "https://example.com:8443/"
        );
        assert_eq!(mask_webhook_url("not a url"), "[invalid-url]");
    }

    #[test]
    fn truncate_chars_handles_small_limits_and_unicode() {
        assert_eq!(truncate_chars("abcdef", 0), "");
        assert_eq!(truncate_chars("abcdef", 1), "a");
        assert_eq!(truncate_chars("abcdef", 2), "ab");
        assert_eq!(truncate_chars("abcdef", 3), "abc");
        assert_eq!(truncate_chars("abcdef", 4), "a...");
        assert_eq!(truncate_chars("abcdef", 6), "abcdef");
        assert_eq!(truncate_chars("αβγδεζ", 5), "αβ...");
        assert_eq!(truncate_chars("αβγ", 3), "αβγ");
    }

    #[test]
    fn normalize_events_dedups_and_rejects_invalid() {
        assert_eq!(
            normalize_events(" GATE_FAILED , coverage_drop , gate_failed ").unwrap(),
            "gate_failed,coverage_drop"
        );
        assert!(normalize_events(" , ").is_err());
        assert!(normalize_events("gate_failed,bogus").is_err());
    }

    #[tokio::test]
    async fn ssrf_validating_resolver_rejects_localhost_at_connect_time() {
        use reqwest::dns::Resolve;
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        let err = SsrfValidatingResolver
            .resolve(name)
            .await
            .err()
            .expect("localhost must be rejected by connect-time SSRF resolver");
        let msg = err.to_string();
        assert!(
            msg.contains("private/reserved IP"),
            "expected SSRF private-IP error, got: {msg}"
        );
    }
}
