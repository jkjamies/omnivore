//! Comprehensive unit & integration test suite for `omnivore-core`.
//!
//! Covers all 8 coverage parsers, edge cases & DoS ceilings, validation &
//! sanitization, GitHub diff/source/comment/client, report export, and SQLite
//! database operations under WAL concurrency.

use chrono::Utc;
use omnivore_core::github::diff::{
    compute_patch_coverage, format_line_ranges, parse_added_lines_from_patch,
};
use omnivore_core::github::source::resolve_file_path_in_tree;
use omnivore_core::github::{
    CommentThresholds, GitHubClient, comment_marker, generate_comment_full,
};
use omnivore_core::model::coverage::{
    CoverageSnapshot, CoverageSummary, FileCoverage, LineCoverage, OmnivoreReport, ProjectInfo,
    target as cov_target,
};
use omnivore_core::model::pr_patch::compact_line_ranges;
use omnivore_core::model::project::{CreateProject, Project};
use omnivore_core::model::webhook::{Webhook, WebhookFormat};
use omnivore_core::parsers::{
    IngestMeta, cobertura_xml, go_coverprofile, jacoco_xml, lcov, llvm_cov, omnivore_json,
    python_coverage,
};
use omnivore_core::report::{
    ReportThresholds, build_export_report_with_thresholds, render_json, render_markdown,
};
use omnivore_core::storage::Database;
use omnivore_core::validation::{
    is_safe_repo_path, is_valid_repo_slug, is_valid_target, percent_encode_path,
    percent_encode_path_segment, sanitize_markdown_cell, sanitize_markdown_text,
    validate_project_id, validate_project_name,
};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn memory_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

fn sample_meta(project_id: &str) -> IngestMeta {
    IngestMeta {
        project_id: Some(project_id.to_string()),
        project_name: Some(format!("{project_id} Name")),
        commit_sha: Some("abcdef1234567890".to_string()),
        branch: Some("main".to_string()),
        target: None,
    }
}

// ---------------------------------------------------------------------------
// Parsers — edge cases, deduplication, clamping, saturation, DoS ceilings
// ---------------------------------------------------------------------------

#[test]
fn jacoco_supports_nested_groups_dedups_sourcefiles_and_handles_dtd_comments() {
    let xml = r#"﻿<?xml version="1.0" encoding="UTF-8"?>
<!-- leading comment -->
<!DOCTYPE report [
  <!ELEMENT report (group*, package*)>
  <!-- don't let ]> confuse prolog stripper -->
]>
<report name="multi-module">
  <group name="mod-a">
    <group name="nested-sub">
      <package name="com/example">
        <sourcefile name="Shared.kt">
          <line nr="10" mi="0" ci="2" mb="1" cb="1"/>
          <line nr="10" mi="1" ci="0" mb="0" cb="2"/>
          <line nr="20" mi="1" ci="-5" mb="-2" cb="999999999999999999"/>
        </sourcefile>
      </package>
    </group>
  </group>
  <package name="com/example">
    <sourcefile name="Shared.kt">
      <line nr="10" mi="0" ci="5" mb="0" cb="1"/>
      <line nr="30" mi="0" ci="1" mb="0" cb="0"/>
    </sourcefile>
  </package>
</report>"#;

    let (report, snap) =
        jacoco_xml::parse(xml, &sample_meta("jacoco-group"), "JVM_UNIT", "kover").unwrap();
    assert_eq!(report.files.len(), 1, "duplicate sourcefiles must merge");
    let f = &report.files[0];
    assert_eq!(f.path, "com/example/Shared.kt");
    assert_eq!(f.lines.len(), 3, "duplicate <line nr> entries must dedup");
    assert_eq!(f.lines[0].line_number, 10);
    assert_eq!(f.lines[0].hit_count, 5, "max hit count should win on merge");
    assert_eq!(f.lines[1].line_number, 20);
    assert_eq!(f.lines[1].hit_count, 0, "negative ci must clamp to 0");
    assert_eq!(f.lines[2].line_number, 30);
    assert_eq!(snap.source, "kover");
    assert!(snap.branch_rate.is_finite() && (0.0..=1.0).contains(&snap.branch_rate));
}

