use chrono::Utc;
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::project::Project;
use omnivore_core::report::{
    ReportThresholds, build_export_report_with_thresholds, render_markdown,
};

fn test_project(id: &str, name: &str) -> Project {
    let now = Utc::now();
    Project {
        id: id.into(),
        name: name.into(),
        description: None,
        github_repo: None,
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
        patch_threshold: None,
        ratchet_enabled: false,
        ratchet_line_floor: None,
        ratchet_branch_floor: None,
        tags: None,
        created_at: now,
        updated_at: now,
    }
}

fn make_line_snapshot(
    id: &str,
    target: &str,
    source: &str,
    files: Vec<FileCoverage>,
    branches_covered: i64,
    branches_total: i64,
) -> CoverageSnapshot {
    let lines_total: i64 = files.iter().map(|f| f.lines.len() as i64).sum();
    let lines_covered: i64 = files
        .iter()
        .map(|f| f.lines.iter().filter(|l| l.hit_count > 0).count() as i64)
        .sum();
    let line_rate = if lines_total > 0 {
        lines_covered as f64 / lines_total as f64
    } else {
        0.0
    };
    let branch_rate = if branches_total > 0 {
        branches_covered as f64 / branches_total as f64
    } else {
        0.0
    };
    CoverageSnapshot {
        id: id.into(),
        project_id: "proj".into(),
        commit_sha: Some("abcdef1234567".into()),
        branch: Some("main".into()),
        target: target.into(),
        source: source.into(),
        line_rate,
        branch_rate,
        lines_covered,
        lines_total,
        branches_covered,
        branches_total,
        file_count: files.len() as i64,
        created_at: Utc::now(),
        files_json: Some(serde_json::to_string(&files).unwrap()),
    }
}

fn line(n: i32, hits: i64) -> LineCoverage {
    LineCoverage {
        line_number: n,
        hit_count: hits,
    }
}

#[test]
fn multi_target_union_deduplicates_shared_files_adds_pruned_targets_and_omits_line_delta() {
    let project = test_project("proj", "UnionApp");

    // Target A covers lines 1..=2 of shared.kt (with leading /./ and Windows \)
    let snap_a = make_line_snapshot(
        "s1",
        "JVM_UNIT",
        "kover",
        vec![FileCoverage {
            path: "/./src\\shared.kt".into(),
            line_rate: 0.5,
            branch_rate: 0.5,
            lines: vec![line(1, 3), line(2, 1), line(3, 0), line(4, 0)],
            branches_covered: 1,
            branches_total: 2,
            source_content: None,
        }],
        1,
        2,
    );

    // Target B covers lines 3..=4 of the SAME file -> union is 4/4 = 100%, 1 file!
    let snap_b = make_line_snapshot(
        "s2",
        "ANDROID_INSTRUMENTED",
        "jacoco",
        vec![FileCoverage {
            path: "src/shared.kt".into(),
            line_rate: 0.5,
            branch_rate: 0.5,
            lines: vec![line(1, 0), line(2, 0), line(3, 2), line(4, 4)],
            branches_covered: 1,
            branches_total: 2,
            source_content: None,
        }],
        1,
        2,
    );

    // Target C was pruned (`files_json: None`) with summary 1/2 lines, 1 file.
    // Its summary totals must be added rather than dropped or forcing naive summation of A+B.
    let snap_c = CoverageSnapshot {
        id: "s3".into(),
        project_id: "proj".into(),
        commit_sha: Some("abcdef1234567".into()),
        branch: Some("main".into()),
        target: "IOS_UNIT".into(),
        source: "llvm-cov".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        lines_covered: 1,
        lines_total: 2,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        created_at: Utc::now(),
        files_json: None,
    };

    // Baseline summaries for A and B (branches improved from 0/2 -> 1/2 each).
    let mut bl_a = snap_a.clone();
    bl_a.id = "b1".into();
    bl_a.files_json = None;
    bl_a.branches_covered = 0;
    bl_a.branch_rate = 0.0;
    let mut bl_b = snap_b.clone();
    bl_b.id = "b2".into();
    bl_b.files_json = None;
    bl_b.branches_covered = 0;
    bl_b.branch_rate = 0.0;

    let report = build_export_report_with_thresholds(
        &project,
        &[snap_a, snap_b, snap_c],
        &[Some(bl_a), Some(bl_b), None],
        ReportThresholds::default(),
    );

    // Unioned A+B = 1 file, 4/4 lines; plus pruned C = 1 file, 1/2 lines => 2 files, 5/6 lines.
    assert_eq!(report.overview.total_files, 2);
    assert_eq!(report.overview.total_lines, 6);
    assert_eq!(report.overview.total_lines_covered, 5);
    assert!((report.overview.overall_line_rate - 5.0 / 6.0).abs() < 1e-9);

    // When per-line union is active, overall_line_delta is omitted (matches compute_composite),
    // while overall_branch_delta is still computed from matched summed branches (2/4 - 0/4 = +0.5).
    assert_eq!(report.overview.overall_line_delta, None);
    let br_delta = report.overview.overall_branch_delta.unwrap();
    assert!((br_delta - 0.5).abs() < 1e-9);

    // Target provenance `source` is preserved and surfaced in Markdown.
    assert_eq!(report.targets[0].source, "kover");
    assert_eq!(report.targets[1].source, "jacoco");
    assert_eq!(report.targets[2].source, "llvm-cov");
    let md = render_markdown(&report);
    assert!(md.contains("Unit Tests (kover)"));
    assert!(md.contains("Instrumented Tests (jacoco)"));
    assert!(md.contains("iOS Unit Tests (llvm-cov)"));
}

