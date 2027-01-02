//! Wave 3 regression, correctness, and concurrency tests for `omnivore-core`.

use chrono::Utc;
use omnivore_core::github::diff::parse_added_lines_from_patch;
use omnivore_core::github::generate_comment;
use omnivore_core::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, MAX_EMBEDDED_SOURCE_BYTES,
    OmnivoreReport, ProjectInfo,
};
use omnivore_core::model::project::Project;
use omnivore_core::parsers::{CoverageFormat, IngestMeta, go_coverprofile, jacoco_xml, llvm_cov};
use omnivore_core::report::{ReportThresholds, build_export_report_with_thresholds};
use omnivore_core::storage::Database;

#[test]
fn llvm_cov_covered_to_uncovered_at_col1_does_not_smear_coverage() {
    // Line 10 col 1 starts a covered region (count=5).
    // Line 12 col 1 starts an uncovered region (count=0): previous region ended at line 11,
    // so line 12 MUST remain uncovered (hit_count == 0), NOT smeared to 5.
    // Line 14 col 1 starts a covered region (count=3).
    // Line 15 col 10 starts an uncovered region (count=0): previous region covers columns 1..10
    // of line 15, so line 15 SHOULD remain covered (hit_count == 3).
    let payload = r#"{
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [{
            "files": [{
                "filename": "src/boundary.rs",
                "segments": [
                    [10, 1, 5, true, true],
                    [12, 1, 0, true, true],
                    [14, 1, 3, true, true],
                    [15, 10, 0, true, true],
                    [16, 1, 0, false, false]
                ],
                "summary": {
                    "lines": {"count": 6, "covered": 4, "percent": 66.6},
                    "branches": {"count": 0, "covered": 0, "percent": 0.0}
                }
            }],
            "totals": {
                "lines": {"count": 6, "covered": 4, "percent": 66.6},
                "branches": {"count": 0, "covered": 0, "percent": 0.0}
            }
        }]
    }"#;

    let (report, _) = llvm_cov::parse(payload, &IngestMeta::default()).unwrap();
    let file = &report.files[0];
    let hit = |ln: i32| {
        file.lines
            .iter()
            .find(|l| l.line_number == ln)
            .map(|l| l.hit_count)
    };

    assert_eq!(hit(10), Some(5));
    assert_eq!(hit(11), Some(5));
    assert_eq!(
        hit(12),
        Some(0),
        "uncovered region at col 1 must not inherit previous covered count"
    );
    assert_eq!(hit(13), Some(0));
    assert_eq!(hit(14), Some(3));
    assert_eq!(
        hit(15),
        Some(3),
        "region ending past col 1 still covers prefix of line 15"
    );
}

#[test]
fn diff_parser_handles_plus_plus_additions_minus_minus_deletions_and_bare_multifile_diffs() {
    // Inside a hunk, added `++i;` appears as `+++i;` and deleted `-- SQL comment`
    // appears as `--- SQL comment`. Neither must be dropped or shift line numbers.
    let single_hunk = "\
@@ -10,4 +10,5 @@ fn demo() {
 context_10
--- old SQL comment
--- another_dash_line
+++i;
+let x = 1;
 context_13
+let y = 2;
";
    assert_eq!(parse_added_lines_from_patch(single_hunk), vec![11, 12, 14]);

    // Bare multi-file unified diff without `diff --git ` headers: hunk 1 has
    // old_count=1, new_count=2, so it terminates after `+line2` and the next
    // file's `--- a/bar.rs` / `+++ b/bar.rs` headers do NOT create phantom line 3.
    let bare_multifile = "\
--- a/foo.rs
+++ b/foo.rs
@@ -1,1 +1,2 @@
 line1
+line2
--- a/bar.rs
+++ b/bar.rs
@@ -10,1 +10,2 @@
 line10
+line11
";
    assert_eq!(parse_added_lines_from_patch(bare_multifile), vec![2, 11]);
}

