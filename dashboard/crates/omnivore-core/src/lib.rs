pub mod crypto;
pub mod github;
pub mod model;
pub mod parsers;
pub mod report;
pub mod storage;
pub mod validation;
pub mod webhooks;

use std::sync::LazyLock;
use std::time::Duration;

/// Shared outbound HTTP client for GitHub API calls.
///
/// Reuses connections/TLS sessions across requests and enforces bounded
/// connect and request timeouts so a stalled upstream cannot hang handlers.
pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("omnivore-dashboard")
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .expect("HTTP client configuration is valid")
    });
    &CLIENT
}

/// Read an HTTP response body up to `max_bytes` and deserialize it as JSON.
///
/// Prevents a misbehaving upstream or reverse proxy from triggering unbounded
/// memory allocation on auth/API JSON endpoints.
pub async fn read_json_capped<T: serde::de::DeserializeOwned>(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<T, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(format!(
            "response body too large ({len} bytes > {max_bytes} byte limit)"
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "response body exceeded {max_bytes} byte limit while streaming"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|e| e.to_string())
}
