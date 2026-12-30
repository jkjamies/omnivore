use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Supported outbound webhook payload formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookFormat {
    Generic,
    Slack,
    Discord,
}

impl WebhookFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Slack => "slack",
            Self::Discord => "discord",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "generic" | "json" => Some(Self::Generic),
            "slack" => Some(Self::Slack),
            "discord" => Some(Self::Discord),
            _ => None,
        }
    }
}

/// Configured webhook subscription (global when `project_id` is `None`, or
/// scoped to a single project).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Webhook {
    pub id: String,
    pub project_id: Option<String>,
    pub name: String,
    pub url: String,
    pub format: String,
    /// Optional signing secret. Never serialize raw secrets back out in API responses.
    #[serde(skip_serializing)]
    pub secret: Option<String>,
    /// Whether a signing secret is configured on this webhook.
    #[serde(default)]
    pub has_secret: bool,
    /// Comma-separated event names: `gate_failed`, `ratchet_violated`, `coverage_drop`, `all`.
    pub events: String,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
}

impl Webhook {
    pub fn parsed_format(&self) -> WebhookFormat {
        WebhookFormat::from_str_loose(&self.format).unwrap_or(WebhookFormat::Generic)
    }

    pub fn subscribes_to(&self, event: &str) -> bool {
        if !self.enabled {
            return false;
        }
        self.events
            .split(',')
            .map(str::trim)
            .any(|e| e.eq_ignore_ascii_case("all") || e.eq_ignore_ascii_case(event))
    }
}

/// Input for creating a webhook.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateWebhook {
    pub name: String,
    pub url: String,
    pub project_id: Option<String>,
    pub format: Option<String>,
    pub secret: Option<String>,
    pub events: Option<String>,
}
