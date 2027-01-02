//! Performance & scalability regression tests.
//!
//! Ensures the hot-path algorithmic optimizations (pre-indexed PR diff matching,
//! O(1) tree filename index, batched window-function home page, partial-selection
//! MCP hotspots, and allocation-minimized parsers) sustain high throughput even
//! under unoptimized debug builds.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use http_body_util::BodyExt;
use omnivore_core::github::diff::compute_patch_coverage;
use omnivore_core::github::source::resolve_file_path_in_tree;
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::parsers::{IngestMeta, go_coverprofile, lcov, llvm_cov};
use omnivore_core::storage::Database;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Instant;
use tower::ServiceExt;

#[test]
fn perf_patch_coverage_200_changed_x_5000_coverage_files() {
    let coverage_files: Vec<FileCoverage> = (0..5_000)
        .map(|i| FileCoverage {
            path: format!(
                "pkg_{:02}/mod_{:02}/file_{:04}.rs",
                i / 250,
                (i / 25) % 10,
                i
            ),
            line_rate: 0.75,
            branch_rate: 0.5,
            lines: (1..=20)
                .map(|ln| LineCoverage {
                    line_number: ln,
                    hit_count: i64::from(ln % 4 != 0),
                })
                .collect(),
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        })
        .collect();

    let changed_files: Vec<(String, Vec<i32>)> = (0..200)
        .map(|j| {
            let i = j * 25;
            (
                format!(
                    "services/core/pkg_{:02}/mod_{:02}/file_{:04}.rs",
                    i / 250,
                    (i / 25) % 10,
                    i
                ),
                vec![1, 2, 3, 4, 8, 12, 16, 20],
            )
        })
        .collect();

    let start = Instant::now();
    let patch =
        compute_patch_coverage(&changed_files, &coverage_files, Some("services/core")).unwrap();
    let elapsed = start.elapsed();

    assert_eq!(patch.lines_total, 200 * 8);
    assert_eq!(patch.lines_covered, 200 * 3);
    assert!(
        elapsed.as_secs() < 5,
        "indexed patch coverage should finish rapidly, took {elapsed:?}"
    );
}

#[test]
fn perf_tree_resolution_10000_files_1000_lookups() {
    let mut tree: HashMap<String, Vec<String>> = HashMap::with_capacity(10_000);
    for i in 0..10_000 {
        let fname = format!("Service{:04}.kt", i);
        let full = format!(
            "apps/mobile/src/main/kotlin/com/acme/m{:02}/{fname}",
            i % 50
        );
        tree.entry(fname).or_default().push(full);
    }

    let start = Instant::now();
    let mut hits = 0usize;
    for i in 0..1_000 {
        let cov_path = format!("com/acme/m{:02}/Service{:04}.kt", i % 50, i);
        if resolve_file_path_in_tree(&tree, &cov_path, Some("apps/mobile")).is_some() {
            hits += 1;
        }
    }
    let elapsed = start.elapsed();

    assert_eq!(hits, 1_000);
    assert!(
        elapsed.as_secs() < 2,
        "O(1) filename-indexed tree lookup should finish rapidly, took {elapsed:?}"
    );
}

