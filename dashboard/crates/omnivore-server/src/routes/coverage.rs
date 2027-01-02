use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use omnivore_core::github;
use omnivore_core::model::coverage::{CoverageSnapshot, target as coverage_target};
use omnivore_core::parsers::{
    CoverageFormat, IngestMeta, cobertura_xml, go_coverprofile, jacoco_xml, lcov, llvm_cov,
    omnivore_json, python_coverage,
};
use omnivore_core::storage::Database;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use tokio::sync::Semaphore;

/// Bound concurrent outbound GitHub API integration sequences triggered by
/// ingest bursts so slow or throttled GitHub responses cannot exhaust sockets.
static GITHUB_API_CONCURRENCY: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(16));

/// Query parameters for the universal ingest endpoint.
#[derive(Deserialize, Default)]
pub struct IngestParams {
    /// Explicit format: "omnivore", "lcov", "llvm-cov", "go", "python", "kover",
    /// "jacoco", or "cobertura". Auto-detected from the body if omitted.
    pub format: Option<String>,
    /// Optional coverage target/flag override (e.g. "unit", "integration",
    /// "JVM_UNIT", "ANDROID_INSTRUMENTED"). Supported across all formats.
    pub target: Option<String>,
    /// Project ID (required for non-Omnivore formats, ignored for omnivore JSON).
    pub project_id: Option<String>,
    /// Project name (optional; defaults to project_id for non-Omnivore formats).
    pub project_name: Option<String>,
    /// Commit SHA (optional, for non-Omnivore formats).
    pub commit_sha: Option<String>,
    /// Branch name (optional, for non-Omnivore formats).
    pub branch: Option<String>,
    /// GitHub repo slug for PR comments (e.g., "owner/repo").
    pub github_repo: Option<String>,
    /// PR number to comment on.
    pub pr_number: Option<u64>,
    /// Base branch to compare against (default: "main").
    pub base_branch: Option<String>,
}