#[test]
fn cobertura_handles_bom_dtd_comments_negative_hits_and_clamped_branches() {
    let xml = r#"﻿<?xml version="1.0"?>
<!DOCTYPE coverage [
  <!-- don't ]> break -->
]>
<coverage lines-covered="2" lines-valid="2" branches-covered="99" branches-valid="4">
  <packages>
    <package name="pkg">
      <classes>
        <class name="A" filename="src/a.py">
          <lines>
            <line number="1" hits="3" branch="true" condition-coverage="50% (1/2)"/>
            <line number="2" hits="-4" branch="true" condition-coverage="bad-format"/>
          </lines>
        </class>
        <class name="A2" filename="src/a.py">
          <lines>
            <line number="1" hits="1"/>
            <line number="3" hits="1"/>
          </lines>
        </class>
      </classes>
    </package>
  </packages>
</coverage>"#;

    let (report, snap) = cobertura_xml::parse(xml, &sample_meta("cob-edge")).unwrap();
    assert_eq!(report.files.len(), 1);
    let f = &report.files[0];
    assert_eq!(f.lines.len(), 3);
    assert_eq!(f.lines[0].hit_count, 3);
    assert_eq!(f.lines[1].hit_count, 0, "negative hits must clamp to 0");
    assert_eq!(snap.branches_covered, 1);
    assert_eq!(snap.branches_total, 2);
}

#[test]
fn llvm_cov_rejects_expansion_dos_and_handles_malformed_and_saturating_totals() {
    // 1. Multi-file expansion bomb exceeding MAX_TOTAL_LINES (2_000_000) is rejected.
    let mut bomb_files = String::new();
    for i in 0..5 {
        if i > 0 {
            bomb_files.push(',');
        }
        // Each file expands ~500,000 lines; 5 files = 2.5M > 2M ceiling.
        bomb_files.push_str(&format!(
            r#"{{"filename":"src/f{i}.rs","segments":[[1,1,1,true,true,false],[500000,1,0,false,false,false]]}}"#
        ));
    }
    let bomb_json = format!(r#"{{"data":[{{"files":[{bomb_files}]}}]}}"#);
    assert!(
        llvm_cov::parse(&bomb_json, &sample_meta("bomb")).is_err(),
        "expansion bomb must be rejected"
    );

    // 2. Wrong-typed segment element is rejected cleanly.
    let bad_seg = r#"{"data":[{"files":[{"filename":"src/a.rs","segments":[["bad",1,1,true,true,false]]}]}]}"#;
    assert!(llvm_cov::parse(bad_seg, &sample_meta("bad-seg")).is_err());

    // 3. Short segments skipped, negative counts clamped, huge totals saturate.
    let edge_json = format!(
        r#"{{
            "data": [{{
                "totals": {{
                    "lines": {{"count": {}, "covered": {}, "percent": 100.0}},
                    "branches": {{"count": {}, "covered": {}, "percent": 100.0}}
                }},
                "files": [{{
                    "filename": "src/ok.rs",
                    "segments": [
                        [1, 1],
                        [5, 1, -10, true, true, false],
                        [6, 1, 4, true, true, false]
                    ],
                    "summary": {{"branches": {{"count": 4, "covered": 10}}}}
                }}]
            }}]
        }}"#,
        i64::MAX,
        i64::MAX,
        i64::MAX,
        i64::MAX,
    );
    let (report, snap) = llvm_cov::parse(&edge_json, &sample_meta("edge-llvm")).unwrap();
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].lines[0].hit_count, 0);
    assert_eq!(report.files[0].lines[1].hit_count, 4);
    assert_eq!(report.files[0].branches_covered, 4, "clamped to total");
    assert_eq!(snap.lines_total, i64::MAX);
    assert_eq!(snap.branches_total, i64::MAX);
}

#[test]
fn go_coverprofile_handles_crlf_malformed_lines_negative_counts_and_invalid_mode() {
    assert!(go_coverprofile::parse("not-a-mode\n", &sample_meta("go")).is_err());
    assert!(
        go_coverprofile::parse("mode: set\npkg/b.go:bad,range 1 1\n", &sample_meta("go")).is_err()
    );

    let profile = "mode: count\r\n\
        garbage line skipped\r\n\
        pkg/a.go:1.1,3.2 2 -5\r\n\
        pkg/a.go:2.1,4.2 2 3\r\n";
    let (report, snap) = go_coverprofile::parse(profile, &sample_meta("go-edge")).unwrap();
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].path, "pkg/a.go");
    // Lines 1..=4: line 1 has count 0, lines 2..=4 have count 3.
    assert_eq!(report.files[0].lines.len(), 4);
    assert_eq!(report.files[0].lines[0].hit_count, 0);
    assert_eq!(report.files[0].lines[1].hit_count, 3);
    assert_eq!(snap.lines_covered, 3);
    assert_eq!(snap.lines_total, 4);
}

