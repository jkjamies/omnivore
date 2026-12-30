//! Outbound webhook notifications for Slack, Discord, and generic JSON receivers.
//!
//! Dispatches fire-and-forget notifications on coverage gate failures, ratchet
//! regressions, and coverage drops. Includes URL validation with SSRF guards
//! and optional HMAC-SHA256 request signing (`X-Omnivore-Signature-256`).

use crate::model::webhook::{Webhook, WebhookFormat};
use crate::storage::Database;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::time::Duration;

/// Normalized webhook event payload built after snapshot ingestion.
#[derive(Debug, Clone, Serialize)]
pub struct CoverageAlertEvent {
    /// Primary event kind: `"gate_failed"`, `"ratchet_violated"`, `"coverage_drop"`, or `"test"`.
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

/// Validate a webhook URL and enforce SSRF rules unless `allow_private` is true.
pub fn validate_webhook_url(raw: &str, allow_private: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("Webhook URL must be between 1 and 2048 characters".to_string());
    }

    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "Invalid webhook URL".to_string())?;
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
        let lower = host.to_ascii_lowercase();
        if lower == "localhost"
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

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                // Carrier-grade NAT 100.64.0.0/10
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7 or link-local fe80::/10
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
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
        .map(|u| format!("{}/projects/{}", u.trim_end_matches('/'), event.project_id));

    match format {
        WebhookFormat::Generic => serde_json::to_value(event).unwrap_or_default(),
        WebhookFormat::Slack => {
            let mut details = format!(
                "*Project:* {}\n*Series:* `{}` / `{}`\n*Line:* {}  |  *Branch:* {}",
                event.project_name, event.target, event.source, line_pct, branch_pct
            );
            if let Some(ref d) = delta_str {
                details.push_str(&format!("  |  *Delta:* {d}"));
            }
            if let Some(patch) = event.patch_line_rate {
                details.push_str(&format!("  |  *Patch:* {:.1}%", patch * 100.0));
            }
            if !event.warnings.is_empty() {
                details.push_str(&format!("\n*Warnings:* {}", event.warnings.join("; ")));
            }
            if let Some(ref url) = project_link {
                details.push_str(&format!("\n<{url}|View in Omnivore>"));
            }

            serde_json::json!({
                "text": summary,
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
                            "text": details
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
                serde_json::json!({"name": "Series", "value": format!("{}/{}", event.target, event.source), "inline": true}),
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
                    "value": event.warnings.join("\n"),
                    "inline": false
                }));
            }

            let mut embed = serde_json::json!({
                "title": format!("{status_label} — {}", event.project_name),
                "color": color,
                "fields": fields,
            });
            if let Some(url) = project_link {
                embed["url"] = serde_json::Value::String(url);
            }

            serde_json::json!({
                "content": summary,
                "embeds": [embed]
            })
        }
    }
}

/// Deliver a single webhook HTTP POST with a short timeout.
pub async fn send_webhook(
    webhook: &Webhook,
    event: &CoverageAlertEvent,
    allow_private: bool,
) -> Result<u16, String> {
    let url = validate_webhook_url(&webhook.url, allow_private)?;
    let payload = format_payload(webhook.parsed_format(), event);
    let body = serde_json::to_vec(&payload).map_err(|e| format!("Serialization error: {e}"))?;

    let mut req = crate::http_client()
        .post(&url)
        .timeout(Duration::from_secs(5))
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

/// Find matching global + project-scoped webhooks and deliver all matching events.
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

    for webhook in webhooks {
        // Send the highest-priority matching event once per webhook per ingest so a
        // single ingest that triggers both `ratchet_violated` and `gate_failed`
        // doesn't double-ping the same Slack channel.
        let Some(matched_event) = events.iter().find(|ev| webhook.subscribes_to(&ev.event)) else {
            continue;
        };

        if let Err(e) = send_webhook(&webhook, matched_event, allow_private).await {
            tracing::warn!(
                webhook_id = %webhook.id,
                webhook_name = %webhook.name,
                event = %matched_event.event,
                error = %e,
                "Webhook delivery failed"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc_4231_case_2() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let sig = sign_hmac_sha256("Jefe", b"what do ya want for nothing?");
        assert_eq!(
            sig,
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn ssrf_guard_blocks_loopback_and_private_ips() {
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook", false).is_err());
        assert!(validate_webhook_url("https://127.0.0.1/hook", false).is_err());
        assert!(validate_webhook_url("https://169.254.169.254/latest", false).is_err());
        assert!(validate_webhook_url("https://10.0.0.5/hook", false).is_err());
        assert!(validate_webhook_url("https://localhost/hook", false).is_err());
        assert!(
            validate_webhook_url("https://hooks.slack.com/services/T00/B00/XXX", false).is_ok()
        );
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook", true).is_ok());
    }

    #[test]
    fn formats_slack_discord_and_generic_payloads() {
        let ev = CoverageAlertEvent {
            event: "gate_failed".into(),
            project_id: "demo".into(),
            project_name: "Demo".into(),
            target: "JVM_UNIT".into(),
            source: "kover".into(),
            branch: Some("feat/x".into()),
            commit_sha: Some("abc1234".into()),
            line_rate: 0.72,
            branch_rate: 0.65,
            previous_line_rate: Some(0.80),
            patch_line_rate: Some(0.50),
            gate_passed: false,
            warnings: vec!["Patch coverage 50.0% is below minimum threshold 80.0%".into()],
            dashboard_url: Some("https://cov.example.com".into()),
        };

        let slack = format_payload(WebhookFormat::Slack, &ev);
        assert!(slack["blocks"].is_array());
        assert!(slack["text"].as_str().unwrap().contains("72.0%"));

        let discord = format_payload(WebhookFormat::Discord, &ev);
        assert!(discord["embeds"].is_array());
        assert_eq!(discord["embeds"][0]["color"], 0xef4444);

        let generic = format_payload(WebhookFormat::Generic, &ev);
        assert_eq!(generic["event"], "gate_failed");
        assert_eq!(generic["project_id"], "demo");
    }
}
