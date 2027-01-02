//! Rate limiting for the ingest endpoint.
//!
//! Ingest auto-creates a project for any `project_id` it has not seen, with no
//! ceiling on how often. On an open instance that is unbounded row creation
//! from an unauthenticated endpoint; even with API keys, a leaked key can fill
//! the disk. Coverage uploads are a CI-shaped workload — a handful per minute
//! at most — so a limit costs legitimate users nothing.
//!
//! A fixed-window counter per client, held in memory. Deliberately not a
//! distributed or persistent limiter: this is one process with a SQLite file,
//! and the goal is to bound accidental or casual abuse, not to survive a
//! determined attacker with many source addresses.

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Requests allowed per window, per client.
const DEFAULT_MAX_REQUESTS: u32 = 60;
const DEFAULT_AUTH_MAX_REQUESTS: u32 = 30;
const DEFAULT_WEBHOOK_TEST_MAX_REQUESTS: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);

/// Cap on tracked clients per subsystem limiter, so a flood on one endpoint
/// cannot exhaust memory or starve another subsystem's client table.
const MAX_TRACKED_CLIENTS: usize = 10_000;
/// Cap on stored client-key length to prevent memory bloat from long headers.
const MAX_CLIENT_KEY_LEN: usize = 64;
/// Minimum interval between full expired-bucket sweeps under normal load.
const PRUNE_INTERVAL: Duration = Duration::from_secs(30);
/// Minimum interval between repeated capacity-warning log lines.
const CAPACITY_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Ready-to-return `429 Too Many Requests` error with an RFC 9110 `Retry-After`
/// delay in seconds.
#[derive(Debug, Clone)]
pub struct RateLimitExceeded {
    pub retry_after_secs: u64,
    pub message: String,
}

impl IntoResponse for RateLimitExceeded {
    fn into_response(self) -> Response {
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, self.retry_after_secs.to_string())],
            self.message,
        )
            .into_response()
    }
}

/// Independent rate-limiter namespaces so a flood on an unauthenticated endpoint
/// (e.g. `hotspots.md` or `/auth/callback`) cannot fill the client table and
/// lock out CI uploads or `/mcp` requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitBucket {
    Ingest,
    Mcp,
    Hotspots,
    WebhookTest,
    Auth,
}

struct RateLimiterState {
    buckets: HashMap<String, Bucket>,
    last_pruned: Instant,
    last_capacity_warn: Option<Instant>,
}

/// Fixed-window in-memory rate limiter with a bounded client table.
pub struct RateLimiter {
    state: Mutex<RateLimiterState>,
    max_clients: usize,
}

impl RateLimiter {
    pub fn new(max_clients: usize) -> Self {
        Self {
            state: Mutex::new(RateLimiterState {
                buckets: HashMap::new(),
                last_pruned: Instant::now(),
                last_capacity_warn: None,
            }),
            max_clients,
        }
    }

    pub fn check_n(&self, client: &str, limit: u32, cost: u32) -> Result<(), (StatusCode, String)> {
        self.check_n_detailed(client, limit, cost)
            .map_err(|e| (StatusCode::TOO_MANY_REQUESTS, e.message))
    }

    pub fn check_n_detailed(
        &self,
        client: &str,
        limit: u32,
        cost: u32,
    ) -> Result<(), RateLimitExceeded> {
        if limit == 0 || cost == 0 {
            return Ok(());
        }

        let Ok(mut state) = self.state.lock() else {
            // A poisoned lock must not take ingest down with it.
            return Ok(());
        };

        let key = truncate_client_key(client);
        let now = Instant::now();
        let elapsed_since_prune = now.duration_since(state.last_pruned);
        if elapsed_since_prune >= PRUNE_INTERVAL
            || (state.buckets.len() >= self.max_clients
                && elapsed_since_prune >= Duration::from_secs(1))
        {
            state
                .buckets
                .retain(|_, b| now.duration_since(b.window_started) < WINDOW);
            state.last_pruned = now;
        }

        if let Some(bucket) = state.buckets.get_mut(key) {
            if now.duration_since(bucket.window_started) >= WINDOW {
                bucket.window_started = now;
                bucket.count = 0;
            }
            let next = bucket.count.saturating_add(cost);
            if next > limit {
                let remaining = WINDOW
                    .saturating_sub(now.duration_since(bucket.window_started))
                    .as_secs()
                    .max(1);
                tracing::warn!(client = %key, count = next, "Rate limit exceeded");
                return Err(RateLimitExceeded {
                    retry_after_secs: remaining,
                    message: format!("Rate limit exceeded: more than {limit} requests per minute"),
                });
            }
            bucket.count = next;
            return Ok(());
        }

        if state.buckets.len() >= self.max_clients {
            // Under a broad distributed flood, fail closed rather than
            // letting every unseen client bypass rate limits for the window.
            let should_warn = state
                .last_capacity_warn
                .is_none_or(|t| now.duration_since(t) >= CAPACITY_WARN_INTERVAL);
            if should_warn {
                state.last_capacity_warn = Some(now);
                tracing::warn!(
                    max_clients = self.max_clients,
                    "Rate limiter at capacity; rejecting unseen clients until window expires"
                );
            }
            return Err(RateLimitExceeded {
                retry_after_secs: 10,
                message: "Rate limiter is temporarily at capacity; retry shortly".to_string(),
            });
        }

        if cost > limit {
            return Err(RateLimitExceeded {
                retry_after_secs: WINDOW.as_secs(),
                message: format!("Rate limit exceeded: more than {limit} requests per minute"),
            });
        }

        state.buckets.insert(
            key.to_string(),
            Bucket {
                window_started: now,
                count: cost,
            },
        );

        Ok(())
    }
}