#[test]
fn lcov_skips_empty_sf_clamps_brh_and_saturates_large_branch_totals() {
    let data = format!(
        "TN:\n\
         SF:   \n\
         DA:1,1\n\
         end_of_record\n\
         SF:src/a.rs\n\
         DA:1,2\n\
         DA:2,0\n\
         BRF:{max}\n\
         BRH:{max}\n\
         end_of_record\n\
         SF:src/b.rs\n\
         DA:10,1\n\
         BRF:{max}\n\
         BRH:{max}\n\
         end_of_record\n",
        max = i64::MAX
    );
    let (report, snap) = lcov::parse(&data, &sample_meta("lcov-edge")).unwrap();
    assert_eq!(report.files.len(), 2, "blank SF must be skipped");
    assert_eq!(snap.branches_total, i64::MAX);
    assert_eq!(snap.branches_covered, i64::MAX);
    assert_eq!(snap.lines_covered, 2);
    assert_eq!(snap.lines_total, 3);
}

#[test]
fn python_coverage_dedups_overlapping_lines_and_respects_branch_meta() {
    let payload = r#"{
        "meta": { "version": "7.5", "branch_coverage": false },
        "files": {
            "app/service.py": {
                "executed_lines": [1, 2, 2, 3],
                "missing_lines": [2, 4, 4],
                "executed_branches": [[1, 2]],
                "missing_branches": [[1, 3]],
                "summary": { "num_statements": 4, "covered_lines": 3, "num_branches": 2, "covered_branches": 1 }
            }
        },
        "totals": { "num_statements": 4, "covered_lines": 3, "num_branches": 2, "covered_branches": 1 }
    }"#;
    let (report, snap) = python_coverage::parse(payload, &sample_meta("py-edge")).unwrap();
    assert_eq!(report.files.len(), 1);
    let lines = &report.files[0].lines;
    assert_eq!(lines.len(), 4);
    // Line 2 appears in both executed_lines and missing_lines -> executed wins.
    assert_eq!(lines[1].line_number, 2);
    assert_eq!(lines[1].hit_count, 1);
    assert_eq!(lines[3].line_number, 4);
    assert_eq!(lines[3].hit_count, 0);
    // meta.branch_coverage is false, so branch totals must be 0 consistently.
    assert_eq!(snap.branches_total, 0);
    assert_eq!(snap.branches_covered, 0);
    assert_eq!(snap.branch_rate, 0.0);
}

#[test]
fn omnivore_report_sanitize_values_clamps_nan_inf_negative_and_overflow_counts() {
    let mut report = OmnivoreReport {
        format: "omnivore".into(),
        version: "1".into(),
        project: ProjectInfo {
            id: "p".into(),
            name: "P".into(),
            commit_sha: None,
            branch: None,
            target: "JVM_UNIT".into(),
            source: Some("agent".into()),
        },
        coverage: CoverageSummary {
            line_rate: f64::NAN,
            branch_rate: f64::INFINITY,
            lines_covered: 1_000_000,
            lines_total: 10,
            branches_covered: 50,
            branches_total: -5,
        },
        files: vec![FileCoverage {
            path: "a.rs".into(),
            line_rate: -0.5,
            branch_rate: 4.2,
            lines: vec![
                LineCoverage {
                    line_number: 1,
                    hit_count: -42,
                },
                LineCoverage {
                    line_number: 2,
                    hit_count: 3,
                },
            ],
            branches_covered: 99,
            branches_total: 4,
            source_content: None,
        }],
    };
    report.sanitize_values();
    assert_eq!(report.coverage.line_rate, 0.0);
    assert_eq!(report.coverage.branch_rate, 0.0);
    assert_eq!(report.coverage.lines_covered, 10);
    assert_eq!(report.coverage.lines_total, 10);
    assert_eq!(report.coverage.branches_total, 0);
    assert_eq!(report.coverage.branches_covered, 0);
    assert_eq!(report.files[0].line_rate, 0.0);
    assert_eq!(report.files[0].branch_rate, 1.0);
    assert_eq!(report.files[0].lines[0].hit_count, 0);
    assert_eq!(report.files[0].branches_covered, 4);
}

