use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Html;
use omnivore_core::model::coverage::SnapshotSummary;
use omnivore_core::model::project::Project;
use omnivore_core::storage::{ActivityEntry, Database};
use serde::Deserialize;

use super::{
    CompositeSnapshot, FileTreeNode, HotspotFile, TargetSnapshot, TrendEntry, compute_composite,
    fmt_delta_html, fmt_pct_val, html_escape, rate_color_with_threshold,
};

#[derive(Deserialize, Default)]
pub struct ProjectDetailQuery {
    pub branch: Option<String>,
}

/// Snapshot option for export modal dropdowns.
pub struct ExportSnapshotOption {
    pub id: String,
    pub commit_sha_short: String,
    pub date_display: String,
}

#[derive(Template)]
#[template(path = "project_detail.html")]
pub struct ProjectDetailPage {
    project: Project,
    latest: Option<SnapshotSummary>,
    targets: Vec<TargetSnapshot>,
    composite: Option<CompositeSnapshot>,
    export_snapshots: Vec<ExportSnapshotOption>,
    branches: Vec<String>,
    selected_branch: Option<String>,
    ratchet_enabled: bool,
    ratchet_line_floor: Option<f64>,
    ratchet_branch_floor: Option<f64>,
    ratchet_line_passed: bool,
    ratchet_branch_passed: bool,
    line_threshold: f64,
    branch_threshold: f64,
    line_warn_threshold: f64,
    branch_warn_threshold: f64,
    activity: Vec<ActivityEntry>,
    hotspots: Vec<HotspotFile>,
}

fn compute_hotspots(targets: &[TargetSnapshot]) -> Vec<HotspotFile> {
    let mut all: Vec<HotspotFile> = Vec::new();
    for t in targets {
        for f in &t.files {
            let total = f.lines.len() as i64;
            let covered = f.lines.iter().filter(|l| l.hit_count > 0).count() as i64;
            let uncovered = total - covered;
            if uncovered > 0 {
                all.push(HotspotFile {
                    path: f.path.clone(),
                    target: t.target.clone(),
                    source: t.source.clone(),
                    line_rate: f.line_rate,
                    uncovered_lines: uncovered,
                    total_lines: total,
                });
            }
        }
    }
    all.sort_by(|a, b| {
        b.uncovered_lines
            .cmp(&a.uncovered_lines)
            .then_with(|| a.line_rate.total_cmp(&b.line_rate))
    });
    all.truncate(15);
    all
}

fn truncate_sha(sha: &str) -> &str {
    sha.char_indices()
        .nth(7)
        .map(|(idx, _)| &sha[..idx])
        .unwrap_or(sha)
}

