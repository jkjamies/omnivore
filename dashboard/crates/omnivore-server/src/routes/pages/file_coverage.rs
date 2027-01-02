use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum_extra::extract::cookie::CookieJar;
use omnivore_core::model::coverage::FileCoverage;
use omnivore_core::model::project::Project;
use omnivore_core::storage::Database;

use super::{
    fmt_delta_html, fmt_pct_val, html_escape, rate_color_with_threshold, url_encode_query,
};
use crate::routes::auth;
use crate::routes::coverage::SeriesParams;

/// Ceiling on rows rendered when there is no source to show alongside them.
///
/// Larger than any file anyone reads in a browser, and small enough that a
/// stored bad line number costs a long page rather than the process.
const MAX_RENDERED_LINES: i32 = 50_000;

#[derive(Debug, Clone, PartialEq)]
pub enum LineStatus {
    Covered,
    Uncovered,
    None,
}

pub struct LineRow {
    pub number: i32,
    pub hits: i64,
    pub status: LineStatus,
    pub css_class: &'static str,
    pub code: String,
}

#[derive(Template)]
#[template(path = "file_coverage.html")]
struct FileCoveragePage {
    project: Project,
    file_path: String,
    file: FileCoverage,
    target: String,
    source: String,
    line_delta: Option<f64>,
    branch_delta: Option<f64>,
    line_threshold: f64,
    branch_threshold: f64,
    line_warn_threshold: f64,
    branch_warn_threshold: f64,
}

fn build_line_rows(file: &FileCoverage, include_source: bool) -> Vec<LineRow> {
    let mut hit_map = std::collections::HashMap::with_capacity(file.lines.len());
    for line in &file.lines {
        hit_map.insert(line.line_number, line.hit_count);
    }

    let source_lines: Vec<&str> = if include_source {
        file.source_content
            .as_deref()
            .map(|s| s.lines().take(MAX_RENDERED_LINES as usize).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let max_line = if !source_lines.is_empty() {
        source_lines.len().min(MAX_RENDERED_LINES as usize) as i32
    } else if !include_source && file.source_content.is_some() {
        // Initial page render with embedded source: compute line count without
        // cloning every source line string into `LineRow::code`.
        let src_count = file
            .source_content
            .as_deref()
            .map(|s| s.lines().take(MAX_RENDERED_LINES as usize).count())
            .unwrap_or(0);
        if src_count > 0 {
            src_count as i32
        } else if file.lines.is_empty() {
            return vec![];
        } else {
            file.lines
                .iter()
                .map(|l| l.line_number)
                .max()
                .unwrap_or(1)
                .min(MAX_RENDERED_LINES)
        }
    } else if file.lines.is_empty() {
        return vec![];
    } else {
        // With no source to display, the page still renders one row per line
        // up to the highest line with coverage — so this number comes from
        // stored data and decides how much this request allocates.
        //
        // Ingest now rejects implausible line numbers, but a database
        // written before that does not get retroactively cleaned, and this
        // is a *read* path: whoever opens the page pays. Bound it here too,
        // so upgrading is enough to stop the bleeding without a migration.
        let highest = file.lines.iter().map(|l| l.line_number).max().unwrap_or(1);
        highest.min(MAX_RENDERED_LINES)
    };

    (1..=max_line)
        .map(|n| {
            let code = if include_source {
                source_lines
                    .get((n - 1) as usize)
                    .unwrap_or(&"")
                    .to_string()
            } else {
                String::new()
            };

            if let Some(&hits) = hit_map.get(&n) {
                if hits > 0 {
                    LineRow {
                        number: n,
                        hits,
                        status: LineStatus::Covered,
                        css_class: "line-covered",
                        code,
                    }
                } else {
                    LineRow {
                        number: n,
                        hits: 0,
                        status: LineStatus::Uncovered,
                        css_class: "line-uncovered",
                        code,
                    }
                }
            } else {
                LineRow {
                    number: n,
                    hits: 0,
                    status: LineStatus::None,
                    css_class: "",
                    code,
                }
            }
        })
        .collect()
}

impl FileCoveragePage {
    fn fmt_pct(&self, rate: &f64) -> String {
        fmt_pct_val(*rate)
    }
    fn rate_color(&self, rate: &f64) -> &'static str {
        rate_color_with_threshold(*rate, self.line_threshold, self.line_warn_threshold)
    }
    fn branch_rate_color(&self, rate: &f64) -> &'static str {
        rate_color_with_threshold(*rate, self.branch_threshold, self.branch_warn_threshold)
    }
    fn fmt_delta(&self, delta: &Option<f64>) -> String {
        fmt_delta_html(*delta)
    }
    fn covered_count(&self) -> usize {
        self.file.lines.iter().filter(|l| l.hit_count > 0).count()
    }
    fn total_count(&self) -> usize {
        self.file.lines.len()
    }
    fn encoded_project_id(&self) -> String {
        omnivore_core::validation::percent_encode_path_segment(&self.project.id)
    }
    fn encoded_file_path(&self) -> String {
        omnivore_core::validation::percent_encode_path(&self.file_path)
    }
    fn can_fetch_source(&self) -> bool {
        let has_source_origin = self
            .project
            .github_repo
            .as_deref()
            .is_some_and(|r| !r.trim().is_empty())
            || self.file.source_content.is_some();
        has_source_origin && !omnivore_core::validation::has_url_dot_segments(&self.file_path)
    }
    fn encoded_target(&self) -> String {
        url_encode_query(&self.target)
    }
    fn encoded_source(&self) -> String {
        url_encode_query(&self.source)
    }
    fn line_rows(&self) -> Vec<LineRow> {
        build_line_rows(&self.file, false)
    }
}