#[test]
fn omnivore_json_parse_with_target_overrides_target_and_sanitizes() {
    let raw = r#"{
        "format": "omnivore",
        "version": "1",
        "timestamp": "2026-01-01T00:00:00Z",
        "project": { "id": "demo", "name": "Demo", "target": "JVM_UNIT", "source": "" },
        "coverage": { "lineRate": 1.5, "branchRate": -0.2, "linesCovered": 50, "linesTotal": 2, "branchesCovered": 10, "branchesTotal": 0 },
        "files": []
    }"#;
    let (_, snap) = omnivore_json::parse_with_target(raw, Some("CUSTOM_TARGET")).unwrap();
    assert_eq!(snap.target, "CUSTOM_TARGET");
    assert_eq!(snap.source, "omnivore-agent");
    assert_eq!(snap.line_rate, 1.0);
    assert_eq!(snap.branch_rate, 0.0);
    assert_eq!(snap.lines_covered, 2);
}

// ---------------------------------------------------------------------------
// Models & Validation
// ---------------------------------------------------------------------------

#[test]
fn compact_line_ranges_and_format_line_ranges_handle_duplicates_and_i32_max() {
    assert!(compact_line_ranges(&[]).is_empty());
    assert_eq!(
        compact_line_ranges(&[5, 3, 4, 3, 1, 10, 11]),
        vec!["1", "3-5", "10-11"]
    );
    assert_eq!(
        compact_line_ranges(&[i32::MAX - 1, i32::MAX]),
        vec![format!("{}-{}", i32::MAX - 1, i32::MAX)]
    );
    assert_eq!(format_line_ranges(&[i32::MAX]), format!("L{}", i32::MAX));
}

#[test]
fn validation_helpers_enforce_boundaries_and_sanitization() {
    assert!(validate_project_id("my-app_1.0").is_ok());
    assert!(validate_project_id("weird\"id").is_ok());
    assert!(validate_project_id("team#1").is_ok());
    assert!(validate_project_id(&"a".repeat(128)).is_ok());
    assert!(validate_project_id(&"a".repeat(129)).is_err());
    assert!(validate_project_id("").is_err());
    assert!(validate_project_id("   ").is_err());
    assert!(validate_project_id(".").is_err());
    assert!(validate_project_id("..").is_err());
    assert!(validate_project_id("a/b").is_err());
    assert!(validate_project_id("a\\b").is_err());
    assert!(validate_project_id("bad\nid").is_err());

    assert!(validate_project_name("Demo App").is_ok());
    assert!(validate_project_name(&"x".repeat(256)).is_ok());
    assert!(validate_project_name(&"x".repeat(257)).is_err());
    assert!(validate_project_name("   ").is_err());
    assert!(validate_project_name("bad\x00name").is_err());

    assert_eq!(
        percent_encode_path_segment("a b#c?d%e"),
        "a%20b%23c%3Fd%25e"
    );
    assert_eq!(
        percent_encode_path("src/dir #1/file?v=2.rs"),
        "src/dir%20%231/file%3Fv%3D2.rs"
    );

    // Pipe breakout regression: `\|` must NOT produce `\\|` which breaks GFM tables.
    let cell = sanitize_markdown_cell("a\\|b|`c`\r\n\x07d");
    assert!(!cell.contains('|'), "pipe must be neutralized: {cell}");
    assert!(!cell.contains('`'));
    assert!(!cell.contains('\n'));
    assert!(!cell.contains('\x07'));

    let text = sanitize_markdown_text("[click](https://evil) <script>a\\|b</script>");
    assert!(!text.contains('|'));
    assert!(text.contains("\\[click\\]"));
    assert!(text.contains("\\<script\\>"));

    assert!(is_valid_target("JVM_UNIT"));
    assert!(is_valid_target(&"a".repeat(64)));
    assert!(!is_valid_target(&"a".repeat(65)));
    assert!(!is_valid_target("bad/target"));

    assert!(is_valid_repo_slug(&format!(
        "{}/{}",
        "a".repeat(39),
        "b".repeat(100)
    )));
    assert!(!is_valid_repo_slug(&format!("{}/b", "a".repeat(40))));
    assert!(!is_valid_repo_slug(&format!("a/{}", "b".repeat(101))));
    assert!(is_safe_repo_path(&"a".repeat(1024)));
    assert!(!is_safe_repo_path(&"a".repeat(1025)));

    assert!(cov_target::normalize("unit-tests_v2").is_some());
    assert!(cov_target::normalize("bad space").is_none());

    assert_eq!(
        WebhookFormat::from_str_loose("SLACK"),
        Some(WebhookFormat::Slack)
    );
    assert_eq!(
        WebhookFormat::from_str_loose("discord"),
        Some(WebhookFormat::Discord)
    );
    assert_eq!(
        WebhookFormat::from_str_loose("json"),
        Some(WebhookFormat::Generic)
    );
    assert_eq!(WebhookFormat::from_str_loose("unknown"), None);

    let hook = Webhook {
        id: "w1".into(),
        project_id: None,
        name: "h".into(),
        url: "https://example.com/hook".into(),
        format: "generic".into(),
        secret: None,
        has_secret: false,
        events: "gate_failed, coverage_drop".into(),
        enabled: true,
        created_at: Utc::now(),
    };
    assert!(hook.subscribes_to("GATE_FAILED"));
    assert!(hook.subscribes_to("coverage_drop"));
    assert!(!hook.subscribes_to("ratchet_violated"));
}

