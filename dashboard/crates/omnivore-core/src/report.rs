use serde::Serialize;

use crate::model::coverage::CoverageSnapshot;
use crate::model::project::Project;

/// A complete export report for a project — mirrors the project detail page summary.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportReport {
    pub project_name: String,
    pub project_id: String,
    pub current: SnapshotInfo,
    pub baseline: Option<SnapshotInfo>,
    pub targets: Vec<TargetReport>,
    pub overview: CoverageOverview,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInfo {
    pub date: String,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetReport {
    pub target: String,
    pub source: String,
    pub label: String,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
    pub branches_covered: i64,
    pub branches_total: i64,
    pub file_count: i64,
    pub line_delta: Option<f64>,
    pub branch_delta: Option<f64>,
    pub status: String,
}

/// Aggregate overview across all targets.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageOverview {
    pub total_files: i64,
    pub total_lines: i64,
    pub total_lines_covered: i64,
    pub total_branches: i64,
    pub total_branches_covered: i64,
    pub overall_line_rate: f64,
    pub overall_branch_rate: f64,
    pub overall_line_delta: Option<f64>,
    pub overall_branch_delta: Option<f64>,
    pub files_with_zero_coverage: usize,
    pub files_below_50_pct: usize,
    pub files_above_80_pct: usize,
    pub line_good_threshold: f64,
    pub line_warn_threshold: f64,
    pub status: String,
}

fn target_label(target: &str) -> &str {
    match target {
        "JVM_UNIT" | "JvmUnit" => "Unit Tests",
        "ANDROID_INSTRUMENTED" | "AndroidInstrumented" => "Instrumented Tests",
        "IOS_UNIT" | "IosUnit" => "iOS Unit Tests",
        "KOTLIN_NATIVE" | "KotlinNative" => "Kotlin/Native Tests",
        "COMPOSITE" | "Composite" => "Composite",
        "RUST_LLVM_COV" | "RustLlvmCov" => "Rust (llvm-cov)",
        "GO_COVER" | "GoCover" => "Go",
        "PYTHON_COVERAGE" | "PythonCoverage" => "Python",
        "LCOV" | "Lcov" => "lcov",
        "COBERTURA" | "Cobertura" => "Cobertura",
        other => other,
    }
}

/// Thresholds used to classify pass/warn/fail status in export reports.
#[derive(Debug, Clone, Copy)]
pub struct ReportThresholds {
    pub line_good: f64,
    pub line_warn: f64,
}

impl Default for ReportThresholds {
    fn default() -> Self {
        Self {
            line_good: 0.8,
            line_warn: 0.5,
        }
    }
}

