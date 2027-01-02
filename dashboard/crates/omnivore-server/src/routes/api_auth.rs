//! API-key authentication for machine-facing endpoints (ingest, projects write,
//! webhooks API, `/mcp`, and `hotspots.md`).
//!
//! Accepts `X-API-Key: <key>` or `Authorization: Bearer <key>` (case-insensitive
//! scheme per RFC 9110). Whenever a key is presented it is always validated,
//! even in open mode, so revoked/malformed tokens are never silently ignored.

use crate::routes::auth::AuthPolicy;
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

/// Extract an API key from `X-API-Key` or `Authorization: Bearer <key>`,
/// returning `Err(401)` if an `Authorization` header is present but malformed
/// (e.g. wrong scheme, extra tokens, or empty token) instead of silently
/// treating it as unauthenticated in open mode.
pub fn extract_api_key_strict(headers: &HeaderMap) -> Result<Option<&str>, ApiAuthError> {
    if let Some(val) = headers.get("X-API-Key") {
        let s = val
            .to_str()
            .map_err(|_| {
                (
                    StatusCode::UNAUTHORIZED,
                    "Malformed X-API-Key header".to_string(),
                )
            })?
            .trim();
        if s.is_empty() {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Empty X-API-Key header".to_string(),
            ));
        }
        return Ok(Some(s));
    }
    if let Some(val) = headers.get(axum::http::header::AUTHORIZATION) {
        let s = val.to_str().map_err(|_| {
            (
                StatusCode::UNAUTHORIZED,
                "Malformed Authorization header".to_string(),
            )
        })?;
        let mut parts = s.split_whitespace();
        let scheme = parts.next();
        let token = parts.next();
        let extra = parts.next();
        if let (Some(scheme), Some(token), None) = (scheme, token, extra)
            && scheme.eq_ignore_ascii_case("bearer")
            && !token.is_empty()
        {
            return Ok(Some(token));
        }
        return Err((
            StatusCode::UNAUTHORIZED,
            "Malformed Authorization header (expected 'Bearer <key>')".to_string(),
        ));
    }
    Ok(None)
}

/// Extract an API key from `X-API-Key` or `Authorization: Bearer <key>`.
pub fn extract_api_key(headers: &HeaderMap) -> Option<&str> {
    extract_api_key_strict(headers).ok().flatten()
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

/// Authenticate a write request (`POST /api/v1/ingest/coverage`).
///
/// Accepts `X-API-Key` or `Authorization: Bearer <key>`. Any presented key is
/// always validated (rejecting invalid/revoked keys even if no keys exist in DB).
/// Returns `Ok(None)` only when no key was presented and the instance is in open
/// mode (no API keys exist, GitHub OAuth is not enabled,
/// `OMNIVORE_REQUIRE_API_KEY` is not enabled, and
/// `OMNIVORE_REQUIRE_LOGIN_TO_VIEW` is not enabled).
pub async fn authenticate_write(
    db: &Database,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    let policy = AuthPolicy::from_env();
    authenticate_write_with_policy(db, &policy, headers).await
}

pub async fn authenticate_write_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key_strict(headers)? {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = policy.require_api_key
        || policy.oauth_enabled()
        || policy.require_login_to_view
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

/// Authenticate privileged project-management mutations (`POST /api/v1/projects`,
/// `PATCH /api/v1/projects/{id}`).
///
/// Fails closed whenever `OMNIVORE_REQUIRE_API_KEY=true`, GitHub OAuth is
/// enabled, `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is set, or any API keys exist.
pub async fn authenticate_project_write_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key_strict(headers)? {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = policy.require_api_key
        || policy.oauth_enabled()
        || policy.require_login_to_view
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

/// Authenticate `/api/v1/webhooks` machine API requests.
///
/// Fails closed whenever `OMNIVORE_REQUIRE_API_KEY=true`, GitHub OAuth is
/// enabled, `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` is set, or any API keys exist,
/// preventing unauthenticated callers from reading, registering, or deleting
/// webhooks on a locked-down dashboard.
pub async fn authenticate_webhook_api(
    db: &Database,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    let policy = AuthPolicy::from_env();
    authenticate_webhook_api_with_policy(db, &policy, headers).await
}

pub async fn authenticate_webhook_api_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key_strict(headers)? {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = policy.require_api_key
        || policy.oauth_enabled()
        || policy.require_login_to_view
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
    let policy = AuthPolicy::from_env();
    authenticate_mcp_with_policy(db, &policy, headers).await
}

pub async fn authenticate_mcp_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    headers: &HeaderMap,
) -> Result<Option<ApiKey>, ApiAuthError> {
    if let Some(raw_key) = extract_api_key_strict(headers)? {
        return validate_presented_key(db, raw_key).await.map(Some);
    }

    let required = policy.require_api_key
        || policy.require_login_to_view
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