// ---------------------------------------------------------------------------
// GitHub diff, source resolution, comment generation, mocked PR client
// ---------------------------------------------------------------------------

#[test]
fn diff_parsing_and_patch_coverage_handle_duplicates_suffixes_and_overflow() {
    let patch = format!(
        "@@ -0,0 +1,2 @@\n+line1\n+line2\n@@ -10,0 +{},3 @@\n+max_line\n+overflow_ignored\n",
        i32::MAX
    );
    let added = parse_added_lines_from_patch(&patch);
    assert_eq!(added, vec![1, 2, i32::MAX]);

    let changed = vec![(
        "packages/core/src/auth.rs".to_string(),
        vec![1, 1, 2, 3, 99], // duplicate line 1, line 99 non-executable
    )];
    let cov = vec![
        FileCoverage {
            path: "other/src/auth.rs".into(),
            line_rate: 0.0,
            branch_rate: 0.0,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: 0,
            }],
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        },
        FileCoverage {
            path: "src/auth.rs".into(),
            line_rate: 0.5,
            branch_rate: 0.0,
            lines: vec![
                LineCoverage {
                    line_number: 1,
                    hit_count: 2,
                },
                LineCoverage {
                    line_number: 2,
                    hit_count: 0,
                },
                LineCoverage {
                    line_number: 3,
                    hit_count: 1,
                },
            ],
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        },
    ];
    let result = compute_patch_coverage(&changed, &cov, Some("packages/core")).unwrap();
    assert_eq!(
        result.lines_total, 3,
        "duplicate changed line 1 must be deduplicated"
    );
    assert_eq!(result.lines_covered, 2);
    assert_eq!(result.uncovered_files.len(), 1);
    assert_eq!(result.uncovered_files[0].uncovered_lines, vec![2]);
}

#[test]
fn resolve_file_path_in_tree_prefers_source_root_then_longest_suffix_then_lex() {
    let mut tree: HashMap<String, Vec<String>> = HashMap::new();
    tree.insert(
        "Auth.kt".into(),
        vec![
            "apps/b/src/main/kotlin/com/ex/Auth.kt".into(),
            "apps/a/src/main/kotlin/com/ex/Auth.kt".into(),
            "libs/core/src/main/kotlin/com/ex/Auth.kt".into(),
        ],
    );
    assert_eq!(
        resolve_file_path_in_tree(&tree, "com/ex/Auth.kt", Some("libs/core")).as_deref(),
        Some("libs/core/src/main/kotlin/com/ex/Auth.kt")
    );
    // Without source_root, all tie on suffix depth -> deterministic alphabetical tie-break.
    assert_eq!(
        resolve_file_path_in_tree(&tree, "com/ex/Auth.kt", None).as_deref(),
        Some("apps/a/src/main/kotlin/com/ex/Auth.kt")
    );
    assert!(resolve_file_path_in_tree(&tree, "Missing.kt", None).is_none());
}

