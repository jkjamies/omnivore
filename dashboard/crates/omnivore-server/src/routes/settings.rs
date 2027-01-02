#![allow(clippy::result_large_err)]

use crate::routes::auth::{self, AuthPolicy};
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
use std::collections::HashSet;

const MAX_TAGS_PER_PROJECT: usize = 20;
const MAX_TAG_LEN: usize = 32;
const MAX_API_KEY_NAME_LEN: usize = 128;
const MAX_RETENTION_SNAPSHOTS: i64 = 100_000;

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
    /// True when OAuth or `OMNIVORE_REQUIRE_API_KEY=true` already locks down
    /// ingest even before any API keys are created.
    auth_required_for_ingest: bool,
    /// Anti-CSRF token echoed into every form on the page.
    csrf_token: String,
}

/// Parse an optional percentage form field (e.g. `"80"`) into a finite `0.0..=1.0`
/// ratio. Empty/omitted fields return `Ok(None)`; malformed or out-of-range
/// values return `Err(...)` instead of silently resetting or clearing settings.
fn parse_pct_rate_strict(raw: Option<&str>) -> Result<Option<f64>, &'static str> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let v = s
        .parse::<f64>()
        .map_err(|_| "Threshold must be a number between 0 and 100")?;
    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
        return Err("Threshold must be a finite number between 0 and 100");
    }
    Ok(Some(v / 100.0))
}

fn parse_retention_strict(
    raw: Option<&str>,
    default: i64,
    min: i64,
    max: i64,
) -> Result<i64, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default);
    };
    let v = s
        .parse::<i64>()
        .map_err(|_| format!("Retention value must be an integer between {min} and {max}"))?;
    if !(min..=max).contains(&v) {
        return Err(format!("Retention value must be between {min} and {max}"));
    }
    Ok(v)
}

fn validate_api_key_name(raw: &str) -> Result<&str, &'static str> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_API_KEY_NAME_LEN {
        return Err("API key name must be between 1 and 128 characters");
    }
    if name.chars().any(char::is_control) {
        return Err("API key name must not contain control characters");
    }
    Ok(name)
}