#[test]
fn perf_parsers_1000_files_lcov_go_and_llvm_cov() {
    let meta = IngestMeta {
        project_id: Some("perf".into()),
        project_name: Some("Perf".into()),
        commit_sha: Some("abcdef1".into()),
        branch: Some("main".into()),
        target: None,
    };

    // 1,000-file LCOV (~20,000 lines)
    let mut lcov_buf = String::with_capacity(512 * 1024);
    for i in 0..1_000 {
        lcov_buf.push_str(&format!("SF:src/f_{i:04}.rs\n"));
        for ln in 1..=20 {
            lcov_buf.push_str(&format!("DA:{ln},{}\n", usize::from(ln % 2 == 0)));
        }
        lcov_buf.push_str("end_of_record\n");
    }
    let t0 = Instant::now();
    let (rep_lcov, snap_lcov) = lcov::parse(&lcov_buf, &meta).unwrap();
    assert_eq!(rep_lcov.files.len(), 1_000);
    assert_eq!(snap_lcov.lines_total, 20_000);
    assert_eq!(snap_lcov.lines_covered, 10_000);
    assert!(t0.elapsed().as_secs() < 5);

    // 1,000-file Go coverprofile
    let mut go_buf = String::from("mode: count\n");
    for i in 0..1_000 {
        go_buf.push_str(&format!("pkg/f_{i:04}.go:1.1,20.2 20 {}\n", i % 2));
    }
    let t1 = Instant::now();
    let (rep_go, snap_go) = go_coverprofile::parse(&go_buf, &meta).unwrap();
    assert_eq!(rep_go.files.len(), 1_000);
    assert_eq!(snap_go.lines_total, 20_000);
    assert!(t1.elapsed().as_secs() < 5);

    // 1,000-file llvm-cov export JSON
    let mut llvm_buf = String::from(r#"{"data":[{"files":["#);
    for i in 0..1_000 {
        if i > 0 {
            llvm_buf.push(',');
        }
        llvm_buf.push_str(&format!(
            r#"{{"filename":"src/f_{i:04}.rs","segments":[[1,1,{},true,true,false],[21,1,0,false,false,false]]}}"#,
            i % 2
        ));
    }
    llvm_buf.push_str(r#"]}],"type":"llvm.coverage.json.export","version":"2.0.1"}"#);
    let t2 = Instant::now();
    let (rep_llvm, snap_llvm) = llvm_cov::parse(&llvm_buf, &meta).unwrap();
    assert_eq!(rep_llvm.files.len(), 1_000);
    assert_eq!(snap_llvm.lines_total, 20_000);
    assert!(t2.elapsed().as_secs() < 5);
}

#[tokio::test]
async fn perf_home_page_60_projects_and_mcp_hotspots_3000_files() {
    let db = Database::new("sqlite::memory:").await.unwrap();
    let app = omnivore_server::build_router(db.clone());

    // 60 projects x 3 series x 3 snapshots = 540 snapshots; verify batched home page renders fast.
    for p in 0..60 {
        let pid = format!("proj-{p:03}");
        for target in ["JVM_UNIT", "ANDROID_INSTRUMENTED", "JS_UNIT"] {
            for s in 0..3 {
                let snap = CoverageSnapshot {
                    id: format!("{pid}-{target}-{s}"),
                    project_id: pid.clone(),
                    commit_sha: Some(format!("sha{p:03}{s}")),
                    branch: Some("main".into()),
                    target: target.into(),
                    source: "kover".into(),
                    line_rate: 0.70 + (s as f64) * 0.05,
                    branch_rate: 0.60,
                    lines_covered: 70,
                    lines_total: 100,
                    branches_covered: 6,
                    branches_total: 10,
                    file_count: 1,
                    files_json: Some("[]".into()),
                    created_at: Utc::now() + chrono::Duration::seconds(s),
                };
                db.ingest_snapshot(&snap, Some(&pid)).await.unwrap();
            }
        }
    }

    let t_home = Instant::now();
    let home_resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(home_resp.status(), StatusCode::OK);
    let home_bytes = home_resp.into_body().collect().await.unwrap().to_bytes();
    let home_html = String::from_utf8(home_bytes.to_vec()).unwrap();
    assert!(home_html.contains("proj-059"));
    assert!(
        t_home.elapsed().as_secs() < 5,
        "batched home page on 60 projects should render fast, took {:?}",
        t_home.elapsed()
    );

    // 3,000-file snapshot -> MCP get_uncovered_hotspots partial selection returns exact top 15.
    let big_files: Vec<FileCoverage> = (0..3_000)
        .map(|i| {
            let uncovered = (i % 50) + 1;
            let lines: Vec<LineCoverage> = (1..=50)
                .map(|ln| LineCoverage {
                    line_number: ln,
                    hit_count: i64::from(ln > uncovered),
                })
                .collect();
            FileCoverage {
                path: format!("src/f_{i:04}.rs"),
                line_rate: (50 - uncovered) as f64 / 50.0,
                branch_rate: 0.0,
                lines,
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            }
        })
        .collect();
    let big_snap = CoverageSnapshot {
        id: "big-snap".into(),
        project_id: "mega".into(),
        commit_sha: Some("deadbeef".into()),
        branch: Some("main".into()),
        target: "JVM_UNIT".into(),
        source: "llvm-cov".into(),
        line_rate: 0.50,
        branch_rate: 0.0,
        lines_covered: 75_000,
        lines_total: 150_000,
        branches_covered: 0,
        branches_total: 0,
        file_count: 3_000,
        files_json: Some(serde_json::to_string(&big_files).unwrap()),
        created_at: Utc::now(),
    };
    db.ingest_snapshot(&big_snap, Some("Mega")).await.unwrap();

    let t_mcp = Instant::now();
    let mcp_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": "get_uncovered_hotspots",
                            "arguments": { "project_id": "mega", "limit": 15 }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), StatusCode::OK);
    let body = mcp_resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    let hotspots = parsed["result"]["structuredContent"]["hotspots"]
        .as_array()
        .unwrap();
    assert_eq!(hotspots.len(), 15);
    // Every top-15 file has the maximum 50 uncovered lines and is tie-broken alphabetically.
    assert_eq!(hotspots[0]["lines_uncovered"], 50);
    assert_eq!(hotspots[0]["path"], "src/f_0049.rs");
    assert_eq!(hotspots[1]["path"], "src/f_0099.rs");
    assert!(
        t_mcp.elapsed().as_secs() < 5,
        "MCP hotspots on 3,000 files should finish fast, took {:?}",
        t_mcp.elapsed()
    );
}