impl ProjectDetailPage {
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
    fn short_sha<'a>(&self, sha: &'a str) -> &'a str {
        truncate_sha(sha)
    }
    fn has_trend(&self) -> bool {
        self.targets.iter().any(|t| t.trend.len() > 1)
    }
    fn all_trends_json(&self) -> String {
        let datasets: Vec<serde_json::Value> = self
            .targets
            .iter()
            .map(|t| {
                // Include provenance in the chart label so two series that share a
                // target (e.g. agent vs. Kover JVM_UNIT) stay visually distinct.
                let label = if t.source_label.is_empty() {
                    t.label.clone()
                } else {
                    format!("{} ({})", t.label, t.source_label)
                };
                serde_json::json!({
                    "label": label,
                    "target": t.target,
                    "source": t.source,
                    "data": t.trend,
                })
            })
            .collect();
        super::json_for_script(&datasets, "[]")
    }
    fn hotspots(&self) -> &[HotspotFile] {
        &self.hotspots
    }
    fn series_query(&self, target: &str, source: &str) -> String {
        format!(
            "?target={}&source={}",
            super::url_encode_query(target),
            super::url_encode_query(source),
        )
    }
    fn fmt_activity_time(&self, dt: &chrono::DateTime<chrono::Utc>) -> String {
        dt.format("%b %d, %Y %H:%M").to_string()
    }
    fn activity_short_sha(&self, sha: &Option<String>) -> String {
        sha.as_deref()
            .filter(|s| !s.is_empty())
            .map(truncate_sha)
            .unwrap_or("—")
            .to_string()
    }
    fn ratchet_line_floor_pct(&self) -> String {
        self.ratchet_line_floor
            .map(|v| format!("{:.1}", v * 100.0))
            .unwrap_or_else(|| "—".to_string())
    }
    fn ratchet_branch_floor_pct(&self) -> String {
        self.ratchet_branch_floor
            .map(|v| format!("{:.1}", v * 100.0))
            .unwrap_or_else(|| "—".to_string())
    }
    fn has_hotspots(&self) -> bool {
        !self.hotspots.is_empty()
    }

    fn render_file_tree(
        &self,
        nodes: &[FileTreeNode],
        target: &str,
        source: &str,
        depth: usize,
    ) -> String {
        let mut html = String::new();
        let query = self.series_query(target, source);
        self.render_file_tree_inner(nodes, depth, "", &query, &mut html);
        html
    }

    /// Render the file tree table rows iteratively using an explicit heap stack
    /// so deeply nested trees can never overflow the worker thread's call stack.
    fn render_file_tree_inner(
        &self,
        nodes: &[FileTreeNode],
        initial_depth: usize,
        initial_parent_id: &str,
        series_query: &str,
        html: &mut String,
    ) {
        let encoded_project_id = html_escape(
            &omnivore_core::validation::percent_encode_path_segment(&self.project.id),
        );
        let escaped_series_query = html_escape(series_query);

        let mut stack: Vec<(&FileTreeNode, usize, String)> = Vec::with_capacity(nodes.len());
        for node in nodes.iter().rev() {
            stack.push((node, initial_depth, initial_parent_id.to_string()));
        }

        while let Some((node, depth, parent_id)) = stack.pop() {
            let line_color = rate_color_with_threshold(
                node.line_rate,
                self.line_threshold,
                self.line_warn_threshold,
            );
            let branch_color = rate_color_with_threshold(
                node.branch_rate,
                self.branch_threshold,
                self.branch_warn_threshold,
            );
            let indent_px = depth.saturating_mul(20).saturating_add(12);
            let delta_html = fmt_delta_html(node.line_delta);
            let branch_delta_html = fmt_delta_html(node.branch_delta);

            if node.is_dir {
                let dir_id = html_escape(&node.full_path);
                let hidden = if depth == 0 {
                    ""
                } else {
                    " style=\"display:none;\""
                };
                let file_word = if node.file_count == 1 {
                    "file"
                } else {
                    "files"
                };
                html.push_str(&format!(
                    r#"<tr class="tree-dir" data-depth="{depth}" data-dir="{dir_id}" data-parent="{parent_id}"{hidden}>"#,
                ));
                html.push_str(&format!(
                    r#"<td style="padding-left:{}px;"><button type="button" class="tree-dir-btn" aria-expanded="false"><span class="tree-arrow" aria-hidden="true">&#x25B6;</span> <span class="tree-icon" aria-hidden="true">&#x1F4C1;</span> <strong>{}</strong> <span class="tree-count">({} {file_word})</span></button></td>"#,
                    indent_px,
                    html_escape(&node.name),
                    node.file_count,
                ));
                html.push_str(&format!(
                    r#"<td><span style="font-weight:600;color:{}">{}%</span> {}</td>"#,
                    line_color,
                    fmt_pct_val(node.line_rate),
                    delta_html,
                ));
                html.push_str(&format!(
                    r#"<td><span style="font-weight:600;color:{}">{}%</span> {}</td>"#,
                    branch_color,
                    fmt_pct_val(node.branch_rate),
                    branch_delta_html,
                ));
                html.push_str(&format!(
                    r#"<td><div class="coverage-bar"><div class="coverage-bar-fill" style="width:{}%;--rate:{:.4};"></div></div></td>"#,
                    fmt_pct_val(node.line_rate), node.line_rate,
                ));
                html.push_str("</tr>");

                for child in node.children.iter().rev() {
                    stack.push((child, depth + 1, dir_id.clone()));
                }
            } else {
                let hidden = if depth == 0 {
                    ""
                } else {
                    " style=\"display:none;\""
                };
                html.push_str(&format!(
                    r#"<tr class="tree-file" data-depth="{depth}" data-parent="{parent_id}" data-path="{path}" data-line-rate="{lr:.6}" data-branch-rate="{br:.6}"{hidden}>"#,
                    path = html_escape(&node.full_path),
                    lr = node.line_rate,
                    br = node.branch_rate,
                ));
                if omnivore_core::validation::has_url_dot_segments(&node.full_path) {
                    html.push_str(&format!(
                        r#"<td style="padding-left:{}px;"><span class="file-path">{}</span></td>"#,
                        indent_px,
                        html_escape(&node.name),
                    ));
                } else {
                    html.push_str(&format!(
                        r#"<td style="padding-left:{}px;"><a href="/projects/{}/files/{}{}" class="file-path">{}</a></td>"#,
                        indent_px,
                        encoded_project_id,
                        html_escape(&omnivore_core::validation::percent_encode_path(
                            &node.full_path
                        )),
                        escaped_series_query,
                        html_escape(&node.name),
                    ));
                }
                html.push_str(&format!(
                    r#"<td><span style="font-weight:600;color:{}">{}%</span> {}</td>"#,
                    line_color,
                    fmt_pct_val(node.line_rate),
                    delta_html,
                ));
                html.push_str(&format!(
                    r#"<td><span style="font-weight:600;color:{}">{}%</span> {}</td>"#,
                    branch_color,
                    fmt_pct_val(node.branch_rate),
                    branch_delta_html,
                ));
                html.push_str(&format!(
                    r#"<td><div class="coverage-bar"><div class="coverage-bar-fill" style="width:{}%;--rate:{:.4};"></div></div></td>"#,
                    fmt_pct_val(node.line_rate), node.line_rate,
                ));
                html.push_str("</tr>");
            }
        }
    }

    fn encoded_project_id(&self) -> String {
        omnivore_core::validation::percent_encode_path_segment(&self.project.id)
    }

    fn is_linkable_path(&self, path: &str) -> bool {
        !omnivore_core::validation::has_url_dot_segments(path)
    }

    fn encoded_path(&self, path: &str) -> String {
        omnivore_core::validation::percent_encode_path(path)
    }

    fn is_selected_branch(&self, branch: &str) -> bool {
        self.selected_branch.as_deref() == Some(branch)
    }
}