fn normalize_and_validate_tags(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(s) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for part in s.split(',') {
        let tag = part.trim();
        if tag.is_empty() {
            continue;
        }
        if tag.len() > MAX_TAG_LEN {
            return Err(format!("Each tag must be at most {MAX_TAG_LEN} bytes"));
        }
        if tag.chars().any(char::is_control) {
            return Err("Tags must not contain control characters".to_string());
        }
        let lower = tag.to_ascii_lowercase();
        if seen.insert(lower) {
            if out.len() >= MAX_TAGS_PER_PROJECT {
                return Err(format!(
                    "Projects may have at most {MAX_TAGS_PER_PROJECT} tags"
                ));
            }
            out.push(tag);
        }
    }
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(out.join(", ")))
    }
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
    policy: Option<axum::Extension<AuthPolicy>>,
    jar: CookieJar,
) -> Result<(CookieJar, Html<String>), StatusCode> {
    let (jar, csrf_token) = csrf::issue(jar);
    let settings = db.get_global_settings().await.map_err(|e| {
        tracing::error!(error = %e, "Failed to load global settings");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let api_keys = db.list_api_keys(None).await.map_err(|e| {
        tracing::error!(error = %e, "Failed to list global API keys");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let webhooks = db.list_webhooks(None).await.map_err(|e| {
        tracing::error!(error = %e, "Failed to list global webhooks");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let effective_policy = policy
        .map(|axum::Extension(p)| p)
        .unwrap_or_else(AuthPolicy::from_env);
    let auth_required_for_ingest = effective_policy.oauth_enabled()
        || effective_policy.require_login_to_view
        || effective_policy.require_api_key;

    let page = SettingsPage {
        settings,
        api_keys,
        webhooks,
        auth_required_for_ingest,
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

fn effective_policy(policy: Option<axum::Extension<AuthPolicy>>) -> AuthPolicy {
    policy
        .map(|axum::Extension(p)| p)
        .unwrap_or_else(AuthPolicy::from_env)
}

fn csrf_enforced(policy: Option<axum::Extension<AuthPolicy>>) -> bool {
    effective_policy(policy).oauth_enabled()
}

pub async fn save_settings(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    jar: CookieJar,
    Form(form): Form<SaveSettingsForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let line = parse_pct_rate_strict(form.default_line_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?
        .unwrap_or(0.8);
    let branch = parse_pct_rate_strict(form.default_branch_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?
        .unwrap_or(0.8);
    let line_warn = parse_pct_rate_strict(form.default_line_warn_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?
        .unwrap_or(0.5);
    let branch_warn = parse_pct_rate_strict(form.default_branch_warn_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?
        .unwrap_or(0.5);

    if line_warn > line || branch_warn > branch {
        return Err((
            StatusCode::BAD_REQUEST,
            "Warning threshold cannot exceed good threshold",
        )
            .into_response());
    }

    let retention_full = parse_retention_strict(
        form.retention_full.as_deref(),
        30,
        1,
        MAX_RETENTION_SNAPSHOTS,
    )
    .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;
    let retention_summary = parse_retention_strict(
        form.retention_summary.as_deref(),
        60,
        0,
        MAX_RETENTION_SNAPSHOTS,
    )
    .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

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
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectThresholdForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    // Empty string = inherit global default (NULL in DB); malformed string = 400
    let line = parse_pct_rate_strict(form.line_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;
    let branch = parse_pct_rate_strict(form.branch_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;
    let line_warn = parse_pct_rate_strict(form.line_warn_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;
    let branch_warn = parse_pct_rate_strict(form.branch_warn_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;
    let patch = parse_pct_rate_strict(form.patch_threshold.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    if line.is_some() || line_warn.is_some() || branch.is_some() || branch_warn.is_some() {
        let global = db
            .get_global_settings()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
        let eff_line = line.unwrap_or(global.default_line_threshold);
        let eff_line_warn = line_warn.unwrap_or(global.default_line_warn_threshold);
        if eff_line_warn > eff_line {
            return Err((
                StatusCode::BAD_REQUEST,
                "Line warning threshold cannot exceed effective good threshold",
            )
                .into_response());
        }
        let eff_branch = branch.unwrap_or(global.default_branch_threshold);
        let eff_branch_warn = branch_warn.unwrap_or(global.default_branch_warn_threshold);
        if eff_branch_warn > eff_branch {
            return Err((
                StatusCode::BAD_REQUEST,
                "Branch warning threshold cannot exceed effective good threshold",
            )
                .into_response());
        }
    }

    db.update_project_thresholds(&project_id, line, branch, line_warn, branch_warn, patch)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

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
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectTagsForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let normalized = normalize_and_validate_tags(form.tags.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    db.update_project_tags(&project_id, normalized.as_deref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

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
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectRatchetForm>,
) -> Result<Redirect, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let enabled = form.ratchet_enabled.as_deref() == Some("on");

    let line_floor = parse_pct_rate_strict(form.ratchet_line_floor.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;
    let branch_floor = parse_pct_rate_strict(form.ratchet_branch_floor.as_deref())
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    db.update_project_ratchet(&project_id, enabled, line_floor, branch_floor)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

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
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<ProjectRepositoryForm>,
) -> Result<Redirect, Response> {
    let policy = effective_policy(policy);
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), policy.oauth_enabled())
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

    let existing = db
        .get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    // Changing a project's linked GitHub repository changes both which repo is
    // authorized to use the server's `GITHUB_TOKEN` and who holds OAuth write
    // control over the project. When OAuth is enabled, only dashboard admins
    // may change `github_repo`; repo writers may still update `source_root`
    // without touching `github_repo` (preventing TOCTOU overwrite of a
    // concurrent admin change).
    if policy.oauth_enabled() {
        let is_admin = match auth::extract_user(&db, &jar).await {
            Some(user) => auth::is_dashboard_admin_with_policy(&db, &policy, &user).await,
            None => false,
        };
        if !is_admin {
            if existing.github_repo.as_deref() != github_repo {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Only dashboard administrators may change a project's linked GitHub repository.",
                )
                    .into_response());
            }
            db.update_project_source_root(&project_id, source_root.as_deref())
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
                .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
            return Ok(project_settings_redirect(&project_id));
        }
    }

    db.set_project_repository(&project_id, github_repo, source_root.as_deref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

    Ok(project_settings_redirect(&project_id))
}

// -- Project delete --

pub async fn delete_project(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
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
    policy: Option<axum::Extension<AuthPolicy>>,
    jar: CookieJar,
    Form(form): Form<CreateApiKeyForm>,
) -> Result<Html<String>, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let name = validate_api_key_name(&form.name)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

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
    policy: Option<axum::Extension<AuthPolicy>>,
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
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    jar: CookieJar,
    Form(form): Form<CreateApiKeyForm>,
) -> Result<Html<String>, Response> {
    csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), csrf_enforced(policy))
        .map_err(IntoResponse::into_response)?;
    let name = validate_api_key_name(&form.name)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())?;

    db.get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;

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
    policy: Option<axum::Extension<AuthPolicy>>,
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
