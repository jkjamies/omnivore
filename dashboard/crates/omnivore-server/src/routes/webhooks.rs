#![allow(clippy::result_large_err)]

//! Webhook management routes (both JSON API and CSRF-protected Settings UI forms).

use crate::routes::auth::AuthPolicy;
use crate::routes::{api_auth, csrf, rate_limit};
use axum::extract::{Path, Query, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Form, Json};
use axum_extra::extract::cookie::CookieJar;
use omnivore_core::model::webhook::{CreateWebhook, Webhook, WebhookFormat};
use omnivore_core::storage::Database;
use omnivore_core::webhooks::{
    CoverageAlertEvent, allow_private_webhooks, mask_webhook_url, normalize_events,
    public_dashboard_url, send_webhook, validate_webhook_url,
};
use serde::Deserialize;

const MAX_WEBHOOK_SECRET_LEN: usize = 512;
const MAX_WEBHOOKS_PER_SCOPE: usize = 20;

fn resolve_policy(policy: Option<axum::Extension<AuthPolicy>>) -> AuthPolicy {
    policy
        .map(|axum::Extension(p)| p)
        .unwrap_or_else(AuthPolicy::from_env)
}

#[derive(Deserialize)]
pub struct ListWebhooksQuery {
    pub project_id: Option<String>,
}

fn mask_for_api(mut hook: Webhook) -> Webhook {
    hook.url = mask_webhook_url(&hook.url);
    hook
}

/// `GET /api/v1/webhooks` — list configured webhooks (global by default, or
/// `?project_id=...` for project-scoped webhooks). URLs are masked so embedded
/// Slack/Discord tokens are not disclosed back over the machine API.
pub async fn api_list_webhooks(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    headers: HeaderMap,
    Query(query): Query<ListWebhooksQuery>,
) -> Result<Json<Vec<Webhook>>, (StatusCode, String)> {
    let policy = resolve_policy(policy);
    let key = api_auth::authenticate_webhook_api_with_policy(&db, &policy, &headers).await?;
    let project_id = query
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(pid) = project_id {
        api_auth::enforce_project_scope(key.as_ref(), pid)?;
    } else if key.as_ref().and_then(|k| k.project_id.as_deref()).is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "Project-scoped API keys cannot list global webhooks".to_string(),
        ));
    }

    let hooks = db
        .list_webhooks(project_id)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to list webhooks".to_string(),
            )
        })?
        .into_iter()
        .map(mask_for_api)
        .collect();
    Ok(Json(hooks))
}

/// `POST /api/v1/webhooks` — create a global or project-scoped webhook.
pub async fn api_create_webhook(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    headers: HeaderMap,
    Json(input): Json<CreateWebhook>,
) -> Result<(StatusCode, Json<Webhook>), (StatusCode, String)> {
    let policy = resolve_policy(policy);
    let key = api_auth::authenticate_webhook_api_with_policy(&db, &policy, &headers).await?;

    let project_id = input
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(pid) = project_id {
        api_auth::enforce_project_scope(key.as_ref(), pid)?;
        let exists = db.get_project(pid).await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to look up project".to_string(),
            )
        })?;
        if exists.is_none() {
            return Err((StatusCode::NOT_FOUND, format!("Project '{pid}' not found")));
        }
    } else if key.as_ref().and_then(|k| k.project_id.as_deref()).is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "Project-scoped API keys cannot create global webhooks".to_string(),
        ));
    }

    let name = input.name.trim();
    if name.is_empty() || name.len() > 120 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Webhook name must be 1-120 characters".to_string(),
        ));
    }

    if let Some(ref secret) = input.secret
        && secret.len() > MAX_WEBHOOK_SECRET_LEN
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Webhook secret must be at most {MAX_WEBHOOK_SECRET_LEN} bytes"),
        ));
    }

    let url = validate_webhook_url(&input.url, allow_private_webhooks())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;

    let format = match input.format.as_deref() {
        Some(f) if !f.trim().is_empty() => WebhookFormat::from_str_loose(f)
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Unknown webhook format '{f}'. Use generic, slack, or discord"),
                )
            })?
            .as_str(),
        _ => WebhookFormat::Generic.as_str(),
    };

    let events = normalize_events(
        input
            .events
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("gate_failed,ratchet_violated"),
    )
    .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;

    let webhook = db
        .create_webhook_capped(
            project_id,
            name,
            &url,
            format,
            input.secret.as_deref(),
            &events,
            MAX_WEBHOOKS_PER_SCOPE,
        )
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to create webhook");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create webhook".to_string(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("Maximum of {MAX_WEBHOOKS_PER_SCOPE} webhooks allowed per scope"),
            )
        })?;

    Ok((StatusCode::CREATED, Json(mask_for_api(webhook))))
}