/// Ingest a coverage report in any supported format: Omnivore JSON, lcov,
/// llvm-cov export JSON, Go coverprofile, Python coverage.py JSON, Kover XML,
/// JaCoCo XML, or Cobertura XML.
///
/// Format is auto-detected from content, or can be specified via `?format=` query param.
/// For external formats, project metadata should be provided via query params:
/// `?format=lcov&project_id=my-app&project_name=My+App&commit_sha=abc123&branch=main`
///
/// PR comments: pass `github_repo`, `pr_number`, and optionally `base_branch` as query params.
/// The GitHub token can be provided via `X-GitHub-Token` header or the server's `GITHUB_TOKEN` env var.
pub async fn ingest_coverage(
    State(db): State<Database>,
    // Read the peer address out of extensions rather than extracting
    // ConnectInfo directly: it is only populated when the server runs with
    // `into_make_service_with_connect_info`, and requiring it would make the
    // handler unusable from tests that drive the router directly.
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    Query(params): Query<IngestParams>,
    body: axum::body::Body,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    // Bound how fast a single client can create projects and snapshots. In open
    // mode this endpoint is unauthenticated, so without a limit it is unbounded
    // row creation from anyone who can reach the port. Check rate limit and
    // API key auth *before* buffering up to 32 MiB of request payload.
    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    if let Err(err) = crate::routes::rate_limit::check_bucket(
        crate::routes::rate_limit::RateLimitBucket::Ingest,
        &crate::routes::rate_limit::client_key(&headers, peer_ip),
        1,
    ) {
        return err.into_response();
    }

    match ingest_coverage_inner(db, extensions, headers, params, body).await {
        Ok(ok) => ok.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn ingest_coverage_inner(
    db: Database,
    extensions: axum::http::Extensions,
    headers: axum::http::HeaderMap,
    params: IngestParams,
    body: axum::body::Body,
) -> Result<(StatusCode, Json<IngestResponse>), (StatusCode, String)> {
    let policy = extensions
        .get::<crate::routes::auth::AuthPolicy>()
        .cloned()
        .unwrap_or_else(crate::routes::auth::AuthPolicy::from_env);
    let validated_key =
        crate::routes::api_auth::authenticate_write_with_policy(&db, &policy, &headers).await?;

    let limit = crate::max_upload_bytes();
    let bytes = axum::body::to_bytes(body, limit).await.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("length limit exceeded") {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("Payload exceeds maximum upload size of {limit} bytes"),
            )
        } else {
            (
                StatusCode::BAD_REQUEST,
                format!("Failed to read request body: {e}"),
            )
        }
    })?;
    let body = std::str::from_utf8(&bytes).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "Request body must be valid UTF-8".to_string(),
        )
    })?;

    let format = match params
        .format
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(f) => CoverageFormat::from_str_loose(f).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!(
                    "Unknown format: {f}. Use omnivore, lcov, llvm-cov, go, python, kover, jacoco, or cobertura"
                ),
            )
        })?,
        None => CoverageFormat::detect(body).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "Could not detect format. Specify ?format= query parameter".into(),
            )
        })?,
    };

    // Validate optional target/flag override across all formats.
    let target_override = match params.target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Some(coverage_target::normalize(t).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!(
                    "Invalid target '{t}'. Targets must be 1-64 characters of ASCII letters, digits, '_', or '-'."
                ),
            )
        })?),
        None => None,
    };

    // Every format that lacks embedded project info reads it from the same query
    // params, so build the shared metadata once.
    let meta = IngestMeta {
        project_id: params.project_id.clone(),
        project_name: params.project_name.clone(),
        commit_sha: params.commit_sha.clone(),
        branch: params.branch.clone(),
        target: target_override.clone(),
    };

    let (report, mut snapshot) = match format {
        CoverageFormat::Omnivore => {
            omnivore_json::parse_with_target(body, target_override.as_deref()).map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Invalid omnivore JSON: {e}"),
                )
            })?
        }
        CoverageFormat::Lcov => lcov::parse(body, &meta)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid lcov: {e}")))?,
        CoverageFormat::LlvmCov => llvm_cov::parse(body, &meta).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid llvm-cov export: {e}"),
            )
        })?,
        CoverageFormat::GoCoverprofile => go_coverprofile::parse(body, &meta).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid Go coverprofile: {e}"),
            )
        })?,
        CoverageFormat::PythonCoverage => python_coverage::parse(body, &meta).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid Python coverage.py JSON: {e}"),
            )
        })?,
        CoverageFormat::Jacoco | CoverageFormat::Kover => {
            // JaCoCo XML doesn't encode its execution environment; default to
            // JVM unit coverage, overridable via ?target=. Provenance comes from
            // the format alias (kover vs jacoco).
            let target = target_override
                .as_deref()
                .unwrap_or(coverage_target::JVM_UNIT);
            jacoco_xml::parse(body, &meta, target, format.source()).map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Invalid JaCoCo/Kover XML: {e}"),
                )
            })?
        }
        CoverageFormat::Cobertura => cobertura_xml::parse(body, &meta).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid Cobertura XML: {e}"),
            )
        })?,
    };
    // Release the raw upload buffer (up to 32+ MiB) immediately after parsing
    // before SQLite writes and outbound GitHub calls.
    drop(bytes);

    // Validate & normalize metadata across ALL formats (including embedded
    // fields in Omnivore JSON) before scope checks or autocreate so malformed
    // IDs, legacy target aliases, or control chars can never enter SQLite.
    omnivore_core::validation::validate_project_id(&snapshot.project_id)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    omnivore_core::validation::validate_project_name(&report.project.name)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    snapshot.target = coverage_target::normalize(&snapshot.target).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            format!(
                "Invalid target '{}'. Targets must be 1-64 characters of ASCII letters, digits, '_', or '-'.",
                snapshot.target
            ),
        )
    })?;
    let source_trimmed = snapshot.source.trim();
    let valid_source = (1..=64).contains(&source_trimmed.len())
        && source_trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid_source {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Invalid source '{}'. Sources must be 1-64 characters of ASCII letters, digits, '_', or '-'.",
                snapshot.source
            ),
        ));
    }
    snapshot.source = source_trimmed.to_ascii_lowercase();
    if let Some(ref mut branch) = snapshot.branch {
        let trimmed = branch.trim().to_string();
        if trimmed.is_empty() {
            snapshot.branch = None;
        } else if trimmed.len() > 256 || trimmed.chars().any(|c| c.is_control()) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Invalid branch name (max 256 bytes, no control characters)".into(),
            ));
        } else {
            *branch = trimmed;
        }
    }
    if let Some(ref mut sha) = snapshot.commit_sha {
        let trimmed = sha.trim().to_string();
        if trimmed.is_empty() {
            snapshot.commit_sha = None;
        } else if trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Invalid commit_sha (max 128 bytes, no control characters)".into(),
            ));
        } else {
            *sha = trimmed;
        }
    }

    // Project-scoped key: verify it matches the project being uploaded to
    crate::routes::api_auth::enforce_project_scope(validated_key.as_ref(), &snapshot.project_id)?;

    // Closed mode: say plainly that the project is unknown, rather than let
    // ingest_snapshot refuse it and surface as a 500. A mistyped project_id in
    // CI is exactly what this setting exists to catch.
    let preloaded_project = if !db.allows_project_autocreate() {
        let existing = db.get_project(&snapshot.project_id).await.map_err(|e| {
            tracing::error!(error = %e, "Project lookup failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to look up project".to_string(),
            )
        })?;
        if existing.is_none() {
            return Err((
                StatusCode::NOT_FOUND,
                format!(
                    "Project '{}' does not exist. Create it first, or set \
                     OMNIVORE_ALLOW_PROJECT_AUTOCREATE=true on the dashboard.",
                    snapshot.project_id
                ),
            ));
        }
        existing
    } else {
        None
    };

    // Validate optional PR number early so SQLite i64 casts never overflow or store 0.
    if let Some(pr) = params.pr_number
        && (pr == 0 || i64::try_from(pr).is_err())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid pr_number: must be a positive integer".to_string(),
        ));
    }

    // Capture previous line rate on the same branch & series (falling back to
    // branch-agnostic lookup only when branch is unset) so feature-branch
    // uploads never trigger false coverage_drop alerts on main.
    let previous_line_rate = match snapshot.branch.as_deref().filter(|b| !b.is_empty()) {
        Some(branch) => db
            .get_snapshot_summaries_by_series_and_branch(
                &snapshot.project_id,
                &snapshot.target,
                &snapshot.source,
                branch,
                1,
            )
            .await
            .ok()
            .and_then(|v| v.into_iter().next())
            .map(|s| s.line_rate),
        None => db
            .get_latest_snapshot_summary_by_series(
                &snapshot.project_id,
                &snapshot.target,
                &snapshot.source,
            )
            .await
            .ok()
            .flatten()
            .map(|s| s.line_rate),
    };

    let project_name = report.project.name.trim().to_string();
    // Free the full parsed CoverageReport (including any embedded source
    // content) before DB ingest and outbound GitHub I/O; keep only `files`
    // when a PR diff will be computed against them.
    let mut report_files = {
        let keep_files = params.pr_number.is_some()
            && params
                .github_repo
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
        let r = report;
        if keep_files { Some(r.files) } else { None }
    };
    let ratchet = db.ingest_snapshot(&snapshot, Some(&project_name))
        .await
        .map_err(|e| {
            // Don't hand raw sqlx errors (schema, paths, constraint names) to
            // an unauthenticated caller.
            tracing::error!(error = %e, project_id = %snapshot.project_id, "Snapshot ingest failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to store coverage snapshot".to_string(),
            )
        })?;

    let mut warnings = Vec::new();
    let mut gate_passed = true;
    if ratchet.line_floor_violated {
        gate_passed = false;
        if let Some(floor) = ratchet.line_floor {
            warnings.push(format!(
                "Line coverage {:.1}% is below ratchet floor {:.1}%",
                snapshot.line_rate * 100.0,
                floor * 100.0
            ));
        }
    }
    if ratchet.branch_floor_violated {
        gate_passed = false;
        if let Some(floor) = ratchet.branch_floor {
            warnings.push(format!(
                "Branch coverage {:.1}% is below ratchet floor {:.1}%",
                snapshot.branch_rate * 100.0,
                floor * 100.0
            ));
        }
    }

    let mut patch_line_rate: Option<f64> = None;

    // GitHub integration: PR diff/patch coverage, PR comment, and commit status check.
    if let Some(repo) = params
        .github_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // The caller names the repo, and the server may hold a GITHUB_TOKEN with
        // write access to many repositories. Without a check, anyone able to reach
        // ingest could make the dashboard post arbitrary comments/statuses anywhere
        // that token reaches, under the operator's identity. So:
        //   * the slug must be well-formed, and
        //   * the server's own token is only used when the repo matches what
        //     the project is configured with. A caller supplying their own
        //     X-GitHub-Token is spending their own authority and is fine.
        let caller_token = headers
            .get("X-GitHub-Token")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let project_record = match preloaded_project {
            Some(p) => Some(p),
            None => db.get_project(&snapshot.project_id).await.ok().flatten(),
        };

        let github_token = if !omnivore_core::validation::is_valid_repo_slug(repo) {
            tracing::warn!(%repo, "Refusing GitHub integration: malformed repository slug");
            None
        } else if caller_token.is_some() {
            caller_token
        } else {
            let linked_repo = project_record.as_ref().and_then(|p| p.github_repo.as_ref());

            match linked_repo {
                // GitHub owner/repo names are case-insensitive.
                Some(linked) if linked.eq_ignore_ascii_case(repo) => std::env::var("GITHUB_TOKEN")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                _ => {
                    tracing::warn!(
                        %repo,
                        project_id = %snapshot.project_id,
                        "Refusing to use the server GITHUB_TOKEN for a repo the project is not linked to"
                    );
                    None
                }
            }
        };

        let has_github_work = params.pr_number.is_some()
            || snapshot
                .commit_sha
                .as_deref()
                .is_some_and(|s| !s.is_empty());

        if let Some(token) = github_token
            && has_github_work
        {
            match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                GITHUB_API_CONCURRENCY.acquire(),
            )
            .await
            {
                Ok(Ok(_gh_permit)) => {
                    let client = github::GitHubClient::new(token, None);
                    let dashboard_url = omnivore_core::webhooks::public_dashboard_url();

                    // Compute PR diff / patch coverage when a PR number is provided.
                    let mut pr_diff_fetched = false;
                    let patch_coverage = if let Some(pr_number) = params.pr_number {
                        match client.get_pr_changed_lines(repo, pr_number).await {
                            Ok(changed_files) => {
                                pr_diff_fetched = true;
                                let source_root = project_record
                                    .as_ref()
                                    .and_then(|p| p.source_root.as_deref());
                                report_files.take().and_then(|files| {
                                    github::compute_patch_coverage(
                                        &changed_files,
                                        &files,
                                        source_root,
                                    )
                                })
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to fetch PR diff for {repo}#{pr_number}: {e}"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    // Drop any remaining parsed file list before outbound comment/status calls.
                    drop(report_files.take());

                    if let Some(ref patch) = patch_coverage {
                        patch_line_rate = Some(patch.line_rate);
                        if let Some(pr_number) = params.pr_number
                            && let Err(e) = db
                                .upsert_pr_patch_coverage(
                                    &snapshot.project_id,
                                    pr_number,
                                    &snapshot.target,
                                    &snapshot.source,
                                    snapshot.commit_sha.as_deref(),
                                    snapshot.branch.as_deref(),
                                    patch,
                                )
                                .await
                        {
                            tracing::warn!(error = %e, "Failed to persist PR patch coverage");
                        }
                        if let Some(min_patch) =
                            project_record.as_ref().and_then(|p| p.patch_threshold)
                            && patch.line_rate < min_patch
                        {
                            gate_passed = false;
                            warnings.push(format!(
                                "Patch coverage {:.1}% ({}/{}) is below minimum threshold {:.1}%",
                                patch.line_rate * 100.0,
                                patch.lines_covered,
                                patch.lines_total,
                                min_patch * 100.0,
                            ));
                        }
                    } else if pr_diff_fetched
                        && let Some(pr_number) = params.pr_number
                        && let Err(e) = db
                            .delete_pr_patch_coverage(
                                &snapshot.project_id,
                                pr_number,
                                &snapshot.target,
                                &snapshot.source,
                            )
                            .await
                    {
                        tracing::warn!(error = %e, "Failed to clear stale PR patch coverage");
                    }

                    // Post or update the series-scoped PR comment and commit status concurrently.
                    let comment_fut = async {
                        if let Some(pr_number) = params.pr_number {
                            let base_branch = params
                                .base_branch
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("main");
                            let baseline = db
                                .get_latest_snapshot_for_branch_and_series(
                                    &snapshot.project_id,
                                    base_branch,
                                    &snapshot.target,
                                    &snapshot.source,
                                )
                                .await
                                .unwrap_or(None);

                            let global_settings =
                                db.get_global_settings().await.unwrap_or_default();
                            let thresholds = github::CommentThresholds {
                                line_good: project_record
                                    .as_ref()
                                    .and_then(|p| p.line_threshold)
                                    .unwrap_or(global_settings.default_line_threshold),
                                line_warn: project_record
                                    .as_ref()
                                    .and_then(|p| p.line_warn_threshold)
                                    .unwrap_or(global_settings.default_line_warn_threshold),
                            };

                            let comment_body = github::generate_comment_full(
                                &snapshot,
                                baseline.as_ref(),
                                patch_coverage.as_ref(),
                                dashboard_url.as_deref(),
                                thresholds,
                            );
                            let marker = github::comment_marker(
                                &snapshot.project_id,
                                &snapshot.target,
                                &snapshot.source,
                            );

                            if let Err(e) = client
                                .post_or_update_comment_with_marker(
                                    repo,
                                    pr_number,
                                    &comment_body,
                                    &marker,
                                )
                                .await
                            {
                                tracing::warn!(
                                    "Failed to post PR comment to {repo}#{pr_number}: {e}"
                                );
                            }
                        }
                    };

                    let status_fut = async {
                        if let Some(sha) = snapshot.commit_sha.as_deref().filter(|s| !s.is_empty())
                        {
                            let state = if gate_passed { "success" } else { "failure" };
                            let context = format!("omnivore/coverage ({})", snapshot.target);
                            let mut desc = format!("Line {:.1}%", snapshot.line_rate * 100.0);
                            if let Some(ref patch) = patch_coverage {
                                desc.push_str(&format!(
                                    " | Patch {:.1}% ({}/{})",
                                    patch.line_rate * 100.0,
                                    patch.lines_covered,
                                    patch.lines_total,
                                ));
                            }
                            if !gate_passed && let Some(first_warn) = warnings.first() {
                                desc.push_str(&format!(" — {first_warn}"));
                            }
                            let target_url = dashboard_url.as_deref().map(|u| {
                                format!(
                                    "{}/projects/{}",
                                    u.trim_end_matches('/'),
                                    omnivore_core::validation::percent_encode_path_segment(
                                        &snapshot.project_id
                                    )
                                )
                            });
                            if let Err(e) = client
                                .post_commit_status(
                                    repo,
                                    sha,
                                    state,
                                    &desc,
                                    target_url.as_deref(),
                                    &context,
                                )
                                .await
                            {
                                tracing::warn!("Failed to post commit status to {repo}@{sha}: {e}");
                            }
                        }
                    };

                    tokio::join!(comment_fut, status_fut);
                }
                _ => {
                    tracing::warn!(
                        %repo,
                        project_id = %snapshot.project_id,
                        "GitHub API concurrency queue saturated; skipping PR comment/status for this upload"
                    );
                    warnings.push(
                        "GitHub API queue saturated; PR patch coverage, comment, and commit status were skipped"
                            .to_string(),
                    );
                }
            }
        } else if params.pr_number.is_some() {
            tracing::warn!(
                "PR comment requested but no usable token — pass X-GitHub-Token, \
                 or link the project to {repo} and set GITHUB_TOKEN on the server"
            );
        }
    }

    // Fire outbound webhook alerts asynchronously so slow receivers never stall CI uploads.
    let mut alert_events = Vec::new();
    let dashboard_url = omnivore_core::webhooks::public_dashboard_url();
    let make_event = |kind: &str| omnivore_core::webhooks::CoverageAlertEvent {
        event: kind.to_string(),
        project_id: snapshot.project_id.clone(),
        project_name: project_name.clone(),
        target: snapshot.target.clone(),
        source: snapshot.source.clone(),
        branch: snapshot.branch.clone(),
        commit_sha: snapshot.commit_sha.clone(),
        line_rate: snapshot.line_rate,
        branch_rate: snapshot.branch_rate,
        previous_line_rate,
        patch_line_rate,
        gate_passed,
        warnings: warnings.clone(),
        dashboard_url: dashboard_url.clone(),
    };
    if !gate_passed {
        alert_events.push(make_event("gate_failed"));
    }
    if ratchet.line_floor_violated || ratchet.branch_floor_violated {
        alert_events.push(make_event("ratchet_violated"));
    }
    if let Some(prev) = previous_line_rate
        && snapshot.line_rate + 0.0005 < prev
    {
        alert_events.push(make_event("coverage_drop"));
    }
    if alert_events.is_empty() {
        // Still allow webhooks subscribed to `all` to receive routine ingest updates.
        alert_events.push(make_event("ingest"));
    }
    omnivore_core::webhooks::spawn_bounded_dispatch(
        db.clone(),
        snapshot.project_id.clone(),
        alert_events,
    );

    Ok((
        StatusCode::CREATED,
        Json(IngestResponse {
            id: snapshot.id,
            project_id: snapshot.project_id,
            format: format!("{format:?}"),
            line_rate: snapshot.line_rate,
            branch_rate: snapshot.branch_rate,
            patch_line_rate,
            gate_passed,
            warnings,
        }),
    ))
}

