use super::diff::{PatchCoverage, format_line_ranges};
use crate::model::coverage::{CoverageSnapshot, FileRateSummary};
use crate::validation::{percent_encode_path_segment, sanitize_markdown_cell};

/// Legacy fallback marker (retained for backwards compatibility).
pub const COMMENT_MARKER: &str = "<!-- omnivore-coverage-report -->";

fn sanitize_marker_part(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_control() || matches!(c, '<' | '>') {
            continue;
        }
        if c == '-' {
            if prev_dash {
                continue;
            }
            prev_dash = true;
        } else {
            prev_dash = false;
        }
        out.push(c);
    }
    out
}

/// Series-specific HTML marker so multi-target or monorepo uploads to the same
/// PR maintain independent comments instead of overwriting each other.
pub fn comment_marker(project_id: &str, target: &str, source: &str) -> String {
    format!(
        "<!-- omnivore-coverage-report:{}:{}:{} -->",
        sanitize_marker_part(project_id),
        sanitize_marker_part(target),
        sanitize_marker_part(source),
    )
}

/// Thresholds used to classify the PR comment status badge.
#[derive(Debug, Clone, Copy)]
pub struct CommentThresholds {
    pub line_good: f64,
    pub line_warn: f64,
}

impl Default for CommentThresholds {
    fn default() -> Self {
        Self {
            line_good: 0.8,
            line_warn: 0.5,
        }
    }
}

/// Generate a Markdown PR comment comparing the current snapshot against an optional baseline.
pub fn generate_comment(
    current: &CoverageSnapshot,
    baseline: Option<&CoverageSnapshot>,
    dashboard_url: Option<&str>,
) -> String {
    generate_comment_with_thresholds(
        current,
        baseline,
        dashboard_url,
        CommentThresholds::default(),
    )
}

/// Generate a Markdown PR comment using the project's effective thresholds and
/// a series-scoped marker.
pub fn generate_comment_with_thresholds(
    current: &CoverageSnapshot,
    baseline: Option<&CoverageSnapshot>,
    dashboard_url: Option<&str>,
    thresholds: CommentThresholds,
) -> String {
    generate_comment_full(current, baseline, None, dashboard_url, thresholds)
}