static INGEST_LIMITER: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(MAX_TRACKED_CLIENTS));
static MCP_LIMITER: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(MAX_TRACKED_CLIENTS));
static HOTSPOTS_LIMITER: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(MAX_TRACKED_CLIENTS));
static WEBHOOK_TEST_LIMITER: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(MAX_TRACKED_CLIENTS));
static AUTH_LIMITER: std::sync::LazyLock<RateLimiter> =
    std::sync::LazyLock::new(|| RateLimiter::new(MAX_TRACKED_CLIENTS));

struct Bucket {
    window_started: Instant,
    count: u32,
}

fn truncate_client_key(client: &str) -> &str {
    if client.len() <= MAX_CLIENT_KEY_LEN {
        return client;
    }
    let mut end = MAX_CLIENT_KEY_LEN;
    while end > 0 && !client.is_char_boundary(end) {
        end -= 1;
    }
    &client[..end]
}

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
}

fn max_requests_for(bucket: RateLimitBucket) -> u32 {
    match bucket {
        // `OMNIVORE_INGEST_RATE_LIMIT=0` disables ingest throttling ONLY;
        // other subsystems stay bounded independently.
        RateLimitBucket::Ingest => {
            env_u32("OMNIVORE_INGEST_RATE_LIMIT").unwrap_or(DEFAULT_MAX_REQUESTS)
        }
        RateLimitBucket::Mcp => env_u32("OMNIVORE_MCP_RATE_LIMIT")
            .or_else(|| env_u32("OMNIVORE_INGEST_RATE_LIMIT").filter(|&v| v > 0))
            .unwrap_or(DEFAULT_MAX_REQUESTS),
        RateLimitBucket::Hotspots => {
            env_u32("OMNIVORE_HOTSPOTS_RATE_LIMIT").unwrap_or(DEFAULT_MAX_REQUESTS)
        }
        RateLimitBucket::WebhookTest => DEFAULT_WEBHOOK_TEST_MAX_REQUESTS,
        RateLimitBucket::Auth => DEFAULT_AUTH_MAX_REQUESTS,
    }
}

fn limiter_for(bucket: RateLimitBucket) -> &'static RateLimiter {
    match bucket {
        RateLimitBucket::Ingest => &INGEST_LIMITER,
        RateLimitBucket::Mcp => &MCP_LIMITER,
        RateLimitBucket::Hotspots => &HOTSPOTS_LIMITER,
        RateLimitBucket::WebhookTest => &WEBHOOK_TEST_LIMITER,
        RateLimitBucket::Auth => &AUTH_LIMITER,
    }
}