#[test]
fn xml_detection_handles_long_prologs_and_comment_keywords_without_hijacking() {
    let long_comment = "x".repeat(1200);
    let cobertura_with_jacoco_comment = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!-- {long_comment} converted from //JACOCO//DTD Report 1.1 -->\n\
         <coverage line-rate=\"0.8\" branch-rate=\"0.5\"><packages/></coverage>"
    );
    assert_eq!(
        CoverageFormat::detect(&cobertura_with_jacoco_comment),
        Some(CoverageFormat::Cobertura)
    );

    let jacoco_with_long_comment = format!(
        "<?xml version=\"1.0\"?>\n\
         <!-- {long_comment} cobertura mention -->\n\
         <report name=\"demo\"></report>"
    );
    assert_eq!(
        CoverageFormat::detect(&jacoco_with_long_comment),
        Some(CoverageFormat::Jacoco)
    );

    // Unrelated XML mentioning cobertura or jacoco in a comment must not match.
    let unrelated = "<?xml version=\"1.0\"?><!-- cobertura //JACOCO//DTD --><project/>";
    assert_eq!(CoverageFormat::detect(unrelated), None);
}

#[test]
fn go_coverprofile_preserves_directories_on_2seg_nondomain_and_windows_paths() {
    // 2-segment domain module + package directory: must keep `pkg/`
    let two_seg = "\
mode: set
example.com/pkg/a.go:1.1,2.1 1 1
example.com/pkg/b.go:1.1,2.1 1 0
";
    let (r, _) = go_coverprofile::parse(two_seg, &IngestMeta::default()).unwrap();
    assert_eq!(r.files[0].path, "pkg/a.go");
    assert_eq!(r.files[1].path, "pkg/b.go");

    // Non-domain module + package directory: must keep `pkg/`
    let non_domain = "\
mode: set
myapp/pkg/a.go:1.1,2.1 1 1
myapp/pkg/b.go:1.1,2.1 1 0
";
    let (r, _) = go_coverprofile::parse(non_domain, &IngestMeta::default()).unwrap();
    assert_eq!(r.files[0].path, "pkg/a.go");
    assert_eq!(r.files[1].path, "pkg/b.go");

    // Single directory prefix: must keep `pkg/`
    let single_dir = "\
mode: set
pkg/a.go:1.1,2.1 1 1
pkg/b.go:1.1,2.1 1 0
";
    let (r, _) = go_coverprofile::parse(single_dir, &IngestMeta::default()).unwrap();
    assert_eq!(r.files[0].path, "pkg/a.go");
    assert_eq!(r.files[1].path, "pkg/b.go");

    // Windows backslash separators are normalized to `/`
    let win = "\
mode: set
github.com\\acme\\repo\\internal\\a.go:1.1,2.1 1 1
github.com\\acme\\repo\\internal\\b.go:1.1,2.1 1 0
";
    let (r, _) = go_coverprofile::parse(win, &IngestMeta::default()).unwrap();
    assert_eq!(r.files[0].path, "internal/a.go");
    assert_eq!(r.files[1].path, "internal/b.go");
}

#[test]
fn jacoco_normalizes_paths_branch_totals_saturate_and_oversized_source_is_dropped() {
    let xml = r#"<?xml version="1.0"?>
<report name="demo">
  <package name="/com\example//pkg/">
    <sourcefile name="/Foo.kt">
      <line nr="1" mi="0" ci="3" mb="1" cb="1"/>
    </sourcefile>
  </package>
</report>"#;
    let (report, _) = jacoco_xml::parse(xml, &IngestMeta::default(), "jvm_unit", "jacoco").unwrap();
    assert_eq!(
        report.files[0].path,
        "com/example//pkg/Foo.kt".replace("//", "/")
    );

    // Branch totals saturate rather than overflowing i64.
    let huge_files = vec![
        FileCoverage {
            path: "a.rs".into(),
            line_rate: 1.0,
            branch_rate: 1.0,
            lines: vec![],
            branches_covered: i64::MAX - 10,
            branches_total: i64::MAX - 5,
            source_content: None,
        },
        FileCoverage {
            path: "b.rs".into(),
            line_rate: 1.0,
            branch_rate: 1.0,
            lines: vec![],
            branches_covered: 100,
            branches_total: 100,
            source_content: None,
        },
    ];
    assert_eq!(
        FileCoverage::branch_totals(&huge_files),
        Some((i64::MAX, i64::MAX))
    );

    // Oversized embedded source_content (> 2 MiB) is stripped during sanitize_values.
    let mut rep = OmnivoreReport {
        version: "0.1.0".into(),
        format: "omnivore".into(),
        project: ProjectInfo {
            id: "p".into(),
            name: "P".into(),
            commit_sha: None,
            branch: None,
            target: "jvm_unit".into(),
            source: Some("agent".into()),
        },
        coverage: CoverageSummary {
            line_rate: 1.0,
            branch_rate: 0.0,
            lines_covered: 1,
            lines_total: 1,
            branches_covered: 0,
            branches_total: 0,
        },
        files: vec![FileCoverage {
            path: "big.rs".into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: 1,
            }],
            branches_covered: 0,
            branches_total: 0,
            source_content: Some("a".repeat(MAX_EMBEDDED_SOURCE_BYTES + 1)),
        }],
    };
    rep.sanitize_values();
    assert!(rep.files[0].source_content.is_none());
}

