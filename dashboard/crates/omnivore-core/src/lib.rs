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
