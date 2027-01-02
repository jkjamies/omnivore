#![allow(clippy::result_large_err)]

use crate::routes::csrf;
use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use omnivore_core::model::api_key::{ApiKey, ApiKeyCreated};
use omnivore_core::model::project::Project;
use omnivore_core::model::settings::GlobalSettings;
use omnivore_core::model::webhook::Webhook;
use omnivore_core::storage::Database;
use serde::Deserialize;

/// Body for form posts that carry nothing but the anti-CSRF token
/// (delete buttons).
#[derive(Deserialize)]
pub struct CsrfOnlyForm {
    #[serde(default)]
    csrf_token: Option<String>,
}

// -- Global settings page --

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    settings: GlobalSettings,
    api_keys: Vec<ApiKey>,
    webhooks: Vec<Webhook>,
    /// Anti-CSRF token echoed into every form on the page.
    csrf_token: String,
}

/// Parse an optional percentage form field (e.g. `"80"`) into a finite clamped
/// `0.0..=1.0` ratio. Rejects blank values, unparseable strings, and `NaN`/`Inf`.
fn parse_pct_rate(raw: Option<&str>) -> Option<f64> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| (v / 100.0).clamp(0.0, 1.0))
}

fn project_settings_redirect(project_id: &str) -> Redirect {
    Redirect::to(&format!(
        "/projects/{}/settings",
        omnivore_core::validation::percent_encode_path_segment(project_id)
    ))
}

impl SettingsPage {
    fn line_pct(&self) -> String {
        format!("{:.0}", self.settings.default_line_threshold * 100.0)
    }
    fn branch_pct(&self) -> String {
        format!("{:.0}", self.settings.default_branch_threshold * 100.0)
    }
    fn line_warn_pct(&self) -> String {
        format!("{:.0}", self.settings.default_line_warn_threshold * 100.0)
    }
    fn branch_warn_pct(&self) -> String {
        format!("{:.0}", self.settings.default_branch_warn_threshold * 100.0)
    }
    fn retention_full(&self) -> String {
        self.settings.retention_full.to_string()
    }
    fn retention_summary(&self) -> String {
        self.settings.retention_summary.to_string()
    }
    fn fmt_key_date(&self, key: &ApiKey) -> String {
        key.created_at.format("%Y-%m-%d %H:%M").to_string()
    }
    fn fmt_key_last_used(&self, key: &ApiKey) -> String {
        key.last_used_at
            .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "Never".to_string())
    }
    fn masked_webhook_url(&self, hook: &Webhook) -> String {
        omnivore_core::webhooks::mask_webhook_url(&hook.url)
    }
}

pub async fn settings_page(
    State(db): State<Database>,
    jar: CookieJar,
) -> Result<(CookieJar, Html<String>), StatusCode> {
    let (jar, csrf_token) = csrf::issue(jar);
    let settings = db.get_global_settings().await.unwrap_or_default();

    let api_keys = db.list_api_keys(None).await.unwrap_or_default();
    let webhooks = db.list_webhooks(None).await.unwrap_or_default();

    let page = SettingsPage {
        settings,
        api_keys,
        webhooks,
        csrf_token,
    };
    let html = page
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((jar, Html(html)))
}

#[derive(Deserialize)]
pub struct SaveSettingsForm {
    /// Anti-CSRF token; see routes::csrf.
    #[serde(default)]
    csrf_token: Option<String>,
    default_line_threshold: Option<String>,
    default_branch_threshold: Option<String>,
    default_line_warn_threshold: Option<String>,
    default_branch_warn_threshold: Option<String>,
    retention_full: Option<String>,
    retention_summary: Option<String>,
}

fn csrf_enforced(policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>) -> bool {
    policy
        .map(|axum::Extension(p)| p.oauth_enabled())
        .unwrap_or_else(crate::routes::auth::oauth_enabled)
}

pub async fn save_settings(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    jar: CookieJar,
    Form(form): Form<SaveSettingsForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let line = parse_pct_rate(form.default_line_threshold.as_deref()).unwrap_or(0.8);
    let branch = parse_pct_rate(form.default_branch_threshold.as_deref()).unwrap_or(0.8);
    let line_warn = parse_pct_rate(form.default_line_warn_threshold.as_deref()).unwrap_or(0.5);
    let branch_warn = parse_pct_rate(form.default_branch_warn_threshold.as_deref()).unwrap_or(0.5);

    let retention_full = form
        .retention_full
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
        .map(|v| v.max(1))
        .unwrap_or(30);

    let retention_summary = form
        .retention_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
        .map(|v| v.max(0))
        .unwrap_or(60);

    let settings = GlobalSettings {
        default_line_threshold: line,
        default_branch_threshold: branch,
        default_line_warn_threshold: line_warn,
        default_branch_warn_threshold: branch_warn,
        retention_full,
        retention_summary,
    };

    db.update_global_settings(&settings)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(Redirect::to("/settings"))
}