/// Whether `X-Forwarded-For` should be trusted when deriving client identity.
/// Defaults to `false` so unproxied deployments cannot be spoofed via client headers.
pub fn trust_proxy() -> bool {
    matches!(
        std::env::var("OMNIVORE_TRUST_PROXY")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Check and record `cost` request units against an isolated subsystem limiter,
/// returning a `429` error carrying a `Retry-After` delay on overflow.
pub fn check_bucket(
    bucket: RateLimitBucket,
    client: &str,
    cost: u32,
) -> Result<(), RateLimitExceeded> {
    limiter_for(bucket).check_n_detailed(client, max_requests_for(bucket), cost)
}

/// Check and record a single ingest request from `client`.
pub fn check(client: &str) -> Result<(), (StatusCode, String)> {
    check_n(client, 1)
}

/// Check and record `cost` ingest request units from `client`.
pub fn check_n(client: &str, cost: u32) -> Result<(), (StatusCode, String)> {
    INGEST_LIMITER.check_n(client, max_requests_for(RateLimitBucket::Ingest), cost)
}

/// Check and record a request from `client` against an explicit per-window limit.
pub fn check_with_limit(client: &str, limit: u32) -> Result<(), (StatusCode, String)> {
    INGEST_LIMITER.check_n(client, limit, 1)
}

/// Derive client identity for rate limiting.
///
/// Uses `peer` by default; only honors `X-Forwarded-For` when
/// `OMNIVORE_TRUST_PROXY=true` is configured, taking the **rightmost** valid IP
/// address appended by the trusted proxy rather than the client-controlled
/// leftmost entry.
pub fn client_key(headers: &HeaderMap, peer: Option<IpAddr>) -> String {
    client_key_with_trust(headers, peer, trust_proxy())
}

pub fn client_key_with_trust(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    trust_forwarded: bool,
) -> String {
    if trust_forwarded {
        // Proxies may append a separate `X-Forwarded-For` header line instead
        // of comma-joining onto a client-supplied one (RFC 9110 §5.3). Always
        // inspect from the rightmost header line backward so an earlier
        // client-supplied header can never override the proxy's hop.
        let mut rightmost_token: Option<&str> = None;
        let mut malformed = false;
        for val in headers.get_all("x-forwarded-for").iter().rev() {
            let Ok(s) = val.to_str() else {
                malformed = true;
                break;
            };
            if let Some(tok) = s.rsplit(',').map(str::trim).find(|t| !t.is_empty()) {
                rightmost_token = Some(tok);
                break;
            }
        }
        if !malformed && let Some(ip) = rightmost_token.and_then(|tok| tok.parse::<IpAddr>().ok()) {
            return ip.to_string();
        }
    }
    peer.map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_traffic_under_the_limit() {
        let limiter = RateLimiter::new(100);
        for _ in 0..5 {
            assert!(limiter.check_n("client-a", DEFAULT_MAX_REQUESTS, 1).is_ok());
        }
    }

    #[test]
    fn blocks_traffic_over_the_limit() {
        let limiter = RateLimiter::new(100);
        assert!(limiter.check_n("client-b", 3, 1).is_ok());
        assert!(limiter.check_n("client-b", 3, 1).is_ok());
        assert!(limiter.check_n("client-b", 3, 1).is_ok());
        let blocked = limiter.check_n("client-b", 3, 1);
        assert!(blocked.is_err());
        assert_eq!(blocked.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn batch_cost_counts_all_items() {
        let limiter = RateLimiter::new(100);
        assert!(limiter.check_n("batch-client", 5, 3).is_ok());
        let blocked = limiter.check_n("batch-client", 5, 3);
        assert_eq!(blocked.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn fails_closed_at_client_table_capacity() {
        let limiter = RateLimiter::new(2);
        assert!(limiter.check_n("c1", 10, 1).is_ok());
        assert!(limiter.check_n("c2", 10, 1).is_ok());
        // Existing clients continue to be tracked normally.
        assert!(limiter.check_n("c1", 10, 1).is_ok());
        // Unseen client when table is full must fail closed with 429, not fail open.
        let err = limiter.check_n("c3", 10, 1).unwrap_err();
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn a_zero_limit_disables_the_check() {
        let limiter = RateLimiter::new(100);
        for _ in 0..1000 {
            assert!(limiter.check_n("test-disabled-isolated", 0, 1).is_ok());
        }
    }

    #[test]
    fn ignores_forwarded_for_unless_proxy_trusted_and_uses_rightmost_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "1.2.3.4, 203.0.113.7".parse().unwrap());
        let peer: IpAddr = "10.0.0.1".parse().unwrap();

        // Default (untrusted proxy): ignores spoofed X-Forwarded-For, uses peer IP.
        assert_eq!(
            client_key_with_trust(&headers, Some(peer), false),
            "10.0.0.1"
        );
        // Trusted proxy: uses rightmost valid IP appended by the reverse proxy.
        assert_eq!(
            client_key_with_trust(&headers, Some(peer), true),
            "203.0.113.7"
        );
        // Trusted proxy rejects garbage/oversized non-IP header and falls back to peer.
        let mut bad = HeaderMap::new();
        bad.insert("x-forwarded-for", "not-an-ip-at-all".parse().unwrap());
        assert_eq!(client_key_with_trust(&bad, Some(peer), true), "10.0.0.1");
    }

    #[test]
    fn falls_back_to_peer_address() {
        let headers = HeaderMap::new();
        assert_eq!(
            client_key_with_trust(&headers, Some("198.51.100.4".parse().unwrap()), true),
            "198.51.100.4"
        );
    }

    #[test]
    fn empty_forwarded_for_falls_back_to_peer_or_unknown() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "   ".parse().unwrap());
        assert_eq!(
            client_key_with_trust(&headers, Some("198.51.100.4".parse().unwrap()), true),
            "198.51.100.4"
        );
        assert_eq!(client_key_with_trust(&headers, None, true), "unknown");
    }
}