#[test]
fn mixed_line_bearing_and_rate_only_targets_do_not_drop_rate_only_lines() {
    let project = test_project("proj", "MixedApp");

    let line_bearing = make_line_snapshot(
        "s1",
        "JVM_UNIT",
        "omnivore-agent",
        vec![FileCoverage {
            path: "a.kt".into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines: vec![line(1, 1), line(2, 1)],
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        }],
        0,
        0,
    );

    let rate_only = CoverageSnapshot {
        id: "s2".into(),
        project_id: "proj".into(),
        commit_sha: None,
        branch: Some("main".into()),
        target: "COBERTURA".into(),
        source: "cobertura".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        lines_covered: 5,
        lines_total: 10,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        created_at: Utc::now(),
        files_json: Some(
            serde_json::to_string(&vec![FileCoverage {
                path: "b.py".into(),
                line_rate: 0.5,
                branch_rate: 0.0,
                lines: vec![],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            }])
            .unwrap(),
        ),
    };

    // Only 1 line-bearing target -> falls back cleanly to summary totals without dropping rate_only's 10 lines.
    let report = build_export_report_with_thresholds(
        &project,
        &[line_bearing, rate_only],
        &[None, None],
        ReportThresholds::default(),
    );
    assert_eq!(report.overview.total_files, 2);
    assert_eq!(report.overview.total_lines, 12);
    assert_eq!(report.overview.total_lines_covered, 7);
}

#[test]
fn inverted_and_custom_thresholds_clamp_cleanly_and_render_in_markdown() {
    let project = test_project("proj", "ThreshApp");

    let snap = CoverageSnapshot {
        id: "s1".into(),
        project_id: "proj".into(),
        commit_sha: None,
        branch: Some("main".into()),
        target: "JVM_UNIT".into(),
        source: "omnivore-agent".into(),
        line_rate: 0.70,
        branch_rate: 0.0,
        lines_covered: 70,
        lines_total: 100,
        branches_covered: 0,
        branches_total: 0,
        file_count: 3,
        created_at: Utc::now(),
        files_json: Some(
            serde_json::to_string(&vec![
                FileCoverage {
                    path: "zero.rs".into(),
                    line_rate: 0.0,
                    branch_rate: 0.0,
                    lines: vec![],
                    branches_covered: 0,
                    branches_total: 0,
                    source_content: None,
                },
                FileCoverage {
                    path: "mid.rs".into(),
                    line_rate: 0.70,
                    branch_rate: 0.0,
                    lines: vec![],
                    branches_covered: 0,
                    branches_total: 0,
                    source_content: None,
                },
                FileCoverage {
                    path: "high.rs".into(),
                    line_rate: 0.95,
                    branch_rate: 0.0,
                    lines: vec![],
                    branches_covered: 0,
                    branches_total: 0,
                    source_content: None,
                },
            ])
            .unwrap(),
        ),
    };

    // Inverted thresholds (warn 0.90 > good 0.60) must clamp warn to good (0.60)
    // so mid.rs (0.70) is NEVER double-counted as both Passing and Failing.
    let inverted = build_export_report_with_thresholds(
        &project,
        std::slice::from_ref(&snap),
        &[None],
        ReportThresholds {
            line_good: 0.60,
            line_warn: 0.90,
        },
    );
    assert!((inverted.overview.line_good_threshold - 0.60).abs() < 1e-9);
    assert!((inverted.overview.line_warn_threshold - 0.60).abs() < 1e-9);
    assert_eq!(inverted.overview.files_below_50_pct, 1); // zero.rs
    assert_eq!(inverted.overview.files_above_80_pct, 2); // mid.rs, high.rs
    assert_eq!(
        inverted.overview.files_below_50_pct + inverted.overview.files_above_80_pct,
        3
    );

    // Custom thresholds (good=0.90, warn=0.60) reflected in Markdown table labels.
    let custom = build_export_report_with_thresholds(
        &project,
        &[snap],
        &[None],
        ReportThresholds {
            line_good: 0.90,
            line_warn: 0.60,
        },
    );
    assert_eq!(custom.overview.files_with_zero_coverage, 1);
    assert_eq!(custom.overview.files_below_50_pct, 1);
    assert_eq!(custom.overview.files_above_80_pct, 1);
    let md = render_markdown(&custom);
    assert!(md.contains(">= 90% (Passing)"));
    assert!(md.contains("< 60% (Failing)"));
}

#[test]
fn nan_and_infinite_rates_are_sanitized_in_report_and_markdown() {
    let project = test_project("proj", "NanApp");

    let snap = CoverageSnapshot {
        id: "s1".into(),
        project_id: "proj".into(),
        commit_sha: None,
        branch: Some("main".into()),
        target: "JVM_UNIT".into(),
        source: "omnivore-agent".into(),
        line_rate: f64::NAN,
        branch_rate: f64::INFINITY,
        lines_covered: 0,
        lines_total: 0,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        created_at: Utc::now(),
        files_json: Some(
            serde_json::to_string(&vec![FileCoverage {
                path: "weird.rs".into(),
                line_rate: 0.5,
                branch_rate: 0.5,
                lines: vec![],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            }])
            .unwrap(),
        ),
    };

    let report = build_export_report_with_thresholds(
        &project,
        &[snap],
        &[None],
        ReportThresholds {
            line_good: f64::NAN,
            line_warn: f64::NEG_INFINITY,
        },
    );
    assert!(report.targets[0].line_rate.is_finite());
    assert!(report.targets[0].branch_rate.is_finite());
    assert!(report.overview.overall_line_rate.is_finite());
    assert!(report.overview.overall_branch_rate.is_finite());

    let md = render_markdown(&report);
    assert!(!md.contains("NaN"));
    assert!(!md.contains("inf"));
}
