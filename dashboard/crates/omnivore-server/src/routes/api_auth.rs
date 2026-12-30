//! API-key authentication for machine-facing endpoints (ingest, projects write,
//! webhooks API, `/mcp`, and `hotspots.md`).
//!
//! Accepts `X-API-Key: <key>` or `Authorization: Bearer <key>` (case-insensitive
//! scheme per RFC 9110). Whenever a key is presented it is always validated,
//! even in open mode, so revoked/malformed tokens are never silently ignored.

use axum::http::{HeaderMap, StatusCode};
use omnivore_core::model::api_key::ApiKey;
use omnivore_core::storage::Database;

pub type ApiAuthError = (StatusCode, String);

/// Is unconditional API-key auth demanded by configuration?
pub fn api_key_required() -> bool {
    matches!(
        std::env::var("OMNIVORE_REQUIRE_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Extract an API key from `X-API-Key` or `Authorization: Bearer <key>`.
pub fn extract_api_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(raw) = headers
        .get("X-API-Key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(raw);
    }
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let mut parts = v.split_whitespace();
            let scheme = parts.next()?;
            let token = parts.next()?;
            if scheme.eq_ignore_ascii_case("bearer") && parts.next().is_none() {
                Some(token)
            } else {
                None
            }
        })
        .filter(|s| !s.is_empty())
}

async fn validate_presented_key(db: &Database, raw_key: &str) -> Result<ApiKey, ApiAuthError> {
    let key = db.validate_api_key(raw_key).await.map_err(|e| {
        tracing::error!(error = %e, "API key validation failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;

    key.ok_or_else(|| (StatusCode::UNAUTHORIZED, "Invalid API key".to_string()))
}

/// Authenticate a write request (`POST /api/v1/ingest/coverage`, project writes).
///
/// Accepts `X-API-Key` or `Authorization: Bearer <key>`. Any presented key is
/// always validated (rejecting invalid/revoked keys even if no keys exist in DB).
/// Returns `Ok(None)` only when no key was presented and the instance is in open
/// mode (no API keys exist and `OMNIVORE_REQUIRE_API_KEY` is not enabled).
pub async fn authenticate_write(
    db: &Database,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key(headers) {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = api_key_required()
        || db.any_api_keys_exist().await.map_err(|e| {
            tracing::error!(error = %e, "API key lookup failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

    if !required {
        tracing::warn!(
            "Unauthenticated write accepted: no API keys exist. \
             Create one under /settings, or set OMNIVORE_REQUIRE_API_KEY=true to fail closed."
        );
        return Ok(None);
    }

    Err((
        StatusCode::UNAUTHORIZED,
        "Missing API key (provide X-API-Key or Authorization: Bearer <key>)".to_string(),
    ))
}

/// Authenticate `/api/v1/webhooks` machine API requests.
///
/// Stricter than ingest open-mode: if GitHub OAuth is enabled, unauthenticated
/// access is NEVER allowed (even if no API keys exist yet), preventing an
/// unauthenticated caller from registering or reading webhooks on an OAuth-secured
/// dashboard.
pub async fn authenticate_webhook_api(
    db: &Database,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key(headers) {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = api_key_required()
        || crate::routes::auth::oauth_enabled()
        || db.any_api_keys_exist().await.map_err(|e| {
            tracing::error!(error = %e, "API key lookup failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

    if required {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Missing API key (provide X-API-Key or Authorization: Bearer <key>)".to_string(),
        ));
    }

    Ok(None)
}

/// Authenticate a read-only MCP request (`POST /mcp`).
///
/// Accepts `Authorization: Bearer <key>` or `X-API-Key`. Any presented key is
/// always validated. When no key is presented, access is denied if API keys
/// exist, `OMNIVORE_REQUIRE_API_KEY=true`, or `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`.
pub async fn authenticate_mcp(
    db: &Database,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key(headers) {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = api_key_required()
        || crate::routes::auth::require_login_to_view()
        || db.any_api_keys_exist().await.map_err(|e| {
            tracing::error!(error = %e, "API key lookup failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })?;

    if required {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Missing API key (provide Authorization: Bearer <key> or X-API-Key header)".to_string(),
        ));
    }

    Ok(None)
}

/// Reject a project-scoped key being used against a different project.
pub fn enforce_project_scope(key: Option<&ApiKey>, project_id: &str) -> Result<(), ApiAuthError> {
    let Some(scoped_to) = key.and_then(|k| k.project_id.as_deref()) else {
        return Ok(());
    };
    if scoped_to == project_id {
        return Ok(());
    }
    Err((
        StatusCode::FORBIDDEN,
        format!("API key is scoped to project '{scoped_to}', cannot access '{project_id}'"),
    ))
}