// -- Project settings page --

#[derive(Template)]
#[template(path = "project_settings.html")]
struct ProjectSettingsPage {
    project: Project,
    global_settings: GlobalSettings,
    api_keys: Vec<ApiKey>,
    webhooks: Vec<Webhook>,
    /// Anti-CSRF token echoed into every form on the page.
    csrf_token: String,
}

impl ProjectSettingsPage {
    fn ratchet_enabled(&self) -> bool {
        self.project.ratchet_enabled
    }
    fn ratchet_line_floor_pct(&self) -> String {
        self.project
            .ratchet_line_floor
            .map(|v| format!("{:.1}", v * 100.0))
            .unwrap_or_default()
    }
    fn ratchet_branch_floor_pct(&self) -> String {
        self.project
            .ratchet_branch_floor
            .map(|v| format!("{:.1}", v * 100.0))
            .unwrap_or_default()
    }
    fn project_line_pct(&self) -> String {
        self.project
            .line_threshold
            .map(|v| format!("{:.0}", v * 100.0))
            .unwrap_or_default()
    }
    fn project_branch_pct(&self) -> String {
        self.project
            .branch_threshold
            .map(|v| format!("{:.0}", v * 100.0))
            .unwrap_or_default()
    }
    fn project_line_warn_pct(&self) -> String {
        self.project
            .line_warn_threshold
            .map(|v| format!("{:.0}", v * 100.0))
            .unwrap_or_default()
    }
    fn project_branch_warn_pct(&self) -> String {
        self.project
            .branch_warn_threshold
            .map(|v| format!("{:.0}", v * 100.0))
            .unwrap_or_default()
    }
    fn project_patch_pct(&self) -> String {
        self.project
            .patch_threshold
            .map(|v| format!("{:.0}", v * 100.0))
            .unwrap_or_default()
    }
    fn global_line_pct(&self) -> String {
        format!("{:.0}", self.global_settings.default_line_threshold * 100.0)
    }
    fn global_branch_pct(&self) -> String {
        format!(
            "{:.0}",
            self.global_settings.default_branch_threshold * 100.0
        )
    }
    fn global_line_warn_pct(&self) -> String {
        format!(
            "{:.0}",
            self.global_settings.default_line_warn_threshold * 100.0
        )
    }
    fn global_branch_warn_pct(&self) -> String {
        format!(
            "{:.0}",
            self.global_settings.default_branch_warn_threshold * 100.0
        )
    }
    fn project_tags(&self) -> String {
        self.project.tags.clone().unwrap_or_default()
    }
    fn project_github_repo(&self) -> String {
        self.project.github_repo.clone().unwrap_or_default()
    }
    fn project_source_root(&self) -> String {
        self.project.source_root.clone().unwrap_or_default()
    }
    fn fmt_key_date(&self, key: &ApiKey) -> String {
        key.created_at.format("%Y-%m-%d %H:%M").to_string()
    }
    fn fmt_key_last_used(&self, key: &ApiKey) -> String {
        key.last_used_at
            .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "Never".to_string())
    }
    fn masked_webhook_url(&self, hook: &Webhook) -> String {
        omnivore_core::webhooks::mask_webhook_url(&hook.url)
    }
    fn encoded_project_id(&self) -> String {
        omnivore_core::validation::percent_encode_path_segment(&self.project.id)
    }
    fn badge_url(&self) -> String {
        let base = omnivore_core::webhooks::public_dashboard_url().unwrap_or_default();
        format!("{}/badge/{}", base, self.encoded_project_id())
    }
}

pub async fn project_settings_page(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    jar: CookieJar,
) -> Result<(CookieJar, Html<String>), StatusCode> {
    let (jar, csrf_token) = csrf::issue(jar);
    let project = db
        .get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    let global_settings = db.get_global_settings().await.unwrap_or_default();

    let api_keys = db
        .list_api_keys(Some(&project_id))
        .await
        .unwrap_or_default();
    let webhooks = db
        .list_webhooks(Some(&project_id))
        .await
        .unwrap_or_default();

    let page = ProjectSettingsPage {
        project,
        global_settings,
        api_keys,
        webhooks,
        csrf_token,
    };
    let html = page
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((jar, Html(html)))
}

// -- Project threshold update --

#[derive(Deserialize)]
pub struct ProjectThresholdForm {
    /// Anti-CSRF token; see routes::csrf.
    #[serde(default)]
    csrf_token: Option<String>,
    line_threshold: Option<String>,
    branch_threshold: Option<String>,
    line_warn_threshold: Option<String>,
    branch_warn_threshold: Option<String>,
    patch_threshold: Option<String>,
}