#[test]
fn comment_marker_never_emits_double_dash_and_comment_sanitizes_markdown() {
    for evil in ["a---b", "a----b", "a-<-b", "a->-b", "a-\n-b", "a-->b"] {
        let marker = comment_marker(evil, "JVM_UNIT", "kover");
        let inner = marker
            .strip_prefix("<!-- ")
            .unwrap()
            .strip_suffix(" -->")
            .unwrap();
        assert!(
            !inner.contains("--"),
            "marker inner must never contain -- for input {evil:?}: {marker}"
        );
        assert!(!inner.contains('<') && !inner.contains('>'));
    }

    let files: Vec<FileCoverage> = (0..20)
        .map(|i| FileCoverage {
            path: format!("src/file_{i:02}\\|`evil`.rs"),
            line_rate: (i as f64) / 20.0,
            branch_rate: 0.5,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: if i > 0 { 1 } else { 0 },
            }],
            branches_covered: 1,
            branches_total: 2,
            source_content: None,
        })
        .collect();
    let snap = CoverageSnapshot {
        id: "s1".into(),
        project_id: "proj #1".into(),
        commit_sha: Some("1234567890".into()),
        branch: Some("feat/test".into()),
        target: "JVM_UNIT".into(),
        source: "kover".into(),
        line_rate: 0.72,
        branch_rate: 0.5,
        lines_covered: 19,
        lines_total: 20,
        branches_covered: 20,
        branches_total: 40,
        file_count: 20,
        files_json: Some(serde_json::to_string(&files).unwrap()),
        created_at: Utc::now(),
    };
    let md = generate_comment_full(
        &snap,
        None,
        None,
        Some("https://cov.example.com/"),
        CommentThresholds {
            line_good: 0.7,
            line_warn: 0.5,
        },
    );
    assert!(md.contains("https://cov.example.com/projects/proj%20%231"));
    assert!(
        md.contains("file_00"),
        "lowest coverage file must appear first"
    );
    assert!(md.contains("file_14"), "15th lowest file must be included");
    assert!(!md.contains("file_15"), "16th+ files must be truncated");
    assert!(
        !md.contains("file_19"),
        "highest coverage file truncated past top 15"
    );
    assert!(
        !md.contains("\\|`evil`"),
        "pipe and backticks must be sanitized"
    );
}

#[tokio::test]
async fn github_client_creates_updates_comments_fetches_pr_files_and_validates_status() {
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockState {
        created_comments: Vec<String>,
        updated_comments: Vec<(u64, String)>,
        statuses: Vec<serde_json::Value>,
        return_existing_comment: bool,
    }

    let state = Arc::new(Mutex::new(MockState::default()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_state = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let st = server_state.clone();
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break buf.len();
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                let content_len: usize = headers_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req = String::from_utf8_lossy(&buf);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let body_str = String::from_utf8_lossy(&buf[header_end..]);

                let (status_line, resp_body) = if method == "GET" && path.contains("/pulls/7/files")
                {
                    if path.contains("page=1") {
                        (
                            "HTTP/1.1 200 OK",
                            serde_json::json!([
                                { "filename": "src/a.rs", "status": "modified", "patch": "@@ -1,0 +1,2 @@\n+a\n+b" },
                                { "filename": "src/del.rs", "status": "removed", "patch": "@@ -1,1 +0,0 @@\n-x" }
                            ])
                            .to_string(),
                        )
                    } else {
                        ("HTTP/1.1 200 OK", "[]".to_string())
                    }
                } else if method == "GET" && path.contains("/issues/7/comments") {
                    let existing = st.lock().unwrap().return_existing_comment;
                    if existing {
                        (
                            "HTTP/1.1 200 OK",
                            serde_json::json!([{
                                "id": 999,
                                "body": "<!-- omnivore-coverage-report:p:JVM_UNIT:kover -->\nold"
                            }])
                            .to_string(),
                        )
                    } else {
                        ("HTTP/1.1 200 OK", "[]".to_string())
                    }
                } else if method == "POST" && path.contains("/issues/7/comments") {
                    st.lock()
                        .unwrap()
                        .created_comments
                        .push(body_str.to_string());
                    ("HTTP/1.1 201 Created", "{}".to_string())
                } else if method == "PATCH" && path.contains("/issues/comments/999") {
                    st.lock()
                        .unwrap()
                        .updated_comments
                        .push((999, body_str.to_string()));
                    ("HTTP/1.1 200 OK", "{}".to_string())
                } else if method == "POST" && path.contains("/statuses/") {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body_str) {
                        st.lock().unwrap().statuses.push(v);
                    }
                    ("HTTP/1.1 201 Created", "{}".to_string())
                } else {
                    ("HTTP/1.1 404 Not Found", "{}".to_string())
                };

                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // Trailing slash on api_base must be normalized cleanly.
    let client = GitHubClient::new("tok".into(), Some(format!("http://{addr}/")));

    // Invalid repo slug rejected before HTTP request.
    assert!(client.get_pr_changed_lines("../bad", 7).await.is_err());

    // Fetch PR changed files skips removed files.
    let changed = client.get_pr_changed_lines("org/repo", 7).await.unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].0, "src/a.rs");
    assert_eq!(changed[0].1, vec![1, 2]);

    // Creates a new comment when marker is absent.
    let marker = comment_marker("p", "JVM_UNIT", "kover");
    client
        .post_or_update_comment_with_marker("org/repo", 7, "new body", &marker)
        .await
        .unwrap();
    assert_eq!(state.lock().unwrap().created_comments.len(), 1);

    // Updates existing comment when marker is present.
    state.lock().unwrap().return_existing_comment = true;
    client
        .post_or_update_comment_with_marker("org/repo", 7, "updated body", &marker)
        .await
        .unwrap();
    assert_eq!(state.lock().unwrap().updated_comments.len(), 1);
    assert_eq!(state.lock().unwrap().updated_comments[0].0, 999);

    // Commit status rejects invalid state and truncates description > 140 chars.
    assert!(
        client
            .post_commit_status("org/repo", "abc1234", "invalid_state", "desc", None, "ctx")
            .await
            .is_err()
    );
    let long_desc = "x".repeat(200);
    client
        .post_commit_status(
            "org/repo",
            "abc1234",
            "success",
            &long_desc,
            Some("https://cov.example.com"),
            "omnivore/coverage",
        )
        .await
        .unwrap();
    let statuses = &state.lock().unwrap().statuses;
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0]["description"].as_str().unwrap().len(), 140);
}

