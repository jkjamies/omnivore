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

use axum::http::{HeaderMap, StatusCode};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Requests allowed per window, per client.
const DEFAULT_MAX_REQUESTS: u32 = 60;
const WINDOW: Duration = Duration::from_secs(60);

/// Cap on tracked clients, so the limiter cannot itself become the memory leak.
const MAX_TRACKED_CLIENTS: usize = 10_000;
/// Minimum interval between full expired-bucket sweeps under normal load.
const PRUNE_INTERVAL: Duration = Duration::from_secs(30);

struct RateLimiterState {
    buckets: HashMap<String, Bucket>,
    last_pruned: Instant,
}

static STATE: std::sync::LazyLock<Mutex<RateLimiterState>> = std::sync::LazyLock::new(|| {
    Mutex::new(RateLimiterState {
        buckets: HashMap::new(),
        last_pruned: Instant::now(),
    })
});

struct Bucket {
    window_started: Instant,
    count: u32,
}

fn max_requests() -> u32 {
    std::env::var("OMNIVORE_INGEST_RATE_LIMIT")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_MAX_REQUESTS)
}

/// Check and record a request from `client` against the configured env limit.
///
/// `Ok(())` to proceed; `Err` carries a ready-to-return 429. A limit of 0
/// disables the check entirely.
pub fn check(client: &str) -> Result<(), (StatusCode, String)> {
    check_with_limit(client, max_requests())
}

/// Check and record a request from `client` against an explicit per-window limit.
pub fn check_with_limit(client: &str, limit: u32) -> Result<(), (StatusCode, String)> {
    if limit == 0 {
        return Ok(());
    }

    let Ok(mut state) = STATE.lock() else {
        // A poisoned lock must not take ingest down with it.
        return Ok(());
    };

    let now = Instant::now();
    let elapsed_since_prune = now.duration_since(state.last_pruned);
    if elapsed_since_prune >= PRUNE_INTERVAL
        || (state.buckets.len() >= MAX_TRACKED_CLIENTS
            && elapsed_since_prune >= Duration::from_secs(1))
    {
        state
            .buckets
            .retain(|_, b| now.duration_since(b.window_started) < WINDOW);
        state.last_pruned = now;
    }

    if let Some(bucket) = state.buckets.get_mut(client) {
        if now.duration_since(bucket.window_started) >= WINDOW {
            bucket.window_started = now;
            bucket.count = 0;
        }
        bucket.count = bucket.count.saturating_add(1);
        if bucket.count > limit {
            tracing::warn!(%client, count = bucket.count, "Ingest rate limit exceeded");
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                format!("Rate limit exceeded: more than {limit} uploads per minute"),
            ));
        }
        return Ok(());
    }

    if state.buckets.len() >= MAX_TRACKED_CLIENTS {
        // Under a broad distributed flood, stop tracking new clients rather
        // than growing without bound. Existing limits still apply.
        tracing::warn!("Ingest rate limiter at capacity; not tracking new clients this window");
        return Ok(());
    }

    state.buckets.insert(
        client.to_string(),
        Bucket {
            window_started: now,
            count: 1,
        },
    );

    Ok(())
}

/// Best-effort client identity for rate limiting.
///
/// Prefers `X-Forwarded-For` (self-hosted instances usually sit behind a
/// reverse proxy, where every peer address would otherwise be the proxy's).
/// That header is client-controlled and trivially spoofed, so this is a
/// throttle on accidents and casual abuse, not an authorization boundary —
/// which is what the API key is for.
pub fn client_key(headers: &HeaderMap, peer: Option<IpAddr>) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| peer.map(|ip| ip.to_string()))
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_traffic_under_the_limit() {
        let client = "test-under-limit-isolated";
        for _ in 0..5 {
            assert!(check_with_limit(client, DEFAULT_MAX_REQUESTS).is_ok());
        }
    }

    #[test]
    fn blocks_traffic_over_the_limit() {
        let client = "test-over-limit-isolated";
        assert!(check_with_limit(client, 3).is_ok());
        assert!(check_with_limit(client, 3).is_ok());
        assert!(check_with_limit(client, 3).is_ok());
        let blocked = check_with_limit(client, 3);
        assert!(blocked.is_err());
        assert_eq!(blocked.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn a_zero_limit_disables_the_check() {
        let client = "test-disabled-isolated";
        for _ in 0..1000 {
            assert!(check_with_limit(client, 0).is_ok());
        }
    }

    #[test]
    fn prefers_forwarded_for_over_peer_address() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.7, 10.0.0.1".parse().unwrap());
        assert_eq!(
            client_key(&headers, Some("10.0.0.1".parse().unwrap())),
            "203.0.113.7"
        );
    }

    #[test]
    fn falls_back_to_peer_address() {
        let headers = HeaderMap::new();
        assert_eq!(
            client_key(&headers, Some("198.51.100.4".parse().unwrap())),
            "198.51.100.4"
        );
    }

    #[test]
    fn empty_forwarded_for_falls_back_to_peer_or_unknown() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "   , 10.0.0.1".parse().unwrap());
        assert_eq!(
            client_key(&headers, Some("198.51.100.4".parse().unwrap())),
            "198.51.100.4"
        );
        assert_eq!(client_key(&headers, None), "unknown");
    }
}