/// Generate a Markdown PR comment with optional baseline comparison and PR
/// diff/patch coverage breakdown.
pub fn generate_comment_full(
    current: &CoverageSnapshot,
    baseline: Option<&CoverageSnapshot>,
    patch: Option<&PatchCoverage>,
    dashboard_url: Option<&str>,
    thresholds: CommentThresholds,
) -> String {
    let mut md = String::with_capacity(2048);

    md.push_str(&comment_marker(
        &current.project_id,
        &current.target,
        &current.source,
    ));
    md.push('\n');
    md.push_str(&format!(
        "## Omnivore Coverage Report — `{}` (`{}` / `{}`)\n\n",
        sanitize_markdown_cell(&current.project_id),
        sanitize_markdown_cell(&current.target),
        sanitize_markdown_cell(&current.source),
    ));

    // Summary table
    md.push_str("| Metric | Value |");
    if baseline.is_some() {
        md.push_str(" Delta |");
    }
    md.push('\n');

    md.push_str("|---|---|");
    if baseline.is_some() {
        md.push_str("---|");
    }
    md.push('\n');

    // Line coverage row
    md.push_str(&format!(
        "| **Line Coverage** | {}% ({}/{}) |",
        fmt_pct(current.line_rate),
        current.lines_covered,
        current.lines_total,
    ));
    if let Some(base) = baseline {
        md.push_str(&format!(
            " {} |",
            fmt_delta(current.line_rate, base.line_rate)
        ));
    }
    md.push('\n');

    // Branch coverage row
    md.push_str(&format!(
        "| **Branch Coverage** | {}% ({}/{}) |",
        fmt_pct(current.branch_rate),
        current.branches_covered,
        current.branches_total,
    ));
    if let Some(base) = baseline {
        md.push_str(&format!(
            " {} |",
            fmt_delta(current.branch_rate, base.branch_rate)
        ));
    }
    md.push('\n');

    // Patch / diff coverage row (when PR diff was intersected)
    if let Some(p) = patch {
        md.push_str(&format!(
            "| **Patch Coverage** | {}% ({}/{}) |",
            fmt_pct(p.line_rate),
            p.lines_covered,
            p.lines_total,
        ));
        if baseline.is_some() {
            md.push_str(" — |");
        }
        md.push('\n');
    }

    // Files row
    md.push_str(&format!("| **Files** | {} |", current.file_count));
    if let Some(base) = baseline {
        let diff = current.file_count - base.file_count;
        if diff != 0 {
            md.push_str(&format!(" {:+} |", diff));
        } else {
            md.push_str(" — |");
        }
    }
    md.push('\n');

    // Status badge (honours configured thresholds)
    md.push('\n');
    let good_pct = (thresholds.line_good * 100.0).round() as i64;
    let warn_pct = (thresholds.line_warn * 100.0).round() as i64;
    let status = if current.line_rate >= thresholds.line_good {
        format!("🟢 **Passing** (≥ {good_pct}%)")
    } else if current.line_rate >= thresholds.line_warn {
        format!("🟡 **Warning** (≥ {warn_pct}%)")
    } else {
        format!("🔴 **Failing** (< {warn_pct}%)")
    };
    md.push_str(&format!("**Status:** {status}\n\n"));

    // Uncovered changed lines from PR diff
    if let Some(p) = patch
        && !p.uncovered_files.is_empty()
    {
        md.push_str(&format!(
            "<details>\n<summary>Uncovered changed lines ({} file{})</summary>\n\n",
            p.uncovered_files.len(),
            if p.uncovered_files.len() == 1 {
                ""
            } else {
                "s"
            }
        ));
        md.push_str("| File | Patch Coverage | Uncovered Lines |\n");
        md.push_str("|---|---|---|\n");
        for uf in p.uncovered_files.iter().take(20) {
            let rate = if uf.lines_total > 0 {
                uf.lines_covered as f64 / uf.lines_total as f64
            } else {
                0.0
            };
            md.push_str(&format!(
                "| `{}` | {}% ({}/{}) | `{}` |\n",
                sanitize_markdown_cell(&uf.path),
                fmt_pct(rate),
                uf.lines_covered,
                uf.lines_total,
                format_line_ranges(&uf.uncovered_lines),
            ));
        }
        md.push_str("\n</details>\n\n");
    }

    // File breakdown (top changed files if baseline exists, otherwise top 10 lowest).
    // Deserialize lightweight `FileRateSummary` rather than full `FileCoverage`
    // so we never allocate per-line vectors or embedded source text here.
    let current_files: Vec<FileRateSummary> = current
        .files_json
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();

    if !current_files.is_empty() {
        let baseline_files: Vec<FileRateSummary> = baseline
            .and_then(|b| b.files_json.as_deref())
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();

        let file_rows = build_file_table(&current_files, &baseline_files);
        if !file_rows.is_empty() {
            md.push_str("<details>\n<summary>File breakdown (click to expand)</summary>\n\n");
            md.push_str("| File | Coverage |");
            if !baseline_files.is_empty() {
                md.push_str(" Delta |");
            }
            md.push('\n');
            md.push_str("|---|---|");
            if !baseline_files.is_empty() {
                md.push_str("---|");
            }
            md.push('\n');

            for (path, rate, delta) in &file_rows {
                md.push_str(&format!(
                    "| `{}` | {}% |",
                    sanitize_markdown_cell(path),
                    fmt_pct(*rate)
                ));
                if !baseline_files.is_empty() {
                    match delta {
                        Some(d) => md.push_str(&format!(" {} |", fmt_delta_val(*d))),
                        None => md.push_str(" 🆕 |"),
                    }
                }
                md.push('\n');
            }

            md.push_str("\n</details>\n\n");
        }
    }

    // Dashboard link — only emit safe http(s) URLs with parens/whitespace encoded
    // so direct callers cannot inject non-HTTP schemes or break Markdown links.
    if let Some(url) = dashboard_url.map(str::trim)
        && (url.starts_with("https://") || url.starts_with("http://"))
    {
        let safe_base = url
            .trim_end_matches('/')
            .replace('(', "%28")
            .replace(')', "%29")
            .replace([' ', '\t', '\r', '\n'], "");
        let project_url = format!(
            "{}/projects/{}",
            safe_base,
            percent_encode_path_segment(&current.project_id)
        );
        md.push_str(&format!(
            "[View full report on Omnivore Dashboard]({})\n\n",
            project_url
        ));
    }

    md.push_str("---\n*Generated by [Omnivore](https://github.com/jkjamies/omnivore)*\n");

    md
}

/// Build file table rows: (path, current_rate, delta_or_none).
/// Shows files with largest negative deltas first, then new files, then lowest coverage.
/// Caps at 15 files.
fn build_file_table(
    current: &[crate::model::coverage::FileRateSummary],
    baseline: &[crate::model::coverage::FileRateSummary],
) -> Vec<(String, f64, Option<f64>)> {
    use std::collections::HashMap;

    const MAX_ROWS: usize = 15;
    let base_map: HashMap<&str, f64> = baseline
        .iter()
        .map(|f| (f.path.as_str(), f.line_rate))
        .collect();

    let mut rows: Vec<(&str, f64, Option<f64>)> = current
        .iter()
        .map(|f| {
            let delta = base_map.get(f.path.as_str()).map(|b| f.line_rate - b);
            (f.path.as_str(), f.line_rate, delta)
        })
        .collect();

    let cmp = |a: &(&str, f64, Option<f64>), b: &(&str, f64, Option<f64>)| {
        if baseline.is_empty() {
            a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0))
        } else {
            match (&a.2, &b.2) {
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(da), Some(db)) => da.total_cmp(db).then_with(|| a.0.cmp(b.0)),
                (None, None) => a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)),
            }
        }
    };

    if rows.len() > MAX_ROWS {
        rows.select_nth_unstable_by(MAX_ROWS, cmp);
        rows.truncate(MAX_ROWS);
    }
    rows.sort_unstable_by(cmp);

    rows.into_iter()
        .map(|(p, r, d)| (p.to_string(), r, d))
        .collect()
}