#[test]
fn export_report_computes_matched_pair_overall_deltas_and_pr_comment_sanitizes_urls() {
    let now = Utc::now();
    let project = Project {
        id: "proj".into(),
        name: "Proj".into(),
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
    };

    let make_snap = |id: &str, target: &str, cov: i64, tot: i64| CoverageSnapshot {
        id: id.into(),
        project_id: "proj".into(),
        commit_sha: None,
        branch: Some("main".into()),
        target: target.into(),
        source: "agent".into(),
        line_rate: cov as f64 / tot as f64,
        branch_rate: 0.0,
        lines_covered: cov,
        lines_total: tot,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        created_at: now,
        files_json: Some(
            serde_json::to_string(&vec![FileCoverage {
                path: format!("{target}.rs"),
                line_rate: cov as f64 / tot as f64,
                branch_rate: 0.0,
                lines: vec![],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            }])
            .unwrap(),
        ),
    };

    // Target A: 80% -> 80% (delta 0.0). Target B is brand new at 20% (no baseline).
    // Overall delta must compare matched pairs (Target A only -> 0.0), NOT (50% - 80% = -30%).
    let cur = vec![
        make_snap("c1", "jvm_unit", 80, 100),
        make_snap("c2", "android_instrumented", 20, 100),
    ];
    let bl = vec![Some(make_snap("b1", "jvm_unit", 80, 100)), None];
    let report =
        build_export_report_with_thresholds(&project, &cur, &bl, ReportThresholds::default());
    let delta = report.overview.overall_line_delta.unwrap();
    assert!(
        delta.abs() < 1e-9,
        "matched-pair overall delta should be 0.0, got {delta}"
    );

    // PR comment omits non-http(s) URLs and encodes parens in https URLs.
    let md_js = generate_comment(&cur[0], None, Some("javascript:alert(1)"));
    assert!(!md_js.contains("javascript:"));
    let md_parens = generate_comment(&cur[0], None, Some("https://cov.example.com/app(v1)"));
    assert!(md_parens.contains("https://cov.example.com/app%28v1%29/projects/proj"));
}

#[tokio::test]
async fn db_create_webhook_capped_enforces_limit_atomically_under_concurrency() {
    let dir = std::env::temp_dir().join(format!("omnivore-wh-cap-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("cap.db");
    let db = Database::new(&format!("sqlite:{}?mode=rwc", db_path.display()))
        .await
        .unwrap();

    // Spawn 30 concurrent global webhook creates with cap = 20.
    let mut set = tokio::task::JoinSet::new();
    for i in 0..30 {
        let db = db.clone();
        set.spawn(async move {
            db.create_webhook_capped(
                None,
                &format!("hook-{i}"),
                "https://hooks.example.com/notify",
                "generic",
                None,
                "gate_failed",
                20,
            )
            .await
            .unwrap()
            .is_some()
        });
    }
    let mut created = 0usize;
    while let Some(res) = set.join_next().await {
        if res.unwrap() {
            created += 1;
        }
    }
    assert_eq!(created, 20, "atomic cap must allow exactly 20 webhooks");
    assert_eq!(db.list_webhooks(None).await.unwrap().len(), 20);

    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