pub async fn project_detail_page(
    State(db): State<Database>,
    Path(project_id): Path<String>,
    Query(query): Query<ProjectDetailQuery>,
) -> Result<Html<String>, StatusCode> {
    let project = db
        .get_project(&project_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    let branches = db
        .get_branches_for_project(&project_id)
        .await
        .unwrap_or_default();
    let selected_branch = query
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(String::from);

    let latest = match selected_branch.as_deref() {
        Some(branch) => db
            .get_latest_snapshot_summary_for_branch(&project_id, branch)
            .await
            .unwrap_or(None),
        None => db
            .get_latest_snapshot_summary(&project_id)
            .await
            .unwrap_or(None),
    };

    let series = match selected_branch.as_deref() {
        Some(branch) => db
            .get_series_for_project_on_branch(&project_id, branch)
            .await
            .unwrap_or_default(),
        None => db
            .get_series_for_project(&project_id)
            .await
            .unwrap_or_default(),
    };

    // Fetch all series' newest 2 full snapshots and 30-point trends concurrently
    // via JoinSet while preserving the deterministic `series` display order.
    let mut series_tasks = tokio::task::JoinSet::new();
    for (idx, (tname, sname)) in series.iter().enumerate() {
        let db = db.clone();
        let project_id = project_id.clone();
        let tname = tname.clone();
        let sname = sname.clone();
        let branch = selected_branch.clone();
        series_tasks.spawn(async move {
            let recent_fut = async {
                match branch.as_deref() {
                    Some(b) => db
                        .get_snapshots_for_project_by_series_and_branch(
                            &project_id,
                            &tname,
                            &sname,
                            b,
                            2,
                        )
                        .await
                        .unwrap_or_default(),
                    None => db
                        .get_snapshots_for_project_by_series(&project_id, &tname, &sname, 2)
                        .await
                        .unwrap_or_default(),
                }
            };
            let trend_fut = async {
                match branch.as_deref() {
                    Some(b) => db
                        .get_snapshot_summaries_by_series_and_branch(
                            &project_id,
                            &tname,
                            &sname,
                            b,
                            30,
                        )
                        .await
                        .unwrap_or_default(),
                    None => db
                        .get_snapshot_summaries_by_series(&project_id, &tname, &sname, 30)
                        .await
                        .unwrap_or_default(),
                }
            };
            let (recent_full, trend_snaps) = tokio::join!(recent_fut, trend_fut);
            let target_snap = recent_full.first().map(|snap| {
                let prev = recent_full.get(1);
                let mut trend: Vec<TrendEntry> = trend_snaps
                    .iter()
                    .map(|s| TrendEntry {
                        line_rate: s.line_rate,
                        branch_rate: s.branch_rate,
                        created_at: s.created_at.to_rfc3339(),
                    })
                    .collect();
                trend.reverse();
                TargetSnapshot::from_snapshot(snap, prev, trend)
            });
            (idx, target_snap)
        });
    }
    let mut ordered_targets: Vec<Option<TargetSnapshot>> =
        (0..series.len()).map(|_| None).collect();
    while let Some(res) = series_tasks.join_next().await {
        if let Ok((idx, Some(ts))) = res {
            ordered_targets[idx] = Some(ts);
        }
    }
    let targets: Vec<TargetSnapshot> = ordered_targets.into_iter().flatten().collect();

    let composite = compute_composite(&targets);
    let hotspots = compute_hotspots(&targets);

    // Build deduplicated snapshot list for export modal without reading files_json
    let all_snaps = db
        .get_snapshot_summaries_for_project(&project_id, 50)
        .await
        .unwrap_or_default();
    let mut seen_dates = std::collections::HashSet::new();
    let export_snapshots: Vec<ExportSnapshotOption> = all_snaps
        .iter()
        .filter_map(|s| {
            let date_key = s.created_at.format("%Y-%m-%d %H:%M").to_string();
            if !seen_dates.insert(date_key) {
                return None;
            }
            let sha_short = s
                .commit_sha
                .as_deref()
                .filter(|sha| !sha.is_empty())
                .map(truncate_sha)
                .unwrap_or("")
                .to_string();
            Some(ExportSnapshotOption {
                id: s.id.clone(),
                commit_sha_short: sha_short,
                date_display: s.created_at.format("%b %d, %Y %H:%M").to_string(),
            })
        })
        .collect();

    // Resolve effective thresholds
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

    let activity = match selected_branch.as_deref() {
        Some(branch) => db
            .get_project_activity_for_branch(&project_id, branch, 15)
            .await
            .unwrap_or_default(),
        None => db
            .get_project_activity(&project_id, 15)
            .await
            .unwrap_or_default(),
    };

    // Ratchet status — evaluate per series when series_ratchets exist so
    // multi-target projects report accurate pass/fail status.
    let ratchet_enabled = project.ratchet_enabled;
    let series_ratchets = if ratchet_enabled {
        db.list_series_ratchets(&project_id)
            .await
            .unwrap_or_default()
    } else {
        vec![]
    };
    let (ratchet_line_floor, ratchet_branch_floor, ratchet_line_passed, ratchet_branch_passed) =
        if !series_ratchets.is_empty() {
            let floor_map: std::collections::HashMap<_, _> = series_ratchets
                .iter()
                .map(|sr| {
                    (
                        (sr.target.as_str(), sr.source.as_str()),
                        (sr.line_floor, sr.branch_floor),
                    )
                })
                .collect();
            let line_ok = targets.iter().all(|t| {
                floor_map
                    .get(&(t.target.as_str(), t.source.as_str()))
                    .and_then(|(lf, _)| *lf)
                    .map(|floor| t.line_rate >= floor)
                    .unwrap_or(true)
            });
            let branch_ok = targets.iter().all(|t| {
                floor_map
                    .get(&(t.target.as_str(), t.source.as_str()))
                    .and_then(|(_, bf)| *bf)
                    .map(|floor| t.branch_rate >= floor)
                    .unwrap_or(true)
            });
            // Show the floor for the single series, or the highest active floor across series.
            let max_line = series_ratchets
                .iter()
                .filter_map(|sr| sr.line_floor)
                .reduce(f64::max);
            let max_branch = series_ratchets
                .iter()
                .filter_map(|sr| sr.branch_floor)
                .reduce(f64::max);
            (max_line, max_branch, line_ok, branch_ok)
        } else {
            let lf = project.ratchet_line_floor;
            let bf = project.ratchet_branch_floor;
            let line_ok = lf
                .map(|floor| {
                    latest
                        .as_ref()
                        .map(|s| s.line_rate >= floor)
                        .unwrap_or(true)
                })
                .unwrap_or(true);
            let branch_ok = bf
                .map(|floor| {
                    latest
                        .as_ref()
                        .map(|s| s.branch_rate >= floor)
                        .unwrap_or(true)
                })
                .unwrap_or(true);
            (lf, bf, line_ok, branch_ok)
        };

    let page = ProjectDetailPage {
        project,
        latest,
        targets,
        composite,
        export_snapshots,
        branches,
        selected_branch,
        ratchet_enabled,
        ratchet_line_floor,
        ratchet_branch_floor,
        ratchet_line_passed,
        ratchet_branch_passed,
        line_threshold,
        branch_threshold,
        line_warn_threshold,
        branch_warn_threshold,
        activity,
        hotspots,
    };
    let html = page
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Html(html))
}