/// `DELETE /api/v1/webhooks/{webhook_id}` — delete a webhook.
pub async fn api_delete_webhook(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    headers: HeaderMap,
    Path(webhook_id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let policy = resolve_policy(policy);
    let key = api_auth::authenticate_webhook_api_with_policy(&db, &policy, &headers).await?;

    // Project-scoped keys can only delete webhooks belonging to their own project;
    // return a uniform 404 on miss so other projects' webhook IDs cannot be enumerated.
    if let Some(scoped_pid) = key.as_ref().and_then(|k| k.project_id.as_deref()) {
        let deleted = db
            .delete_webhook(&webhook_id, Some(scoped_pid))
            .await
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Database error".to_string(),
                )
            })?;
        return if deleted {
            Ok(StatusCode::NO_CONTENT)
        } else {
            Err((StatusCode::NOT_FOUND, "Webhook not found".to_string()))
        };
    }

    let existing = db
        .get_webhook(&webhook_id)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database error".to_string(),
            )
        })?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Webhook not found".to_string()))?;

    db.delete_webhook(&webhook_id, existing.project_id.as_deref())
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Database error".to_string(),
            )
        })?;

    Ok(StatusCode::NO_CONTENT)
}

// -- Settings UI form handlers --

#[derive(Deserialize)]
pub struct CreateWebhookForm {
    #[serde(default)]
    csrf_token: Option<String>,
    name: String,
    url: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    events: Option<String>,
    #[serde(default)]
    secret: Option<String>,
}

#[derive(Deserialize)]
pub struct WebhookCsrfForm {
    #[serde(default)]
    csrf_token: Option<String>,
}

async fn handle_create_webhook_form(
    db: &Database,
    policy: &AuthPolicy,
    jar: &CookieJar,
    project_id: Option<&str>,
    form: CreateWebhookForm,
    redirect_to: &str,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(jar, form.csrf_token.as_deref(), policy.oauth_enabled())
        .map_err(IntoResponse::into_response)?;

    if let Some(pid) = project_id {
        let exists = db
            .get_project(pid)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
        if exists.is_none() {
            return Err((StatusCode::NOT_FOUND, "Project not found").into_response());
        }
    }

    let name = form.name.trim();
    if name.is_empty() || name.len() > 120 {
        return Err((StatusCode::BAD_REQUEST, "Webhook name is required").into_response());
    }

    if let Some(ref secret) = form.secret
        && secret.len() > MAX_WEBHOOK_SECRET_LEN
    {
        return Err((StatusCode::BAD_REQUEST, "Webhook secret is too long").into_response());
    }

    let url = validate_webhook_url(&form.url, allow_private_webhooks())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    let format = match form.format.as_deref() {
        Some(f) if !f.trim().is_empty() => WebhookFormat::from_str_loose(f)
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Unknown webhook format '{f}'. Use generic, slack, or discord"),
                )
                    .into_response()
            })?
            .as_str(),
        _ => WebhookFormat::Generic.as_str(),
    };

    let events = normalize_events(
        form.events
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("gate_failed,ratchet_violated"),
    )
    .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    let created = db
        .create_webhook_capped(
            project_id,
            name,
            &url,
            format,
            form.secret.as_deref(),
            &events,
            MAX_WEBHOOKS_PER_SCOPE,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    if created.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Maximum of {MAX_WEBHOOKS_PER_SCOPE} webhooks allowed per scope"),
        )
            .into_response());
    }

    Ok(Redirect::to(redirect_to))
}

pub async fn create_global_webhook(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    jar: CookieJar,
    Form(form): Form<CreateWebhookForm>,
) -> Result<Redirect, Response> {
    let policy = resolve_policy(policy);
    handle_create_webhook_form(&db, &policy, &jar, None, form, "/settings").await
}

pub async fn delete_global_webhook(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(webhook_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<WebhookCsrfForm>,
) -> Result<Redirect, Response> {
    let policy = resolve_policy(policy);
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), policy.oauth_enabled())
        .map_err(IntoResponse::into_response)?;
    db.delete_webhook(&webhook_id, None)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    Ok(Redirect::to("/settings"))
}