fn sanitize_rate(rate: f64) -> f64 {
    if rate.is_finite() {
        rate.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn status_label(rate: f64, thresholds: ReportThresholds) -> &'static str {
    let rate = sanitize_rate(rate);
    if rate >= thresholds.line_good {
        "Passing"
    } else if rate >= thresholds.line_warn {
        "Warning"
    } else {
        "Failing"
    }
}

fn normalize_report_path(path: &str) -> String {
    let unified = path.replace('\\', "/");
    let mut trimmed = unified.as_str();
    while let Some(rest) = trimmed
        .strip_prefix("./")
        .or_else(|| trimmed.strip_prefix('/'))
    {
        trimmed = rest;
    }
    trimmed.to_string()
}

fn parse_full_files(snap: &CoverageSnapshot) -> Option<Vec<crate::model::coverage::FileCoverage>> {
    snap.files_json
        .as_ref()
        .and_then(|json| serde_json::from_str(json).ok())
}

fn parse_file_rates(snap: &CoverageSnapshot) -> Vec<crate::model::coverage::FileRateSummary> {
    snap.files_json
        .as_ref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

/// Build a report comparing current snapshots against baseline snapshots using
/// default thresholds (80% good / 50% warn).
pub fn build_export_report(
    project: &Project,
    current_snapshots: &[CoverageSnapshot],
    baseline_snapshots: &[Option<CoverageSnapshot>],
) -> ExportReport {
    build_export_report_with_thresholds(
        project,
        current_snapshots,
        baseline_snapshots,
        ReportThresholds::default(),
    )
}

/// Build a report comparing current snapshots against baseline snapshots using
/// explicit pass/warn thresholds.
pub fn build_export_report_with_thresholds(
    project: &Project,
    current_snapshots: &[CoverageSnapshot],
    baseline_snapshots: &[Option<CoverageSnapshot>],
    thresholds: ReportThresholds,
) -> ExportReport {
    let line_good = sanitize_rate(thresholds.line_good);
    let line_warn = sanitize_rate(thresholds.line_warn).min(line_good);
    let thresholds = ReportThresholds {
        line_good,
        line_warn,
    };
    let first = current_snapshots.first();

    let current_info = SnapshotInfo {
        date: first
            .map(|s| s.created_at.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_default(),
        commit_sha: first.and_then(|s| s.commit_sha.clone()),
        branch: first.and_then(|s| s.branch.clone()),
    };

    let baseline_info = baseline_snapshots
        .iter()
        .flatten()
        .next()
        .map(|s| SnapshotInfo {
            date: s.created_at.format("%Y-%m-%d %H:%M UTC").to_string(),
            commit_sha: s.commit_sha.clone(),
            branch: s.branch.clone(),
        });

    let mut targets = Vec::with_capacity(current_snapshots.len());
    let mut sum_lines: i64 = 0;
    let mut sum_lines_covered: i64 = 0;
    let mut sum_branches: i64 = 0;
    let mut sum_branches_covered: i64 = 0;
    let mut sum_files: i64 = 0;

    let mut matched_cur_lines: i64 = 0;
    let mut matched_cur_covered: i64 = 0;
    let mut matched_cur_branches: i64 = 0;
    let mut matched_cur_br_covered: i64 = 0;
    let mut matched_bl_lines: i64 = 0;
    let mut matched_bl_covered: i64 = 0;
    let mut matched_bl_branches: i64 = 0;
    let mut matched_bl_br_covered: i64 = 0;
    let mut has_matched_baseline = false;

    for (i, snap) in current_snapshots.iter().enumerate() {
        let baseline = baseline_snapshots.get(i).and_then(|b| b.as_ref());

        let line_delta =
            baseline.map(|b| sanitize_rate(snap.line_rate) - sanitize_rate(b.line_rate));
        let branch_delta =
            baseline.map(|b| sanitize_rate(snap.branch_rate) - sanitize_rate(b.branch_rate));

        if let Some(b) = baseline {
            has_matched_baseline = true;
            matched_cur_lines = matched_cur_lines.saturating_add(snap.lines_total);
            matched_cur_covered = matched_cur_covered.saturating_add(snap.lines_covered);
            matched_cur_branches = matched_cur_branches.saturating_add(snap.branches_total);
            matched_cur_br_covered = matched_cur_br_covered.saturating_add(snap.branches_covered);
            matched_bl_lines = matched_bl_lines.saturating_add(b.lines_total);
            matched_bl_covered = matched_bl_covered.saturating_add(b.lines_covered);
            matched_bl_branches = matched_bl_branches.saturating_add(b.branches_total);
            matched_bl_br_covered = matched_bl_br_covered.saturating_add(b.branches_covered);
        }

        targets.push(TargetReport {
            target: snap.target.clone(),
            source: snap.source.clone(),
            label: target_label(&snap.target).to_string(),
            line_rate: sanitize_rate(snap.line_rate),
            branch_rate: sanitize_rate(snap.branch_rate),
            lines_covered: snap.lines_covered,
            lines_total: snap.lines_total,
            branches_covered: snap.branches_covered,
            branches_total: snap.branches_total,
            file_count: snap.file_count,
            line_delta,
            branch_delta,
            status: status_label(snap.line_rate, thresholds).to_string(),
        });

        sum_lines = sum_lines.saturating_add(snap.lines_total);
        sum_lines_covered = sum_lines_covered.saturating_add(snap.lines_covered);
        sum_branches = sum_branches.saturating_add(snap.branches_total);
        sum_branches_covered = sum_branches_covered.saturating_add(snap.branches_covered);
        sum_files = sum_files.saturating_add(snap.file_count);
    }

    // When two or more targets carry per-line data, compute a deduplicated union
    // across shared files (mirroring `compute_composite` on the project detail
    // page) and add summary totals for any remaining pruned or rate-only targets
    // rather than dropping them or double-counting shared files.
    let mut files_with_zero_coverage: usize = 0;
    let mut files_below_50_pct: usize = 0;
    let mut files_above_80_pct: usize = 0;
    let mut record_file_rate = |rate: f64| {
        if rate < 0.005 {
            files_with_zero_coverage += 1;
        }
        if rate < thresholds.line_warn {
            files_below_50_pct += 1;
        }
        if rate >= thresholds.line_good {
            files_above_80_pct += 1;
        }
    };

    let parsed_per_target: Vec<Option<Vec<crate::model::coverage::FileCoverage>>> =
        if current_snapshots.len() > 1 {
            current_snapshots.iter().map(parse_full_files).collect()
        } else {
            Vec::new()
        };
    let line_bearing_count = parsed_per_target
        .iter()
        .filter(|opt| {
            opt.as_ref()
                .is_some_and(|files| files.iter().any(|f| !f.lines.is_empty()))
        })
        .count();
    let is_line_union = line_bearing_count >= 2;

    let (total_files, total_lines, total_lines_covered, total_branches, total_branches_covered) =
        if is_line_union {
            struct UnionFile {
                hits: std::collections::HashMap<i32, bool>,
                fallback_rate: f64,
            }
            let mut by_path: std::collections::HashMap<String, UnionFile> =
                std::collections::HashMap::new();
            let mut non_union_files: i64 = 0;
            let mut non_union_lines: i64 = 0;
            let mut non_union_covered: i64 = 0;

            for (snap, parsed) in current_snapshots.iter().zip(parsed_per_target.iter()) {
                let has_lines = parsed
                    .as_ref()
                    .is_some_and(|files| files.iter().any(|f| !f.lines.is_empty()));
                if has_lines {
                    if let Some(files) = parsed {
                        for f in files {
                            let key = normalize_report_path(&f.path);
                            let entry = by_path.entry(key).or_insert_with(|| UnionFile {
                                hits: std::collections::HashMap::new(),
                                fallback_rate: 0.0,
                            });
                            if !f.lines.is_empty() {
                                for l in &f.lines {
                                    let covered = entry.hits.entry(l.line_number).or_insert(false);
                                    *covered |= l.hit_count > 0;
                                }
                            } else {
                                let lr = sanitize_rate(f.line_rate);
                                if lr > entry.fallback_rate {
                                    entry.fallback_rate = lr;
                                }
                            }
                        }
                    }
                } else {
                    non_union_files = non_union_files.saturating_add(snap.file_count);
                    non_union_lines = non_union_lines.saturating_add(snap.lines_total);
                    non_union_covered = non_union_covered.saturating_add(snap.lines_covered);
                    for f in parse_file_rates(snap) {
                        record_file_rate(sanitize_rate(f.line_rate));
                    }
                }
            }

            let mut u_lines: i64 = 0;
            let mut u_cov: i64 = 0;
            for uf in by_path.values() {
                let file_rate = if !uf.hits.is_empty() {
                    let ft = uf.hits.len() as i64;
                    let fc = uf.hits.values().filter(|&&hit| hit).count() as i64;
                    u_lines = u_lines.saturating_add(ft);
                    u_cov = u_cov.saturating_add(fc);
                    fc as f64 / ft as f64
                } else {
                    uf.fallback_rate
                };
                record_file_rate(file_rate);
            }

            (
                (by_path.len() as i64).saturating_add(non_union_files),
                u_lines.saturating_add(non_union_lines),
                u_cov.saturating_add(non_union_covered),
                sum_branches,
                sum_branches_covered,
            )
        } else {
            for snap in current_snapshots {
                for f in parse_file_rates(snap) {
                    record_file_rate(sanitize_rate(f.line_rate));
                }
            }
            (
                sum_files,
                sum_lines,
                sum_lines_covered,
                sum_branches,
                sum_branches_covered,
            )
        };

    let overall_line_rate = if total_lines > 0 {
        sanitize_rate(total_lines_covered as f64 / total_lines as f64)
    } else {
        0.0
    };
    let overall_branch_rate = if total_branches > 0 {
        sanitize_rate(total_branches_covered as f64 / total_branches as f64)
    } else {
        0.0
    };

    // Compute overall deltas strictly over targets that have a matched baseline
    // so adding a brand-new series doesn't skew the delta apples-to-oranges.
    // When multi-target per-line unioning is active, baseline snapshots only
    // carry summary totals (no per-line data), so comparing summed baseline vs
    // unioned current would fabricate movement — omit `overall_line_delta`
    // (mirroring `compute_composite`) while preserving `overall_branch_delta`.
    let (overall_line_delta, overall_branch_delta) = if has_matched_baseline {
        let line_delta = if is_line_union {
            None
        } else {
            let cur_line = if matched_cur_lines > 0 {
                matched_cur_covered as f64 / matched_cur_lines as f64
            } else {
                0.0
            };
            let bl_line = if matched_bl_lines > 0 {
                matched_bl_covered as f64 / matched_bl_lines as f64
            } else {
                0.0
            };
            let d = cur_line - bl_line;
            d.is_finite().then_some(d)
        };
        let cur_br = if matched_cur_branches > 0 {
            matched_cur_br_covered as f64 / matched_cur_branches as f64
        } else {
            0.0
        };
        let bl_br = if matched_bl_branches > 0 {
            matched_bl_br_covered as f64 / matched_bl_branches as f64
        } else {
            0.0
        };
        let br_delta = {
            let d = cur_br - bl_br;
            d.is_finite().then_some(d)
        };
        (line_delta, br_delta)
    } else {
        (None, None)
    };

    ExportReport {
        project_name: project.name.clone(),
        project_id: project.id.clone(),
        current: current_info,
        baseline: baseline_info,
        targets,
        overview: CoverageOverview {
            total_files,
            total_lines,
            total_lines_covered,
            total_branches,
            total_branches_covered,
            overall_line_rate,
            overall_branch_rate,
            overall_line_delta,
            overall_branch_delta,
            files_with_zero_coverage,
            files_below_50_pct,
            files_above_80_pct,
            line_good_threshold: thresholds.line_good,
            line_warn_threshold: thresholds.line_warn,
            status: status_label(overall_line_rate, thresholds).to_string(),
        },
    }
}

fn fmt_pct(rate: f64) -> String {
    if !rate.is_finite() {
        return "0.0%".to_string();
    }
    format!("{:.1}%", rate * 100.0)
}

fn fmt_threshold_pct(rate: f64) -> String {
    let pct = sanitize_rate(rate) * 100.0;
    if (pct - pct.round()).abs() < 0.05 {
        format!("{}%", pct.round() as i64)
    } else {
        format!("{pct:.1}%")
    }
}

fn fmt_delta(delta: Option<f64>) -> String {
    match delta {
        None => String::new(),
        Some(d) if !d.is_finite() => String::new(),
        Some(d) => {
            let pct = d * 100.0;
            if pct.abs() < 0.05 {
                String::new()
            } else if pct > 0.0 {
                format!(" (+{:.1}%)", pct)
            } else {
                format!(" ({:.1}%)", pct)
            }
        }
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Render the report as Markdown.
pub fn render_markdown(report: &ExportReport) -> String {
    use crate::validation::{sanitize_markdown_cell, sanitize_markdown_text};

    let mut md = String::with_capacity(1024);

    md.push_str(&format!(
        "# Coverage Report — {}\n\n",
        sanitize_markdown_text(&report.project_name)
    ));

    // Snapshot info
    md.push_str(&format!("**Date:** {}\n", report.current.date));
    if let Some(sha) = &report.current.commit_sha {
        md.push_str(&format!(
            "**Commit:** `{}`\n",
            sanitize_markdown_cell(&short_sha(sha))
        ));
    }
    if let Some(branch) = &report.current.branch {
        md.push_str(&format!(
            "**Branch:** `{}`\n",
            sanitize_markdown_cell(branch)
        ));
    }
    md.push_str(&format!("**Status:** {}\n", report.overview.status));

    if let Some(baseline) = &report.baseline {
        md.push_str(&format!("\n**Compared against:** {}", baseline.date));
        if let Some(sha) = &baseline.commit_sha {
            md.push_str(&format!(" (`{}`)", sanitize_markdown_cell(&short_sha(sha))));
        }
        md.push('\n');
    }

    // Overall summary
    let o = &report.overview;
    md.push_str("\n## Overview\n\n");
    md.push_str(&format!(
        "- **Line Coverage:** {}{}\n",
        fmt_pct(o.overall_line_rate),
        fmt_delta(o.overall_line_delta)
    ));
    md.push_str(&format!(
        "- **Branch Coverage:** {}{}\n",
        fmt_pct(o.overall_branch_rate),
        fmt_delta(o.overall_branch_delta)
    ));
    md.push_str(&format!(
        "- **Lines:** {} / {} covered\n",
        o.total_lines_covered, o.total_lines
    ));
    md.push_str(&format!(
        "- **Branches:** {} / {} covered\n",
        o.total_branches_covered, o.total_branches
    ));
    md.push_str(&format!("- **Files:** {} total\n", o.total_files));

    // File distribution (using effective project/global thresholds)
    let good_hdr = fmt_threshold_pct(o.line_good_threshold);
    let warn_hdr = fmt_threshold_pct(o.line_warn_threshold);
    md.push_str("\n## File Distribution\n\n");
    md.push_str(&format!(
        "| >= {good_hdr} (Passing) | < {warn_hdr} (Failing) | 0% (No coverage) |\n"
    ));
    md.push_str("|---|---|---|\n");
    md.push_str(&format!(
        "| {} files | {} files | {} files |\n",
        o.files_above_80_pct, o.files_below_50_pct, o.files_with_zero_coverage,
    ));

    // Per-target breakdown
    if report.targets.len() > 1 {
        md.push_str("\n## Per-Target Breakdown\n\n");
    } else {
        md.push_str("\n## Target Details\n\n");
    }
    let show_source = report
        .targets
        .iter()
        .any(|t| !t.source.is_empty() && t.source != "omnivore-agent");
    md.push_str("| Target | Lines | Branches | Covered / Total | Status |\n");
    md.push_str("|--------|-------|----------|-----------------|--------|\n");
    for t in &report.targets {
        let display_target = if show_source && !t.source.is_empty() {
            format!(
                "{} ({})",
                sanitize_markdown_text(&t.label),
                sanitize_markdown_text(&t.source)
            )
        } else {
            sanitize_markdown_text(&t.label)
        };
        md.push_str(&format!(
            "| {} | {}{} | {}{} | {} / {} | {} |\n",
            display_target,
            fmt_pct(t.line_rate),
            fmt_delta(t.line_delta),
            fmt_pct(t.branch_rate),
            fmt_delta(t.branch_delta),
            t.lines_covered,
            t.lines_total,
            t.status,
        ));
    }

    md.push_str("\n---\n*Generated by Omnivore*\n");
    md
}

/// Render the report as pretty-printed JSON.
pub fn render_json(report: &ExportReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
}
