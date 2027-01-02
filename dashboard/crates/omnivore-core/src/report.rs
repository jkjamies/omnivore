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

fn status_label(rate: f64, thresholds: ReportThresholds) -> &'static str {
    if rate >= thresholds.line_good {
        "Passing"
    } else if rate >= thresholds.line_warn {
        "Warning"
    } else {
        "Failing"
    }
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
    let mut total_lines: i64 = 0;
    let mut total_lines_covered: i64 = 0;
    let mut total_branches: i64 = 0;
    let mut total_branches_covered: i64 = 0;
    let mut total_files: i64 = 0;

    let mut matched_cur_lines: i64 = 0;
    let mut matched_cur_covered: i64 = 0;
    let mut matched_cur_branches: i64 = 0;
    let mut matched_cur_br_covered: i64 = 0;
    let mut matched_bl_lines: i64 = 0;
    let mut matched_bl_covered: i64 = 0;
    let mut matched_bl_branches: i64 = 0;
    let mut matched_bl_br_covered: i64 = 0;
    let mut has_matched_baseline = false;

    let mut files_with_zero_coverage: usize = 0;
    let mut files_below_50_pct: usize = 0;
    let mut files_above_80_pct: usize = 0;

    for (i, snap) in current_snapshots.iter().enumerate() {
        let baseline = baseline_snapshots.get(i).and_then(|b| b.as_ref());

        let line_delta = baseline.map(|b| snap.line_rate - b.line_rate);
        let branch_delta = baseline.map(|b| snap.branch_rate - b.branch_rate);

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
            label: target_label(&snap.target).to_string(),
            line_rate: snap.line_rate,
            branch_rate: snap.branch_rate,
            lines_covered: snap.lines_covered,
            lines_total: snap.lines_total,
            branches_covered: snap.branches_covered,
            branches_total: snap.branches_total,
            file_count: snap.file_count,
            line_delta,
            branch_delta,
            status: status_label(snap.line_rate, thresholds).to_string(),
        });

        total_lines = total_lines.saturating_add(snap.lines_total);
        total_lines_covered = total_lines_covered.saturating_add(snap.lines_covered);
        total_branches = total_branches.saturating_add(snap.branches_total);
        total_branches_covered = total_branches_covered.saturating_add(snap.branches_covered);
        total_files = total_files.saturating_add(snap.file_count);

        for f in parse_file_rates(snap) {
            if f.line_rate < 0.005 {
                files_with_zero_coverage += 1;
            }
            if f.line_rate < 0.5 {
                files_below_50_pct += 1;
            }
            if f.line_rate >= 0.8 {
                files_above_80_pct += 1;
            }
        }
    }

    let overall_line_rate = if total_lines > 0 {
        total_lines_covered as f64 / total_lines as f64
    } else {
        0.0
    };
    let overall_branch_rate = if total_branches > 0 {
        total_branches_covered as f64 / total_branches as f64
    } else {
        0.0
    };

    // Compute overall deltas strictly over targets that have a matched baseline
    // so adding a brand-new series doesn't skew the delta apples-to-oranges.
    let (overall_line_delta, overall_branch_delta) = if has_matched_baseline {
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
        (Some(cur_line - bl_line), Some(cur_br - bl_br))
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
            status: status_label(overall_line_rate, thresholds).to_string(),
        },
    }
}

fn fmt_pct(rate: f64) -> String {
    format!("{:.1}%", rate * 100.0)
}

fn fmt_delta(delta: Option<f64>) -> String {
    match delta {
        None => String::new(),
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

    // File distribution
    md.push_str("\n## File Distribution\n\n");
    md.push_str("| >= 80% (Passing) | < 50% (Failing) | 0% (No coverage) |\n");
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
    md.push_str("| Target | Lines | Branches | Covered / Total | Status |\n");
    md.push_str("|--------|-------|----------|-----------------|--------|\n");
    for t in &report.targets {
        md.push_str(&format!(
            "| {} | {}{} | {}{} | {} / {} | {} |\n",
            sanitize_markdown_text(&t.label),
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