pub async fn file_coverage_page(
    State(db): State<Database>,
    Path((project_id, file_path)): Path<(String, String)>,
    Query(series_params): Query<SeriesParams>,
) -> Result<Html<String>, StatusCode> {
    let project = db
        .get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    let (file, target, source, line_delta, branch_delta) =
        find_file_with_delta(&db, &project_id, &file_path, &series_params).await?;

    let global_settings = db.get_global_settings().await.unwrap_or_default();
    let line_threshold = project
        .line_threshold
        .unwrap_or(global_settings.default_line_threshold);
    let branch_threshold = project
        .branch_threshold
        .unwrap_or(global_settings.default_branch_threshold);
    let line_warn_threshold = project
        .line_warn_threshold
        .unwrap_or(global_settings.default_line_warn_threshold);
    let branch_warn_threshold = project
        .branch_warn_threshold
        .unwrap_or(global_settings.default_branch_warn_threshold);

    let page = FileCoveragePage {
        project,
        file_path,
        file,
        target,
        source,
        line_delta,
        branch_delta,
        line_threshold,
        branch_threshold,
        line_warn_threshold,
        branch_warn_threshold,
    };
    let html = page
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Html(html))
}

pub async fn file_source_fragment(
    State(db): State<Database>,
    policy: Option<axum::Extension<auth::AuthPolicy>>,
    jar: CookieJar,
    Path((project_id, file_path)): Path<(String, String)>,
    Query(series_params): Query<SeriesParams>,
) -> Result<Html<String>, StatusCode> {
    let policy = policy
        .map(|axum::Extension(p)| p)
        .unwrap_or_else(auth::AuthPolicy::from_env);

    // Source viewing is gated separately from coverage numbers. This endpoint
    // reaches into GitHub with a *token* — the caller's if they are logged in,
    // otherwise the server's — and caches whatever comes back. Left ungated it
    // is a confused deputy: an anonymous visitor triggers a fetch that spends
    // the server's credentials, private repository source lands in
    // `source_cache`, and every later visitor is served it straight from the
    // cache. Check the session BEFORE touching the database or deserializing
    // multi-MB `files_json` blobs so unauthenticated requests neither waste
    // resources nor probe project/file existence.
    let viewer = if policy.oauth_enabled() {
        match auth::extract_user(&db, &jar).await {
            Some(user) => {
                if !auth::is_authorized_viewer_with_policy(&db, &policy, &user).await {
                    return Err(StatusCode::FORBIDDEN);
                }
                Some(user)
            }
            None => return Err(StatusCode::UNAUTHORIZED),
        }
    } else {
        None
    };

    let project = db
        .get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    // Authorize project-level source access BEFORE deserializing multi-MB
    // `files_json` blobs across all series so unauthorized users cannot force
    // repeated heavy JSON parsing or probe file-path existence (404 vs 403).
    if let Some(ref user) = viewer {
        match project.github_repo.as_deref() {
            Some(repo) => {
                if !auth::can_read_repo_with_policy(&db, &policy, user, repo).await {
                    return Err(StatusCode::FORBIDDEN);
                }
            }
            None if policy.github_org.is_none() && policy.allowed_users.is_empty() => {
                // With OAuth enabled and no org/user allowlist boundary, any
                // GitHub.com account can sign in. Unlinked projects have no
                // repository permissions to check against, so gate embedded
                // source to dashboard admins (mirroring `has_project_write`).
                if !auth::is_dashboard_admin_with_policy(&db, &policy, user).await {
                    return Err(StatusCode::FORBIDDEN);
                }
            }
            None => {}
        }
    }

    let (mut file, commit_sha, _, _) =
        find_file_across_targets(&db, &project_id, &file_path, &series_params).await?;

    if let Some(repo) = &project.github_repo
        && file.source_content.is_none()
    {
        // Pin source lookups to the snapshot's commit SHA when available so
        // coverage line numbers always align with the exact source revision.
        let pinned_sha = commit_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let commit_ref = pinned_sha.unwrap_or("");
        // Scope the cache key unambiguously by `source_root` + NUL so
        // monorepo projects sharing `github_repo` can never collide in
        // `source_cache` even across boundary splits (`a`+`b/c` vs `a/b`+`c`).
        let cache_key_path = match project
            .source_root
            .as_deref()
            .map(|s| s.trim().trim_matches('/'))
            .filter(|s| !s.is_empty())
        {
            Some(root) => format!("{root}\0{file_path}"),
            None => file_path.clone(),
        };
        if let Ok(Some(cached)) = db
            .get_cached_source(repo, &cache_key_path, commit_ref)
            .await
        {
            file.source_content = Some(cached);
        } else {
            // Prefer the logged-in user's token so the fetch carries that
            // user's own repository access. Fall back to the server token only
            // when OAuth is off — i.e. when the operator has already declared
            // the whole instance open.
            let user_token = viewer.as_ref().map(|u| u.github_token.clone());
            let env_token = if viewer.is_some() {
                None
            } else {
                std::env::var("GITHUB_TOKEN")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            };
            let effective_token = user_token.as_deref().or(env_token.as_deref());

            if let Some(ref u) = viewer {
                tracing::info!(username = %u.username, "Source fetch using logged-in user's token");
            } else if env_token.is_some() {
                tracing::info!("Source fetch using server GITHUB_TOKEN (open instance)");
            } else {
                tracing::info!("Source fetch with no token (public repos only)");
            }

            // Resolve the coverage path to the actual repo path via Git Trees API,
            // preferring candidates under project.source_root when configured.
            let resolved = omnivore_core::github::source::resolve_file_path(
                repo,
                &file_path,
                project.source_root.as_deref(),
                effective_token,
            )
            .await;

            if let Some(repo_path) = resolved {
                let content = omnivore_core::github::source::fetch_source(
                    repo,
                    &repo_path,
                    pinned_sha,
                    effective_token,
                )
                .await;
                if let Some(src) = content {
                    let _ = db
                        .cache_source(repo, &cache_key_path, commit_ref, &src)
                        .await;
                    file.source_content = Some(src);
                }
            }
        }
    }

    let rows = build_line_rows(&file, true);
    let mut html = String::with_capacity(rows.len() * 128);
    for line in &rows {
        html.push_str(&format!(
            r#"<tr class="{}"><td class="line-gutter">{}</td><td class="line-num">{}</td><td class="line-hits">{}</td><td class="line-code"><pre>{}</pre></td></tr>"#,
            line.css_class,
            match line.status {
                LineStatus::Covered => r#"<span class="gutter-mark gutter-covered"></span>"#,
                LineStatus::Uncovered => r#"<span class="gutter-mark gutter-uncovered"></span>"#,
                LineStatus::None => "",
            },
            line.number,
            match line.status {
                // Only show a count when the producer actually tracked one.
                // The Omnivore agent uses boolean probes, so its "hits" are
                // always 0 or 1 — rendering "1x" on every covered line implied
                // an execution count that was never measured. Formats that do
                // carry real counts (JaCoCo's `ci`) still show them.
                LineStatus::Covered if line.hits > 1 => {
                    format!(r#"<span class="hit-badge hit-covered">{}&times;</span>"#, line.hits)
                }
                LineStatus::Covered => {
                    r#"<span class="hit-badge hit-covered" title="covered">&check;</span>"#.to_string()
                }
                LineStatus::Uncovered => {
                    r#"<span class="hit-badge hit-uncovered" title="not covered">&times;</span>"#.to_string()
                }
                LineStatus::None => String::new(),
            },
            html_escape(&line.code),
        ));
    }
    Ok(Html(html))
}

fn filter_series(series: Vec<(String, String)>, params: &SeriesParams) -> Vec<(String, String)> {
    let want_target = params.target.as_deref().filter(|s| !s.is_empty());
    let want_source = params.source.as_deref().filter(|s| !s.is_empty());
    series
        .into_iter()
        .filter(|(t, s)| {
            want_target.is_none_or(|wt| wt.eq_ignore_ascii_case(t))
                && want_source.is_none_or(|ws| ws.eq_ignore_ascii_case(s))
        })
        .collect()
}

async fn find_file_across_targets(
    db: &Database,
    project_id: &str,
    file_path: &str,
    params: &SeriesParams,
) -> Result<(FileCoverage, Option<String>, String, String), StatusCode> {
    let series = filter_series(
        db.get_series_for_project(project_id)
            .await
            .unwrap_or_default(),
        params,
    );

    for (tname, sname) in &series {
        if let Ok(Some(snap)) = db
            .get_latest_snapshot_by_series(project_id, tname, sname)
            .await
        {
            let files: Vec<FileCoverage> = snap
                .files_json
                .as_ref()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default();
            if let Some(f) = files.into_iter().find(|f| f.path == file_path) {
                return Ok((f, snap.commit_sha, tname.clone(), sname.clone()));
            }
        }
    }

    Err(StatusCode::NOT_FOUND)
}

async fn find_file_with_delta(
    db: &Database,
    project_id: &str,
    file_path: &str,
    params: &SeriesParams,
) -> Result<(FileCoverage, String, String, Option<f64>, Option<f64>), StatusCode> {
    let series = filter_series(
        db.get_series_for_project(project_id)
            .await
            .unwrap_or_default(),
        params,
    );

    for (tname, sname) in &series {
        let snaps = db
            .get_snapshots_for_project_by_series(project_id, tname, sname, 2)
            .await
            .unwrap_or_default();

        if let Some(snap) = snaps.first() {
            let files: Vec<FileCoverage> = snap
                .files_json
                .as_ref()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default();
            if let Some(f) = files.into_iter().find(|f| f.path == file_path) {
                let (line_delta, branch_delta) = if let Some(prev) = snaps.get(1) {
                    let prev_files: Vec<omnivore_core::model::coverage::FileRateSummary> = prev
                        .files_json
                        .as_ref()
                        .and_then(|json| serde_json::from_str(json).ok())
                        .unwrap_or_default();
                    if let Some(pf) = prev_files.iter().find(|pf| pf.path == file_path) {
                        (
                            Some(f.line_rate - pf.line_rate),
                            Some(f.branch_rate - pf.branch_rate),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
                return Ok((f, tname.clone(), sname.clone(), line_delta, branch_delta));
            }
        }
    }

    Err(StatusCode::NOT_FOUND)
}
