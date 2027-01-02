use crate::routes::api_auth::{authenticate_project_write_with_policy, enforce_project_scope};
use crate::routes::auth::AuthPolicy;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use omnivore_core::model::project::{CreateProject, Project};
use omnivore_core::storage::Database;
use omnivore_core::validation::{is_safe_repo_path, is_valid_repo_slug};
use serde::Deserialize;

const MAX_DESCRIPTION_LEN: usize = 1024;

pub async fn list_projects(State(db): State<Database>) -> Result<Json<Vec<Project>>, StatusCode> {
    db.list_projects()
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn create_project(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    headers: HeaderMap,
    Json(mut input): Json<CreateProject>,
) -> Result<(StatusCode, Json<Project>), (StatusCode, String)> {
    let policy = policy
        .map(|axum::Extension(p)| p)
        .unwrap_or_else(AuthPolicy::from_env);
    let key = authenticate_project_write_with_policy(&db, &policy, &headers).await?;
    input.id = input.id.trim().to_string();
    input.name = input.name.trim().to_string();
    omnivore_core::validation::validate_project_id(&input.id)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    omnivore_core::validation::validate_project_name(&input.name)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    enforce_project_scope(key.as_ref(), &input.id)?;
    validate_description_field(input.description.as_deref())?;
    validate_repo_field(input.github_repo.as_deref())?;
    input.github_repo = input
        .github_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    input.source_root = normalize_and_validate_source_root(input.source_root.as_deref())?;
    validate_threshold("line_threshold", input.line_threshold)?;
    validate_threshold("branch_threshold", input.branch_threshold)?;
    validate_threshold("line_warn_threshold", input.line_warn_threshold)?;
    validate_threshold("branch_warn_threshold", input.branch_warn_threshold)?;

    db.create_project(&input)
        .await
        .map(|p| (StatusCode::CREATED, Json(p)))
        .map_err(|e| {
            let is_unique = e
                .as_database_error()
                .is_some_and(|de| de.is_unique_violation());
            if is_unique {
                (StatusCode::CONFLICT, "Project already exists".to_string())
            } else {
                tracing::error!(error = %e, project_id = %input.id, "Project creation failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to create project".to_string(),
                )
            }
        })
}

#[derive(Debug, Deserialize)]
pub struct UpdateProject {
    #[serde(default)]
    pub github_repo: Option<String>,
    #[serde(default)]
    pub source_root: Option<String>,
}

pub async fn update_project(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<UpdateProject>,
) -> Result<Json<Project>, (StatusCode, String)> {
    // `github_repo` decides which repository the dashboard will fetch source
    // from and comment on, so changing it is a privileged operation — it used
    // to be writable by any anonymous caller.
    let policy = policy
        .map(|axum::Extension(p)| p)
        .unwrap_or_else(AuthPolicy::from_env);
    let key = authenticate_project_write_with_policy(&db, &policy, &headers).await?;
    enforce_project_scope(key.as_ref(), &project_id)?;
    validate_repo_field(input.github_repo.as_deref())?;

    let github_repo = input
        .github_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let source_root = normalize_and_validate_source_root(input.source_root.as_deref())?;

    db.update_project_settings(&project_id, github_repo, source_root.as_deref())
        .await
        .map_err(|e| {
            tracing::error!(error = %e, %project_id, "Project update failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to update project".to_string(),
            )
        })?
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, "Project not found".to_string()))
}

fn validate_threshold(name: &str, value: Option<f64>) -> Result<(), (StatusCode, String)> {
    if let Some(v) = value
        && (!v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Invalid {name}: expected a finite number in 0.0..=1.0"),
        ));
    }
    Ok(())
}

/// Reject a `github_repo` that isn't a plain `owner/name` slug, so an invalid
/// value can never be persisted and later interpolated into a GitHub URL.
fn validate_repo_field(repo: Option<&str>) -> Result<(), (StatusCode, String)> {
    match repo {
        None => Ok(()),
        Some(r) if r.trim().is_empty() => Ok(()),
        Some(r) if is_valid_repo_slug(r.trim()) => Ok(()),
        Some(r) => Err((
            StatusCode::BAD_REQUEST,
            format!("Invalid github_repo '{r}' — expected owner/name"),
        )),
    }
}

fn normalize_and_validate_source_root(
    source_root: Option<&str>,
) -> Result<Option<String>, (StatusCode, String)> {
    let Some(raw) = source_root else {
        return Ok(None);
    };
    let normalized = raw.trim().replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 512 || !is_safe_repo_path(trimmed) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid source_root: must be a relative repository path without '..', '//', or control characters".to_string(),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_description_field(desc: Option<&str>) -> Result<(), (StatusCode, String)> {
    let Some(d) = desc else {
        return Ok(());
    };
    if d.len() > MAX_DESCRIPTION_LEN {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Invalid description: must be at most {MAX_DESCRIPTION_LEN} bytes"),
        ));
    }
    if d.chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid description: control characters are not allowed".to_string(),
        ));
    }
    Ok(())
}