fn fmt_pct(rate: f64) -> String {
    format!("{:.1}", rate * 100.0)
}

fn fmt_delta(current: f64, baseline: f64) -> String {
    fmt_delta_val(current - baseline)
}

fn fmt_delta_val(delta: f64) -> String {
    let pct = delta * 100.0;
    if pct.abs() < 0.05 {
        "—".to_string()
    } else if pct > 0.0 {
        format!("📈 +{:.1}%", pct)
    } else {
        format!("📉 {:.1}%", pct)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn make_snapshot(
        line_rate: f64,
        branch_rate: f64,
        files_json: Option<&str>,
    ) -> CoverageSnapshot {
        CoverageSnapshot {
            id: "snap-1".into(),
            project_id: "test-project".into(),
            commit_sha: Some("abc123".into()),
            branch: Some("feature/foo".into()),
            target: "JVM_UNIT".into(),
            source: "omnivore-agent".into(),
            line_rate,
            branch_rate,
            lines_covered: (line_rate * 100.0) as i64,
            lines_total: 100,
            branches_covered: (branch_rate * 50.0) as i64,
            branches_total: 50,
            file_count: 5,
            created_at: Utc::now(),
            files_json: files_json.map(|s| s.to_string()),
        }
    }

    #[test]
    fn generates_comment_without_baseline() {
        let current = make_snapshot(0.78, 0.65, None);
        let md = generate_comment(&current, None, Some("https://omnivore.example.com"));

        assert!(md.contains(&comment_marker(
            "test-project",
            "JVM_UNIT",
            "omnivore-agent"
        )));
        assert!(md.contains("78.0%"));
        assert!(md.contains("Passing") || md.contains("Warning"));
        assert!(md.contains("omnivore.example.com"));
        assert!(md.contains("https://github.com/jkjamies/omnivore"));
        // No delta column
        assert!(!md.contains("Delta"));
    }

    #[test]
    fn generates_comment_with_custom_thresholds() {
        let current = make_snapshot(0.78, 0.65, None);
        let md = generate_comment_with_thresholds(
            &current,
            None,
            None,
            CommentThresholds {
                line_good: 0.75,
                line_warn: 0.50,
            },
        );
        assert!(md.contains("Passing"));
        assert!(md.contains("≥ 75%"));

        let md_strict = generate_comment_with_thresholds(
            &current,
            None,
            None,
            CommentThresholds {
                line_good: 0.90,
                line_warn: 0.80,
            },
        );
        assert!(md_strict.contains("Failing"));
        assert!(md_strict.contains("< 80%"));
    }

    #[test]
    fn generates_comment_with_baseline_delta() {
        let current = make_snapshot(0.82, 0.70, None);
        let baseline = make_snapshot(0.75, 0.68, None);
        let md = generate_comment(&current, Some(&baseline), None);

        assert!(md.contains("Delta"));
        assert!(md.contains("📈")); // Coverage went up
        assert!(md.contains("Passing"));
    }

    #[test]
    fn generates_comment_with_regression() {
        let current = make_snapshot(0.45, 0.30, None);
        let baseline = make_snapshot(0.80, 0.70, None);
        let md = generate_comment(&current, Some(&baseline), None);

        assert!(md.contains("📉")); // Coverage went down
        assert!(md.contains("Failing"));
    }

    #[test]
    fn generates_comment_with_patch_coverage() {
        let current = make_snapshot(0.85, 0.75, None);
        let patch = PatchCoverage {
            lines_covered: 3,
            lines_total: 5,
            line_rate: 0.6,
            uncovered_files: vec![super::super::diff::PatchFileUncovered {
                path: "src/calc.rs".into(),
                uncovered_lines: vec![11, 12],
                lines_covered: 1,
                lines_total: 3,
            }],
        };
        let md = generate_comment_full(
            &current,
            None,
            Some(&patch),
            None,
            CommentThresholds::default(),
        );
        assert!(md.contains("**Patch Coverage**"));
        assert!(md.contains("60.0% (3/5)"));
        assert!(md.contains("Uncovered changed lines (1 file)"));
        assert!(md.contains("`src/calc.rs`"));
        assert!(md.contains("`L11-12`"));
    }
}