pub async fn test_global_webhook(
    State(db): State<Database>,
    extensions: Extensions,
    headers: HeaderMap,
    Path(webhook_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<WebhookCsrfForm>,
) -> Result<Redirect, Response> {
    let policy = extensions
        .get::<AuthPolicy>()
        .cloned()
        .unwrap_or_else(AuthPolicy::from_env);
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), policy.oauth_enabled())
        .map_err(IntoResponse::into_response)?;
    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    rate_limit::check_bucket(
        rate_limit::RateLimitBucket::WebhookTest,
        &rate_limit::client_key(&headers, peer_ip),
        1,
    )
    .map_err(IntoResponse::into_response)?;

    let Some(webhook) = db
        .get_webhook(&webhook_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .filter(|w| w.project_id.is_none())
    else {
        return Err(StatusCode::NOT_FOUND.into_response());
    };

    let sample = sample_test_event("omnivore", "Omnivore");
    if let Err(e) = send_webhook(&webhook, &sample, allow_private_webhooks()).await {
        tracing::warn!(webhook_id = %webhook.id, error = %e, "Test webhook failed");
        return Err((
            StatusCode::BAD_GATEWAY,
            "Webhook test delivery failed; check server logs for details",
        )
            .into_response());
    }

    Ok(Redirect::to("/settings"))
}

fn project_settings_url(project_id: &str) -> String {
    format!(
        "/projects/{}/settings",
        omnivore_core::validation::percent_encode_path_segment(project_id)
    )
}

pub async fn create_project_webhook(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<CreateWebhookForm>,
) -> Result<Redirect, Response> {
    let policy = resolve_policy(policy);
    let dest = project_settings_url(&project_id);
    handle_create_webhook_form(&db, &policy, &jar, Some(&project_id), form, &dest).await
}

pub async fn delete_project_webhook(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    Path((project_id, webhook_id)): Path<(String, String)>,
    jar: CookieJar,
    Form(form): Form<WebhookCsrfForm>,
) -> Result<Redirect, Response> {
    let policy = resolve_policy(policy);
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), policy.oauth_enabled())
        .map_err(IntoResponse::into_response)?;
    db.delete_webhook(&webhook_id, Some(&project_id))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    Ok(Redirect::to(&project_settings_url(&project_id)))
}

pub async fn test_project_webhook(
    State(db): State<Database>,
    extensions: Extensions,
    headers: HeaderMap,
    Path((project_id, webhook_id)): Path<(String, String)>,
    jar: CookieJar,
    Form(form): Form<WebhookCsrfForm>,
) -> Result<Redirect, Response> {
    let policy = extensions
        .get::<AuthPolicy>()
        .cloned()
        .unwrap_or_else(AuthPolicy::from_env);
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), policy.oauth_enabled())
        .map_err(IntoResponse::into_response)?;
    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    rate_limit::check_bucket(
        rate_limit::RateLimitBucket::WebhookTest,
        &rate_limit::client_key(&headers, peer_ip),
        1,
    )
    .map_err(IntoResponse::into_response)?;

    let Some(webhook) = db
        .get_webhook(&webhook_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .filter(|w| w.project_id.as_deref() == Some(project_id.as_str()))
    else {
        return Err(StatusCode::NOT_FOUND.into_response());
    };

    let project_name = db
        .get_project(&project_id)
        .await
        .ok()
        .flatten()
        .map(|p| p.name)
        .unwrap_or_else(|| project_id.clone());

    let sample = sample_test_event(&project_id, &project_name);
    if let Err(e) = send_webhook(&webhook, &sample, allow_private_webhooks()).await {
        tracing::warn!(webhook_id = %webhook.id, error = %e, "Test webhook failed");
        return Err((
            StatusCode::BAD_GATEWAY,
            "Webhook test delivery failed; check server logs for details",
        )
            .into_response());
    }

    Ok(Redirect::to(&project_settings_url(&project_id)))
}

fn sample_test_event(project_id: &str, project_name: &str) -> CoverageAlertEvent {
    CoverageAlertEvent {
        event: "test".to_string(),
        project_id: project_id.to_string(),
        project_name: project_name.to_string(),
        target: "JVM_UNIT".to_string(),
        source: "omnivore".to_string(),
        branch: Some("main".to_string()),
        commit_sha: Some("0000000".to_string()),
        line_rate: 0.85,
        branch_rate: 0.78,
        previous_line_rate: Some(0.84),
        patch_line_rate: None,
        gate_passed: true,
        warnings: vec!["Test notification from Omnivore".to_string()],
        dashboard_url: public_dashboard_url(),
    }
}
