use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use omnivore_core::storage::Database;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct ReportQuery {
    format: Option<String>,
    current: Option<String>,
    baseline: Option<String>,
}

pub async fn export_report(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    Query(params): Query<ReportQuery>,
) -> Result<Response, StatusCode> {
    let project = db
        .get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    let series = db
        .get_series_for_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // Get "current" snapshots — either from the user-picked snapshot or latest per series.
    // When `?current=<id>` is explicitly provided, return 404 if it does not exist
    // or belongs to another project instead of silently falling back to Latest.
    let mut current_snapshots = Vec::new();
    if let Some(current_id) = params.current.as_deref().filter(|s| !s.is_empty()) {
        let picked = db
            .get_snapshot_by_id(current_id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .filter(|s| s.project_id == project_id)
            .ok_or(StatusCode::NOT_FOUND)?;
        let picked_date = picked.created_at.to_rfc3339();
        let picked_target = picked.target.clone();
        let picked_source = picked.source.clone();
        current_snapshots.push(picked);
        for (tname, sname) in &series {
            if tname == &picked_target && sname == &picked_source {
                continue;
            }
            if let Ok(Some(snap)) = db
                .get_snapshot_closest_to_date_by_series(&project_id, tname, sname, &picked_date)
                .await
            {
                current_snapshots.push(snap);
            }
        }
    } else {
        for (tname, sname) in &series {
            if let Ok(Some(snap)) = db
                .get_latest_snapshot_by_series(&project_id, tname, sname)
                .await
            {
                current_snapshots.push(snap);
            }
        }
    }

    if current_snapshots.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }

    // Get baseline snapshots aligned 1:1 with `current_snapshots` by `(target, source)`.
    // Baselines only contribute summary deltas (never per-file breakdowns), so
    // query `SnapshotSummary` rows without loading multi-MB `files_json` blobs.
    let summary_to_snapshot = |s: omnivore_core::model::coverage::SnapshotSummary| {
        omnivore_core::model::coverage::CoverageSnapshot {
            id: s.id,
            project_id: s.project_id,
            commit_sha: s.commit_sha,
            branch: s.branch,
            target: s.target,
            source: s.source,
            line_rate: s.line_rate,
            branch_rate: s.branch_rate,
            lines_covered: s.lines_covered,
            lines_total: s.lines_total,
            branches_covered: s.branches_covered,
            branches_total: s.branches_total,
            file_count: s.file_count,
            created_at: s.created_at,
            files_json: None,
        }
    };

    let mut baseline_snapshots: Vec<Option<omnivore_core::model::coverage::CoverageSnapshot>> =
        Vec::with_capacity(current_snapshots.len());
    let baseline_id = params.baseline.as_deref().filter(|s| !s.is_empty());

    if let Some(baseline_id) = baseline_id
        && let Ok(Some(baseline_summary)) = db.get_snapshot_summary_by_id(baseline_id).await
        && baseline_summary.project_id == project_id
    {
        let baseline_date = baseline_summary.created_at.to_rfc3339();
        for cur in &current_snapshots {
            let summary =
                if cur.target == baseline_summary.target && cur.source == baseline_summary.source {
                    Some(summary_to_snapshot(baseline_summary.clone()))
                } else {
                    db.get_snapshot_summary_closest_to_date_by_series(
                        &project_id,
                        &cur.target,
                        &cur.source,
                        &baseline_date,
                    )
                    .await
                    .ok()
                    .flatten()
                    .map(summary_to_snapshot)
                };
            let snap = summary.filter(|s| s.id != cur.id);
            baseline_snapshots.push(snap);
        }
    }

    if baseline_snapshots.is_empty() {
        baseline_snapshots = current_snapshots.iter().map(|_| None).collect();
    }

    let global = db.get_global_settings().await.unwrap_or_default();
    let thresholds = omnivore_core::report::ReportThresholds {
        line_good: project
            .line_threshold
            .unwrap_or(global.default_line_threshold),
        line_warn: project
            .line_warn_threshold
            .unwrap_or(global.default_line_warn_threshold),
    };

    let report = omnivore_core::report::build_export_report_with_thresholds(
        &project,
        &current_snapshots,
        &baseline_snapshots,
        thresholds,
    );

    // project_id is interpolated into a Content-Disposition filename. A quote
    // or control character there produces a malformed header (axum then drops
    // the response entirely), so reduce it to characters that are safe in a
    // filename.
    let safe_id = sanitize_filename(&project_id);

    let format = params.format.as_deref().unwrap_or("md");
    match format {
        "json" => {
            let body = omnivore_core::report::render_json(&report);
            Ok((
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (
                        header::CONTENT_DISPOSITION,
                        &format!("attachment; filename=\"omnivore-report-{}.json\"", safe_id),
                    ),
                ],
                body,
            )
                .into_response())
        }
        _ => {
            let body = omnivore_core::report::render_markdown(&report);
            Ok((
                [
                    (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
                    (
                        header::CONTENT_DISPOSITION,
                        &format!("attachment; filename=\"omnivore-report-{}.md\"", safe_id),
                    ),
                ],
                body,
            )
                .into_response())
        }
    }
}

/// Reduce a project ID to characters safe inside a quoted `filename=` value.
///
/// Project IDs come from uploaded reports, so they can contain quotes, spaces,
/// or control characters — all of which corrupt the header.
fn sanitize_filename(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(100)
        .collect();
    if cleaned.trim_matches('-').is_empty() {
        "project".to_string()
    } else {
        cleaned
    }
}