// ---------------------------------------------------------------------------
// Export Report
// ---------------------------------------------------------------------------

#[test]
fn report_supports_custom_thresholds_unicode_sha_and_escapes_markdown() {
    let project = Project {
        id: "p1".into(),
        name: "Proj <script>[x](y)|z".into(),
        description: None,
        github_repo: None,
        source_root: None,
        line_threshold: Some(0.60),
        branch_threshold: None,
        line_warn_threshold: Some(0.40),
        branch_warn_threshold: None,
        patch_threshold: None,
        tags: None,
        ratchet_enabled: false,
        ratchet_line_floor: None,
        ratchet_branch_floor: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let snap = CoverageSnapshot {
        id: "s1".into(),
        project_id: "p1".into(),
        commit_sha: Some("αβγδεζηθικ".into()), // multi-byte UTF-8 SHA must never panic
        branch: Some("feat/[evil]|<script>".into()),
        target: "JVM_UNIT".into(),
        source: "kover".into(),
        line_rate: 0.65,
        branch_rate: 0.60,
        lines_covered: 65,
        lines_total: 100,
        branches_covered: 6,
        branches_total: 10,
        file_count: 1,
        files_json: Some("[]".into()),
        created_at: Utc::now(),
    };
    let report = build_export_report_with_thresholds(
        &project,
        &[snap],
        &[],
        ReportThresholds {
            line_good: 0.60,
            line_warn: 0.40,
        },
    );
    assert_eq!(report.overview.status, "Passing");
    let md = render_markdown(&report);
    assert!(md.contains("αβγδεζη"));
    assert!(!md.contains("Proj <script>"));
    assert!(md.contains("Proj \\<script\\>\\[x\\](y)¦z"));
    assert!(md.contains("**Branch:** `feat/[evil]¦<script>`"));
    assert!(!md.contains("|z"));

    let json_str = render_json(&report);
    let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(parsed["overview"]["status"], "Passing");
}

// ---------------------------------------------------------------------------
// SQLite Storage — CRUD, atomicity, concurrency, pruning, date guards
// ---------------------------------------------------------------------------

#[tokio::test]
async fn db_validates_dates_batches_summaries_and_prunes_pinned_and_floating_sources() {
    let db = memory_db().await;

    // Invalid date parameters must return None safely instead of querying junk.
    assert!(
        db.get_snapshot_closest_to_date("p1", "JVM_UNIT", "not-a-date")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.get_snapshot_closest_to_date_by_series(
            "p1",
            "JVM_UNIT",
            "kover",
            "2026-01-01'; DROP TABLE projects;--"
        )
        .await
        .unwrap()
        .is_none()
    );

    // Create two projects and ingest snapshots across multiple series.
    for pid in ["p1", "p2"] {
        for (target, rate) in [("JVM_UNIT", 0.80), ("ANDROID_INSTRUMENTED", 0.60)] {
            for idx in 0..3 {
                let snap = CoverageSnapshot {
                    id: format!("{pid}-{target}-{idx}"),
                    project_id: pid.into(),
                    commit_sha: Some(format!("sha{idx}")),
                    branch: Some("main".into()),
                    target: target.into(),
                    source: "kover".into(),
                    line_rate: rate + (idx as f64) * 0.01,
                    branch_rate: 0.5,
                    lines_covered: 80,
                    lines_total: 100,
                    branches_covered: 5,
                    branches_total: 10,
                    file_count: 1,
                    files_json: Some("[]".into()),
                    created_at: Utc::now() + chrono::Duration::seconds(idx),
                };
                db.ingest_snapshot(&snap, Some(pid)).await.unwrap();
            }
        }
    }

    // Batched window-function query returns at most `limit` rows per (project, target, source).
    let batched = db
        .get_recent_snapshot_summaries_by_project_series(2)
        .await
        .unwrap();
    assert_eq!(batched.len(), 2 * 2 * 2);

    // Newest series helper filters cleanly by target/source.
    let newest = db
        .get_newest_series_for_project("p1", Some("android_instrumented"), None)
        .await
        .unwrap();
    assert_eq!(
        newest,
        Some(("ANDROID_INSTRUMENTED".to_string(), "kover".to_string()))
    );

    // Source cache: floating (commit_ref="") and pinned (commit_ref="abc123") both work.
    db.cache_source("org/repo", "src/a.rs", "", "floating")
        .await
        .unwrap();
    db.cache_source("org/repo", "src/a.rs", "abc123", "pinned")
        .await
        .unwrap();
    assert_eq!(
        db.get_cached_source("org/repo", "src/a.rs", "")
            .await
            .unwrap()
            .as_deref(),
        Some("floating")
    );
    assert_eq!(
        db.get_cached_source("org/repo", "src/a.rs", "abc123")
            .await
            .unwrap()
            .as_deref(),
        Some("pinned")
    );
    // Prune fresh cache deletes 0 entries.
    assert_eq!(db.prune_source_cache().await.unwrap(), 0);

    // Sessions, permission cache, webhooks, health stats.
    let session = db
        .create_session("octocat", "secret_tok", Some("https://avatar"))
        .await
        .unwrap();
    let fetched = db.get_session(&session.id).await.unwrap().unwrap();
    assert_eq!(fetched.github_username, "octocat");
    assert_eq!(fetched.github_token, "secret_tok");
    db.delete_session(&session.id).await.unwrap();
    assert!(db.get_session(&session.id).await.unwrap().is_none());

    db.cache_permission("octocat", "org/repo", "write")
        .await
        .unwrap();
    assert_eq!(
        db.get_cached_permission("octocat", "org/repo")
            .await
            .unwrap()
            .as_deref(),
        Some("write")
    );

    let health = db.get_health_stats().await.unwrap();
    assert_eq!(health.project_count, 2);
    assert_eq!(health.snapshot_count, 12);
    assert!(health.last_ingest.is_some());
}

#[tokio::test]
async fn db_atomic_concurrent_ingests_advance_ratchet_without_busy_errors() {
    let tmp = std::env::temp_dir().join(format!(
        "omnivore-core-concurrent-{}.db",
        uuid::Uuid::new_v4()
    ));
    let url = format!("sqlite:{}?mode=rwc", tmp.display());
    let db = Database::new(&url).await.unwrap();

    db.create_project(&CreateProject {
        id: "conc".into(),
        name: "Concurrent".into(),
        description: None,
        github_repo: None,
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    })
    .await
    .unwrap();
    db.update_project_ratchet("conc", true, Some(0.50), Some(0.40))
        .await
        .unwrap();

    let mut set = tokio::task::JoinSet::new();
    for i in 0..16 {
        let db_c = db.clone();
        set.spawn(async move {
            let snap = CoverageSnapshot {
                id: format!("conc-snap-{i}"),
                project_id: "conc".into(),
                commit_sha: Some(format!("sha{i:04}")),
                branch: Some("main".into()),
                target: "JVM_UNIT".into(),
                source: "kover".into(),
                line_rate: 0.55 + (i as f64) * 0.02,
                branch_rate: 0.50,
                lines_covered: 80,
                lines_total: 100,
                branches_covered: 5,
                branches_total: 10,
                file_count: 1,
                files_json: Some("[]".into()),
                created_at: Utc::now(),
            };
            db_c.ingest_snapshot(&snap, Some("Concurrent")).await
        });
    }

    while let Some(res) = set.join_next().await {
        res.unwrap().expect("concurrent WAL ingest must succeed");
    }

    let ratchets = db.list_series_ratchets("conc").await.unwrap();
    assert_eq!(ratchets.len(), 1);
    let expected_max = 0.55 + 15.0 * 0.02;
    assert!(
        (ratchets[0].line_floor.unwrap() - expected_max).abs() < 1e-6,
        "ratchet floor should monotonically reach max line_rate"
    );

    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(format!("{}-wal", tmp.display()));
    let _ = std::fs::remove_file(format!("{}-shm", tmp.display()));
}