#[derive(Serialize)]
pub struct IngestResponse {
    pub id: String,
    pub project_id: String,
    pub format: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch_line_rate: Option<f64>,
    pub gate_passed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Selects one `(target, source)` coverage series.
///
/// A project routinely holds several series at once — unit and instrumented
/// tests, or the same target measured by both the Omnivore agent and Kover.
/// Without a selector these endpoints answered "the most recently written row",
/// which alternates between series as CI runs and makes a trend line into a
/// sawtooth between two unrelated measurements. The HTML pages have always
/// iterated series properly; this brings the JSON API in line.
#[derive(Deserialize, Default)]
pub struct SeriesParams {
    /// Execution environment, e.g. `JVM_UNIT`.
    pub target: Option<String>,
    /// Producing tool, e.g. `kover`.
    pub source: Option<String>,
}

impl SeriesParams {
    fn target(&self) -> Option<&str> {
        self.target.as_deref().filter(|s| !s.is_empty())
    }
    fn source(&self) -> Option<&str> {
        self.source.as_deref().filter(|s| !s.is_empty())
    }
}

/// Resolve the series to serve when the caller did not fully specify one.
///
/// Picking the newest row would silently alternate between series, so instead
/// fall back to the project's single series when there is exactly one, and ask
/// the caller to choose when there is more than one. Being explicit beats
/// returning a plausible-looking number from an arbitrary series.
async fn resolve_series(
    db: &Database,
    project_id: &str,
    params: &SeriesParams,
) -> Result<(String, String), StatusCode> {
    let series = db
        .get_series_for_project(project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if series.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }

    let matches: Vec<&(String, String)> = series
        .iter()
        .filter(|(t, s)| {
            params
                .target()
                .is_none_or(|want| want.eq_ignore_ascii_case(t))
                && params
                    .source()
                    .is_none_or(|want| want.eq_ignore_ascii_case(s))
        })
        .collect();

    match matches.as_slice() {
        [] => Err(StatusCode::NOT_FOUND),
        [only] => Ok((only.0.clone(), only.1.clone())),
        // Ambiguous. 300 tells the caller their request matched more than one
        // series and they must narrow it, rather than handing back one at random.
        _ => Err(StatusCode::MULTIPLE_CHOICES),
    }
}

/// Like [`resolve_series`], but when the selection matches several series it
/// picks the one uploaded to most recently instead of failing. For images
/// (the trend embed), which have no way to show a 300: one coherent series
/// beats an error image or a line zig-zagging between several.
pub(crate) async fn resolve_series_or_newest(
    db: &Database,
    project_id: &str,
    params: &SeriesParams,
) -> Option<(String, String)> {
    db.get_newest_series_for_project(project_id, params.target(), params.source())
        .await
        .ok()
        .flatten()
}

/// Get the latest coverage snapshot for a project.
///
/// Accepts `?target=` and `?source=` to select a series. With a single series
/// the parameters are optional; with several, one must be given.
///
/// Embedded `sourceContent` is always stripped from `files_json` here: source
/// code viewing is gated separately behind repo read permissions on
/// `/api/v1/source/{project_id}/files/{*file_path}`.
pub async fn get_latest(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    Query(params): Query<SeriesParams>,
) -> Result<Json<CoverageSnapshot>, StatusCode> {
    let (target, source) = resolve_series(&db, &project_id, &params).await?;

    let mut snap = db
        .get_latest_snapshot_by_series(&project_id, &target, &source)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    if let Some(ref raw_json) = snap.files_json
        && (raw_json.contains("sourceContent") || raw_json.contains("source_content"))
    {
        match serde_json::from_str::<Vec<omnivore_core::model::coverage::FileCoverage>>(raw_json) {
            Ok(mut files) => {
                for f in &mut files {
                    f.source_content = None;
                }
                snap.files_json = serde_json::to_string(&files).ok();
            }
            Err(_) => {
                // Fail closed rather than returning unparsed JSON that may contain source code.
                snap.files_json = None;
            }
        }
    }

    Ok(Json(snap))
}

/// Get coverage trend for a project.
pub async fn get_trend(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    Query(params): Query<TrendParams>,
) -> Result<Json<Vec<TrendPoint>>, StatusCode> {
    let limit = params.limit.unwrap_or(30).clamp(1, 1000);
    let series = SeriesParams {
        target: params.target,
        source: params.source,
    };
    let (target, source) = resolve_series(&db, &project_id, &series).await?;

    let snapshots = db
        .get_snapshot_summaries_by_series(&project_id, &target, &source, limit)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let points: Vec<TrendPoint> = snapshots
        .into_iter()
        .map(|s| TrendPoint {
            commit_sha: s.commit_sha,
            branch: s.branch,
            target: s.target,
            source: s.source,
            line_rate: s.line_rate,
            branch_rate: s.branch_rate,
            lines_covered: s.lines_covered,
            lines_total: s.lines_total,
            created_at: s.created_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(points))
}

// Flat rather than `#[serde(flatten)] series: SeriesParams`: flatten routes
// query deserialization through serde's buffered-map path, which
// serde_urlencoded supports only partially for non-string fields
// (nox/serde_urlencoded#33). Plain fields keep `limit` on the direct path.
#[derive(Deserialize)]
pub struct TrendParams {
    pub limit: Option<i64>,
    pub target: Option<String>,
    pub source: Option<String>,
}

/// List the `(target, source)` series a project has, so a caller hitting a
/// `300 Multiple Choices` from the endpoints above can pick one.
pub async fn list_series(
    State(db): State<Database>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<SeriesInfo>>, StatusCode> {
    let series = db
        .get_series_for_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(
        series
            .into_iter()
            .map(|(target, source)| SeriesInfo { target, source })
            .collect(),
    ))
}

#[derive(Serialize)]
pub struct SeriesInfo {
    pub target: String,
    pub source: String,
}

#[derive(Serialize)]
pub struct TrendPoint {
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub target: String,
    pub source: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub created_at: String,
}