pub async fn save_project_thresholds(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectThresholdForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    // Empty string = inherit global default (NULL in DB)
    let line = parse_pct_rate(form.line_threshold.as_deref());
    let branch = parse_pct_rate(form.branch_threshold.as_deref());
    let line_warn = parse_pct_rate(form.line_warn_threshold.as_deref());
    let branch_warn = parse_pct_rate(form.branch_warn_threshold.as_deref());
    let patch = parse_pct_rate(form.patch_threshold.as_deref());

    db.update_project_thresholds(&project_id, line, branch, line_warn, branch_warn, patch)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(project_settings_redirect(&project_id))
}

// -- Project tags --

#[derive(Deserialize)]
pub struct ProjectTagsForm {
    /// Anti-CSRF token; see routes::csrf.
    #[serde(default)]
    csrf_token: Option<String>,
    tags: Option<String>,
}

pub async fn save_project_tags(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectTagsForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let tags = form.tags.as_deref().filter(|s| !s.trim().is_empty());
    // Normalize: trim each tag, remove empties
    let normalized = tags.map(|s| {
        s.split(',')
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    });

    db.update_project_tags(&project_id, normalized.as_deref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(project_settings_redirect(&project_id))
}

// -- Project ratchet --

#[derive(Deserialize)]
pub struct ProjectRatchetForm {
    /// Anti-CSRF token; see routes::csrf.
    #[serde(default)]
    csrf_token: Option<String>,
    ratchet_enabled: Option<String>,
    ratchet_line_floor: Option<String>,
    ratchet_branch_floor: Option<String>,
}

pub async fn save_project_ratchet(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectRatchetForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let enabled = form.ratchet_enabled.as_deref() == Some("on");

    let line_floor = parse_pct_rate(form.ratchet_line_floor.as_deref());
    let branch_floor = parse_pct_rate(form.ratchet_branch_floor.as_deref());

    db.update_project_ratchet(&project_id, enabled, line_floor, branch_floor)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(project_settings_redirect(&project_id))
}

// -- Project repository & source root --

#[derive(Deserialize)]
pub struct ProjectRepositoryForm {
    /// Anti-CSRF token; see routes::csrf.
    #[serde(default)]
    csrf_token: Option<String>,
    github_repo: Option<String>,
    source_root: Option<String>,
}

pub async fn save_project_repository(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectRepositoryForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;

    let github_repo = form
        .github_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(repo) = github_repo
        && !omnivore_core::validation::is_valid_repo_slug(repo)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid GitHub repository slug. Expected 'owner/repo'.",
        )
            .into_response());
    }

    let source_root = match form.source_root.as_deref() {
        Some(raw) => {
            let normalized = raw.trim().replace('\\', "/");
            let trimmed = normalized.trim_matches('/');
            if trimmed.is_empty() {
                None
            } else if trimmed.len() > 512 || !omnivore_core::validation::is_safe_repo_path(trimmed)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Invalid source root: must be a relative repository path without '..', '//', or control characters.",
                )
                    .into_response());
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };

    db.set_project_repository(&project_id, github_repo, source_root.as_deref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(project_settings_redirect(&project_id))
}

// -- Project delete --

pub async fn delete_project(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<CsrfOnlyForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    db.delete_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(Redirect::to("/"))
}

// -- API key management --

#[derive(Deserialize)]
pub struct CreateApiKeyForm {
    /// Anti-CSRF token; see routes::csrf.
    #[serde(default)]
    csrf_token: Option<String>,
    name: String,
}

#[derive(Template)]
#[template(path = "api_key_created.html")]
struct ApiKeyCreatedPage {
    key: ApiKeyCreated,
}

impl ApiKeyCreatedPage {
    fn encode_seg(&self, s: &str) -> String {
        omnivore_core::validation::percent_encode_path_segment(s)
    }
}

/// Create a global API key (not scoped to a project).
pub async fn create_global_api_key(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    jar: CookieJar,
    Form(form): Form<CreateApiKeyForm>,
) -> Result<Html<String>, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let name = form.name.trim();
    if name.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }

    let key = db
        .create_api_key(name, None)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    let page = ApiKeyCreatedPage { key };
    let html = page
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    Ok(Html(html))
}

/// Delete a global API key.
pub async fn delete_global_api_key(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(key_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<CsrfOnlyForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    db.delete_global_api_key(&key_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(Redirect::to("/settings"))
}

/// Create a project-scoped API key.
pub async fn create_project_api_key(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<CreateApiKeyForm>,
) -> Result<Html<String>, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let name = form.name.trim();
    if name.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }

    let key = db
        .create_api_key(name, Some(&project_id))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    let page = ApiKeyCreatedPage { key };
    let html = page
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    Ok(Html(html))
}

/// Delete a project-scoped API key.
pub async fn delete_project_api_key(
    State(db): State<Database>,
    policy: Option<axum::Extension<crate::routes::auth::AuthPolicy>>,
    Path((project_id, key_id)): Path<(String, String)>,
    jar: CookieJar,
    Form(form): Form<CsrfOnlyForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    db.delete_project_api_key(&key_id, &project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    Ok(project_settings_redirect(&project_id))
}
