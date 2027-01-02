use axum::body::Body;
use http_body_util::BodyExt;
use hyper::Request;
use omnivore_core::storage::Database;
use omnivore_server::build_router;
use serde_json::Value;
use tower::ServiceExt;

/// Create an in-memory database for testing.
async fn test_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

/// Helper: make a request and return (status, body bytes).
async fn send(db: Database, mut req: Request<Body>) -> (hyper::StatusCode, Vec<u8>) {
    // Ingest is rate-limited per client peer IP (`ConnectInfo<SocketAddr>`),
    // and `oneshot` requests do not carry socket info by default — so every
    // test in this file would share the `"unknown"` bucket and trip the 60/min
    // ceiling. Give each request a unique loopback peer IP via ConnectInfo
    // unless a test already attached one.
    if req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_none()
    {
        static NEXT_CLIENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = NEXT_CLIENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ip = std::net::Ipv4Addr::new(
            127,
            ((n >> 16) & 0xff) as u8,
            ((n >> 8) & 0xff) as u8,
            (n & 0xff) as u8,
        );
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                ip, 12345,
            ))));
    }

    let app = build_router(db);
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, bytes)
}

fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

// ── Health ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn health_returns_ok() {
    let db = test_db().await;
    let req = Request::get("/api/v1/health").body(Body::empty()).unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);

    let json = json_body(&body);
    assert_eq!(json["status"], "ok");
    assert_eq!(json["version"], "0.1.0");
}

// ── Projects ────────────────────────────────────────────────────────────

#[tokio::test]
async fn list_projects_initially_empty() {
    let db = test_db().await;
    let req = Request::get("/api/v1/projects")
        .body(Body::empty())
        .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), serde_json::json!([]));
}

#[tokio::test]
async fn create_and_list_project() {
    let db = test_db().await;

    // Create
    let create_req = Request::post("/api/v1/projects")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "id": "test-proj",
                "name": "Test Project",
                "description": "A test project"
            })
            .to_string(),
        ))
        .unwrap();

    let (status, body) = send(db.clone(), create_req).await;
    assert_eq!(status, 201);

    let created = json_body(&body);
    assert_eq!(created["id"], "test-proj");
    assert_eq!(created["name"], "Test Project");
    assert_eq!(created["description"], "A test project");

    // List
    let list_req = Request::get("/api/v1/projects")
        .body(Body::empty())
        .unwrap();

    let (status, body) = send(db, list_req).await;
    assert_eq!(status, 200);

    let projects = json_body(&body);
    assert_eq!(projects.as_array().unwrap().len(), 1);
    assert_eq!(projects[0]["id"], "test-proj");
}

// ── Omnivore JSON Ingestion ─────────────────────────────────────────────

fn sample_omnivore_report() -> String {
    serde_json::json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": "my-app",
            "name": "My App",
            "commitSha": "abc123",
            "branch": "main",
            "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.85,
            "branchRate": 0.70,
            "linesCovered": 85,
            "linesTotal": 100,
            "branchesCovered": 14,
            "branchesTotal": 20
        },
        "files": [
            {
                "path": "src/Main.kt",
                "lineRate": 0.90,
                "branchRate": 0.75,
                "lines": [
                    {"lineNumber": 1, "hitCount": 1},
                    {"lineNumber": 2, "hitCount": 0},
                    {"lineNumber": 3, "hitCount": 1}
                ]
            }
        ]
    })
    .to_string()
}

#[tokio::test]
async fn ingest_omnivore_json() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(sample_omnivore_report()))
        .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["project_id"], "my-app");
    assert_eq!(resp["format"], "Omnivore");
    assert_eq!(resp["line_rate"], 0.85);
    assert_eq!(resp["branch_rate"], 0.70);
}

#[tokio::test]
async fn ingest_omnivore_auto_creates_project() {
    let db = test_db().await;

    // Ingest
    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(sample_omnivore_report()))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert_eq!(status, 201);

    // Verify project was auto-created
    let req = Request::get("/api/v1/projects")
        .body(Body::empty())
        .unwrap();
    let (_, body) = send(db, req).await;
    let projects = json_body(&body);
    assert_eq!(projects.as_array().unwrap().len(), 1);
    assert_eq!(projects[0]["id"], "my-app");
    assert_eq!(projects[0]["name"], "My App");
}

// ── lcov Ingestion ──────────────────────────────────────────────────────

fn sample_lcov() -> String {
    "\
TN:test
SF:src/main.go
DA:1,1
DA:2,1
DA:3,0
DA:4,1
BRDA:2,0,0,1
BRDA:2,0,1,0
BRF:2
BRH:1
LF:4
LH:3
end_of_record
"
    .to_string()
}

#[tokio::test]
async fn ingest_lcov_with_explicit_format() {
    let db = test_db().await;
    let req = Request::post(
        "/api/v1/ingest/coverage?format=lcov&project_id=go-svc&project_name=Go+Service",
    )
    .body(Body::from(sample_lcov()))
    .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["project_id"], "go-svc");
    assert_eq!(resp["format"], "Lcov");
    assert_eq!(resp["line_rate"], 0.75);
}

#[tokio::test]
async fn ingest_lcov_auto_detected() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage?project_id=go-svc")
        .body(Body::from(sample_lcov()))
        .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["format"], "Lcov");
}

// ── llvm-cov Ingestion ──────────────────────────────────────────────────

fn sample_llvm_cov() -> String {
    serde_json::json!({
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [
            {
                "files": [
                    {
                        "filename": "src/main.rs",
                        "segments": [
                            [1, 1, 5, true, true],
                            [3, 1, 0, true, true],
                            [5, 1, 2, true, true]
                        ],
                        "summary": {
                            "lines": {"count": 5, "covered": 4, "percent": 80.0},
                            "branches": {"count": 2, "covered": 1, "percent": 50.0}
                        }
                    }
                ],
                "totals": {
                    "lines": {"count": 5, "covered": 4, "percent": 80.0},
                    "branches": {"count": 2, "covered": 1, "percent": 50.0}
                }
            }
        ]
    })
    .to_string()
}

#[tokio::test]
async fn ingest_llvm_cov() {
    let db = test_db().await;
    let req = Request::post(
        "/api/v1/ingest/coverage?format=llvm-cov&project_id=rust-app&project_name=Rust+App",
    )
    .header("Content-Type", "application/json")
    .body(Body::from(sample_llvm_cov()))
    .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["project_id"], "rust-app");
    assert_eq!(resp["format"], "LlvmCov");
    assert_eq!(resp["line_rate"], 0.8);
}

#[tokio::test]
async fn ingest_llvm_cov_auto_detected() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage?project_id=rust-app")
        .header("Content-Type", "application/json")
        .body(Body::from(sample_llvm_cov()))
        .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["format"], "LlvmCov");
}

// ── JaCoCo / Kover XML Ingestion ─────────────────────────────────────────

fn sample_jacoco() -> String {
    r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<!DOCTYPE report PUBLIC "-//JACOCO//DTD Report 1.1//EN" "report.dtd">
<report name="kmp-test-rig">
  <package name="com/example/app">
    <sourcefile name="Calculator.kt">
      <line nr="5" mi="0" ci="4" mb="0" cb="0"/>
      <line nr="6" mi="0" ci="6" mb="1" cb="1"/>
      <line nr="7" mi="3" ci="0" mb="0" cb="0"/>
    </sourcefile>
  </package>
  <counter type="LINE" missed="1" covered="2"/>
  <counter type="BRANCH" missed="1" covered="1"/>
</report>
"#
    .to_string()
}

#[tokio::test]
async fn ingest_kover_explicit_format() {
    let db = test_db().await;
    let req = Request::post(
        "/api/v1/ingest/coverage?format=kover&project_id=kmp-app&project_name=KMP+App",
    )
    .body(Body::from(sample_jacoco()))
    .unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["project_id"], "kmp-app");
    assert_eq!(resp["format"], "Kover");
    // 2/3 lines covered.
    assert!((resp["line_rate"].as_f64().unwrap() - 2.0 / 3.0).abs() < 1e-6);
}

#[tokio::test]
async fn ingest_jacoco_auto_detected_sets_target_and_source() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage?project_id=kmp-app")
        .body(Body::from(sample_jacoco()))
        .unwrap();

    let (status, body) = send(db.clone(), req).await;
    assert_eq!(status, 201);
    assert_eq!(json_body(&body)["format"], "Jacoco");

    // Auto-detected XML defaults to JVM_UNIT and records jacoco provenance.
    let snap = db.get_latest_snapshot("kmp-app").await.unwrap().unwrap();
    assert_eq!(snap.target, "JVM_UNIT");
    assert_eq!(snap.source, "jacoco");
}

#[tokio::test]
async fn ingest_kover_target_override() {
    let db = test_db().await;
    let req = Request::post(
        "/api/v1/ingest/coverage?format=kover&project_id=kmp-app&target=ANDROID_INSTRUMENTED",
    )
    .body(Body::from(sample_jacoco()))
    .unwrap();

    let (status, _) = send(db.clone(), req).await;
    assert_eq!(status, 201);

    let snap = db.get_latest_snapshot("kmp-app").await.unwrap().unwrap();
    assert_eq!(snap.target, "ANDROID_INSTRUMENTED");
    assert_eq!(snap.source, "kover");
}

#[tokio::test]
async fn ingest_kover_and_agent_form_separate_series() {
    let db = test_db().await;

    // Kover import for JVM_UNIT.
    let req = Request::post("/api/v1/ingest/coverage?format=kover&project_id=dual")
        .body(Body::from(sample_jacoco()))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert_eq!(status, 201);

    // Native agent JVM_UNIT for the same project.
    let omni = serde_json::json!({
        "version": "0.1.0", "format": "omnivore",
        "project": {"id": "dual", "name": "Dual", "target": "JVM_UNIT"},
        "coverage": {"lineRate": 0.9, "branchRate": 0.8, "linesCovered": 9, "linesTotal": 10, "branchesCovered": 8, "branchesTotal": 10},
        "files": [{"path": "A.kt", "lineRate": 0.9, "branchRate": 0.8, "lines": [{"lineNumber": 1, "hitCount": 1}]}]
    }).to_string();
    let req = Request::post("/api/v1/ingest/coverage?format=omnivore")
        .header("Content-Type", "application/json")
        .body(Body::from(omni))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert_eq!(status, 201);

    // Same target, two sources → two distinct series.
    let series = db.get_series_for_project("dual").await.unwrap();
    assert_eq!(
        series.len(),
        2,
        "expected two (target, source) series, got {series:?}"
    );
    assert!(series.contains(&("JVM_UNIT".to_string(), "kover".to_string())));
    assert!(series.contains(&("JVM_UNIT".to_string(), "omnivore-agent".to_string())));
}

// ── Bad requests ────────────────────────────────────────────────────────

#[tokio::test]
async fn ingest_bad_format_returns_400() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage?format=cobertura")
        .body(Body::from("{}"))
        .unwrap();

    let (status, _) = send(db, req).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn ingest_invalid_json_returns_400() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage?format=omnivore")
        .header("Content-Type", "application/json")
        .body(Body::from("not json at all"))
        .unwrap();

    let (status, _) = send(db, req).await;
    assert_eq!(status, 400);
}

// ── Coverage queries ────────────────────────────────────────────────────

#[tokio::test]
async fn get_latest_returns_404_when_empty() {
    let db = test_db().await;
    let req = Request::get("/api/v1/coverage/nonexistent/latest")
        .body(Body::empty())
        .unwrap();

    let (status, _) = send(db, req).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn get_latest_after_ingest() {
    let db = test_db().await;

    // Ingest
    let ingest = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(sample_omnivore_report()))
        .unwrap();
    let (status, _) = send(db.clone(), ingest).await;
    assert_eq!(status, 201);

    // Query latest
    let req = Request::get("/api/v1/coverage/my-app/latest")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);

    let snapshot = json_body(&body);
    assert_eq!(snapshot["project_id"], "my-app");
    assert_eq!(snapshot["line_rate"], 0.85);
    assert_eq!(snapshot["lines_covered"], 85);
    assert_eq!(snapshot["lines_total"], 100);
}

#[tokio::test]
async fn get_trend_after_ingest() {
    let db = test_db().await;

    // Ingest twice
    for _ in 0..2 {
        let req = Request::post("/api/v1/ingest/coverage")
            .header("Content-Type", "application/json")
            .body(Body::from(sample_omnivore_report()))
            .unwrap();
        let (status, _) = send(db.clone(), req).await;
        assert_eq!(status, 201);
    }

    // Query trend
    let req = Request::get("/api/v1/coverage/my-app/trend?limit=10")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);

    let trend = json_body(&body);
    assert_eq!(trend.as_array().unwrap().len(), 2);
    assert_eq!(trend[0]["line_rate"], 0.85);
}

// ── HTML pages ──────────────────────────────────────────────────────────

#[tokio::test]
async fn projects_page_renders_html() {
    let db = test_db().await;
    let req = Request::get("/").body(Body::empty()).unwrap();

    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);

    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("<!doctype html>") || html.contains("<!DOCTYPE html>"));
    assert!(html.contains("Omnivore"));
}

#[tokio::test]
async fn project_detail_page_after_ingest() {
    let db = test_db().await;

    // Ingest first
    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(sample_omnivore_report()))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert_eq!(status, 201);

    // Render detail page
    let req = Request::get("/projects/my-app")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);

    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("My App") || html.contains("my-app"));
}

// ── End-to-end: ingest test-rig report ──────────────────────────────────

#[tokio::test]
async fn end_to_end_test_rig_report() {
    // A committed fixture, not a Gradle build artifact. `include_str!` of
    // `test-rigs/kmp-test-rig/build/...` meant `cargo test` failed to *compile*
    // on a clean checkout until someone had run the Gradle rig first, which
    // silently made the dashboard's whole test suite un-runnable in CI.
    let report = include_str!("fixtures/kmp-test-rig-report.json");

    let db = test_db().await;

    // Ingest the real test-rig report
    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(report.to_string()))
        .unwrap();
    let (status, body) = send(db.clone(), req).await;
    assert_eq!(status, 201);

    let resp = json_body(&body);
    assert_eq!(resp["project_id"], "kmp-test-rig");
    assert_eq!(resp["format"], "Omnivore");

    // Verify project was created
    let req = Request::get("/api/v1/projects")
        .body(Body::empty())
        .unwrap();
    let (_, body) = send(db.clone(), req).await;
    let projects = json_body(&body);
    assert_eq!(projects[0]["id"], "kmp-test-rig");

    // Verify latest snapshot
    let req = Request::get("/api/v1/coverage/kmp-test-rig/latest")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db.clone(), req).await;
    assert_eq!(status, 200);

    let snapshot = json_body(&body);
    assert_eq!(snapshot["project_id"], "kmp-test-rig");
    assert!(snapshot["line_rate"].as_f64().unwrap() > 0.50);
    assert!(snapshot["lines_total"].as_i64().unwrap() > 50);
    assert!(snapshot["files_json"].is_string());

    // Verify trend
    let req = Request::get("/api/v1/coverage/kmp-test-rig/trend")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db.clone(), req).await;
    assert_eq!(status, 200);
    let trend = json_body(&body);
    assert_eq!(trend.as_array().unwrap().len(), 1);

    // Verify HTML pages render
    let req = Request::get("/").body(Body::empty()).unwrap();
    let (status, body) = send(db.clone(), req).await;
    assert_eq!(status, 200);
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("kmp-test-rig"));

    let req = Request::get("/projects/kmp-test-rig")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("kmp-test-rig"));
}

// ── Retention pruning ──────────────────────────────────────────────────

#[tokio::test]
async fn retention_prunes_old_snapshots() {
    use chrono::Utc;
    use omnivore_core::model::coverage::CoverageSnapshot;

    let db = test_db().await;

    // Set low retention limits for testing via DB
    let mut settings = db.get_global_settings().await.unwrap();
    settings.retention_full = 3;
    settings.retention_summary = 2;
    db.update_global_settings(&settings).await.unwrap();

    // Create project
    db.create_project(&omnivore_core::model::project::CreateProject {
        id: "retention-test".to_string(),
        name: "Retention Test".to_string(),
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

    // Insert 7 snapshots (exceeds full=3, summary=2, total=5)
    for i in 0..7 {
        let snap = CoverageSnapshot {
            id: format!("snap-{i}"),
            project_id: "retention-test".to_string(),
            commit_sha: Some(format!("abc{i}")),
            branch: Some("main".to_string()),
            target: "JVM_UNIT".to_string(),
            source: "omnivore-agent".to_string(),
            line_rate: 0.5 + (i as f64 * 0.05),
            branch_rate: 0.4,
            lines_covered: 50 + i,
            lines_total: 100,
            branches_covered: 40,
            branches_total: 100,
            file_count: 10,
            created_at: Utc::now(),
            files_json: Some(format!(r#"[{{"path":"file{i}.kt","lineRate":0.5}}]"#)),
        };
        db.insert_snapshot(&snap).await.unwrap();
        db.prune_snapshots("retention-test", "JVM_UNIT", "omnivore-agent")
            .await
            .unwrap();
        // Small delay to ensure ordering by created_at
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Query all remaining snapshots
    let all = db
        .get_snapshots_for_project("retention-test", 100)
        .await
        .unwrap();

    // Should have 5 total (3 full + 2 summary), 2 deleted
    assert_eq!(
        all.len(),
        5,
        "Expected 5 snapshots after pruning, got {}",
        all.len()
    );

    // The 3 newest should have files_json
    let with_files: Vec<_> = all.iter().filter(|s| s.files_json.is_some()).collect();
    assert_eq!(
        with_files.len(),
        3,
        "Expected 3 snapshots with full file data, got {}",
        with_files.len()
    );

    // The 2 oldest remaining should have files_json = None (summary-only)
    let without_files: Vec<_> = all.iter().filter(|s| s.files_json.is_none()).collect();
    assert_eq!(
        without_files.len(),
        2,
        "Expected 2 summary-only snapshots, got {}",
        without_files.len()
    );
}

// ── Security regressions ────────────────────────────────────────────────
//
// Each test below pins a specific defect found in review. They are grouped
// together so it is obvious what breaks if the corresponding guard is removed.

/// Build an omnivore report with caller-chosen identity fields, so a test can
/// push hostile strings through the ingest path the way an untrusted uploader
/// would.
fn report_with(project_id: &str, project_name: &str, file_path: &str) -> String {
    serde_json::json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": project_id,
            "name": project_name,
            "commitSha": "abc123",
            "branch": "main",
            "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.5, "branchRate": 0.5,
            "linesCovered": 1, "linesTotal": 2,
            "branchesCovered": 1, "branchesTotal": 2
        },
        "files": [{
            "path": file_path,
            "lineRate": 0.5,
            "branchRate": 0.5,
            "lines": [
                {"lineNumber": 1, "hitCount": 1},
                {"lineNumber": 2, "hitCount": 0}
            ]
        }]
    })
    .to_string()
}

async fn ingest(db: &Database, body: String) -> hyper::StatusCode {
    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .unwrap();
    send(db.clone(), req).await.0
}

async fn get_text(db: &Database, uri: &str) -> (hyper::StatusCode, String) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let (status, body) = send(db.clone(), req).await;
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// The embed endpoint renders the project name into an SVG served as
/// `image/svg+xml`. Opened directly that is a document, so unescaped markup
/// would execute on the dashboard's own origin.
#[tokio::test]
async fn embed_svg_escapes_project_name() {
    let db = test_db().await;
    let hostile = r#"</text><script>alert(1)</script>"#;
    assert_eq!(
        ingest(&db, report_with("xss-embed", hostile, "a/B.kt")).await,
        201
    );

    let (status, svg) = get_text(&db, "/embed/xss-embed/trend").await;
    assert_eq!(status, 200);
    assert!(
        !svg.contains("<script>"),
        "project name was not escaped into the SVG: {svg}"
    );
    assert!(
        svg.contains("&lt;script&gt;"),
        "expected escaped markup: {svg}"
    );
}

/// Dimensions come straight off the query string and feed the SVG geometry.
#[tokio::test]
async fn embed_svg_clamps_dimensions() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("dims", "Dims", "a/B.kt")).await,
        201
    );

    let (status, svg) = get_text(&db, "/embed/dims/trend?width=99999999&height=-5").await;
    assert_eq!(status, 200);
    assert!(svg.contains(r#"width="4000""#), "width not clamped: {svg}");
    assert!(svg.contains(r#"height="60""#), "height not clamped: {svg}");
}

/// Older Omnivore JSON payloads that include a legacy `dependencies` field
/// still ingest cleanly (unknown fields are ignored), and the removed
/// dependency graph endpoints return 404.
#[tokio::test]
async fn legacy_omnivore_json_with_dependencies_field_still_ingests() {
    let db = test_db().await;
    let body = serde_json::json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": "legacy-json", "name": "Legacy JSON",
            "commitSha": "abc", "branch": "main", "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.5, "branchRate": 0.5,
            "linesCovered": 1, "linesTotal": 2,
            "branchesCovered": 1, "branchesTotal": 2
        },
        "files": [{
            "path": "a/B.kt", "lineRate": 0.5, "branchRate": 0.5,
            "lines": [{"lineNumber": 1, "hitCount": 1}]
        }],
        "dependencies": {
            "modules": [{"id": ":app", "name": "app", "type": "INTERNAL"}],
            "edges": []
        }
    })
    .to_string();
    assert_eq!(ingest(&db, body).await, 201);

    let (page_status, _) = get_text(&db, "/projects/legacy-json/dependencies").await;
    assert_eq!(page_status, 404);
    let (api_status, _) = get_text(&db, "/api/v1/coverage/legacy-json/dependencies").await;
    assert_eq!(api_status, 404);
}

/// Databases created by earlier versions that still carry a `dependencies_json`
/// column must continue to open, read existing rows, and insert new snapshots.
#[tokio::test]
async fn migrates_a_database_with_legacy_dependencies_json_column() {
    let dir = std::env::temp_dir().join(format!("omnivore-legacy-deps-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}?mode=rwc", dir.join("legacy-deps.db").display());

    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        for stmt in [
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT,
                github_repo TEXT, source_root TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE TABLE coverage_snapshots (id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL REFERENCES projects(id), commit_sha TEXT, branch TEXT,
                target TEXT NOT NULL, source TEXT NOT NULL DEFAULT 'omnivore-agent',
                line_rate REAL NOT NULL, branch_rate REAL NOT NULL,
                lines_covered INTEGER NOT NULL, lines_total INTEGER NOT NULL,
                branches_covered INTEGER NOT NULL, branches_total INTEGER NOT NULL,
                file_count INTEGER NOT NULL, created_at TEXT NOT NULL,
                files_json TEXT, dependencies_json TEXT)",
            "INSERT INTO projects VALUES ('legacy-deps','Legacy Deps',NULL,NULL,NULL,
                '2025-01-01T00:00:00Z','2025-01-01T00:00:00Z')",
            "INSERT INTO coverage_snapshots VALUES ('s1','legacy-deps','abc','main','JVM_UNIT',
                'omnivore-agent',0.8,0.6,8,10,3,5,1,'2025-01-01T00:00:00Z','[]',
                '{\"modules\":[],\"edges\":[]}')",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        pool.close().await;
    }

    let db = Database::new(&url)
        .await
        .expect("opening DB with legacy dependencies_json column must succeed");

    let existing = db
        .get_latest_snapshot("legacy-deps")
        .await
        .unwrap()
        .expect("existing snapshot should remain readable");
    assert_eq!(existing.id, "s1");

    assert_eq!(
        ingest(&db, report_with("legacy-deps", "Legacy Deps", "New.kt")).await,
        201
    );
    let latest = db
        .get_latest_snapshot("legacy-deps")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(latest.id, "s1");

    let _ = std::fs::remove_dir_all(&dir);
}

/// File paths are interpolated into `onclick="toggleDir(this, '…')"`, so a
/// path containing a single quote could previously close the JS string.
#[tokio::test]
async fn file_tree_escapes_single_quotes_in_paths() {
    let db = test_db().await;
    let hostile_dir = r#"ev'il"#;
    assert_eq!(
        ingest(
            &db,
            report_with("quote-xss", "Quote", &format!("{hostile_dir}/pkg/B.kt"))
        )
        .await,
        201
    );

    let (status, html) = get_text(&db, "/projects/quote-xss").await;
    assert_eq!(status, 200);
    assert!(
        !html.contains("toggleDir(this, 'ev'il"),
        "single quote in a file path was not escaped"
    );
    assert!(html.contains("&#39;"), "expected an escaped single quote");
}

/// `github_repo` decides which repository the server fetches source from and
/// comments on, so it must not accept a value that alters a URL path.
#[tokio::test]
async fn update_project_rejects_malformed_repo_slug() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("slug-proj", "Slug", "a/B.kt")).await,
        201
    );

    let req = Request::patch("/api/v1/projects/slug-proj")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({"github_repo": "owner/repo/../../user"}).to_string(),
        ))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert_eq!(status, 400);

    // A well-formed slug still works.
    let req = Request::patch("/api/v1/projects/slug-proj")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({"github_repo": "jkjamies/omnivore"}).to_string(),
        ))
        .unwrap();
    let (status, _) = send(db, req).await;
    assert_eq!(status, 200);
}

/// Once any API key exists, every write endpoint must demand one — the
/// projects API used to be reachable with no credential at all.
#[tokio::test]
async fn write_endpoints_require_api_key_once_one_exists() {
    let db = test_db().await;
    let created = db.create_api_key("ci", None).await.unwrap();

    // No header → rejected.
    let req = Request::post("/api/v1/projects")
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({"id": "guarded", "name": "Guarded"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(db.clone(), req).await.0, 401);

    assert_eq!(
        ingest(&db, report_with("guarded-ingest", "G", "a/B.kt")).await,
        401
    );

    // Valid key → accepted.
    let req = Request::post("/api/v1/projects")
        .header("Content-Type", "application/json")
        .header("X-API-Key", created.key.clone())
        .body(Body::from(
            serde_json::json!({"id": "guarded", "name": "Guarded"}).to_string(),
        ))
        .unwrap();
    assert_eq!(send(db.clone(), req).await.0, 201);
}

/// A project-scoped key must not be usable against a different project.
#[tokio::test]
async fn project_scoped_key_cannot_write_other_projects() {
    let db = test_db().await;
    db.create_project(&omnivore_core::model::project::CreateProject {
        id: "owned".into(),
        name: "Owned".into(),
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
    let scoped = db.create_api_key("scoped", Some("owned")).await.unwrap();

    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .header("X-API-Key", scoped.key.clone())
        .body(Body::from(report_with("someone-else", "Other", "a/B.kt")))
        .unwrap();
    assert_eq!(send(db.clone(), req).await.0, 403);

    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .header("X-API-Key", scoped.key)
        .body(Body::from(report_with("owned", "Owned", "a/B.kt")))
        .unwrap();
    assert_eq!(send(db, req).await.0, 201);
}

/// Deleting a project must take its scoped API keys with it, or those keys
/// outlive the thing they authorise.
#[tokio::test]
async fn deleting_a_project_revokes_its_scoped_keys() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("doomed", "Doomed", "a/B.kt")).await,
        201
    );
    let key = db.create_api_key("scoped", Some("doomed")).await.unwrap();

    db.delete_project("doomed").await.unwrap();

    assert!(
        db.validate_api_key(&key.key).await.unwrap().is_none(),
        "scoped API key survived deletion of its project"
    );
}

/// The ratchet floor is a promise about the main line. A feature-branch build
/// must not be able to raise it permanently.
#[tokio::test]
async fn ratchet_floor_only_advances_on_main_line_branches() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("ratchet", "Ratchet", "a/B.kt")).await,
        201
    );
    db.update_project_ratchet("ratchet", true, Some(0.40), Some(0.40))
        .await
        .unwrap();

    let high_on_feature = serde_json::json!({
        "version": "0.1.0", "format": "omnivore",
        "project": {
            "id": "ratchet", "name": "Ratchet",
            "commitSha": "feat", "branch": "feature/spike", "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.99, "branchRate": 0.99,
            "linesCovered": 99, "linesTotal": 100,
            "branchesCovered": 99, "branchesTotal": 100
        },
        "files": []
    })
    .to_string();
    assert_eq!(ingest(&db, high_on_feature).await, 201);

    let project = db.get_project("ratchet").await.unwrap().unwrap();
    assert_eq!(
        project.ratchet_line_floor,
        Some(0.40),
        "a feature branch raised the ratchet floor"
    );

    // The same numbers on main do advance it.
    let high_on_main = serde_json::json!({
        "version": "0.1.0", "format": "omnivore",
        "project": {
            "id": "ratchet", "name": "Ratchet",
            "commitSha": "main1", "branch": "main", "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.99, "branchRate": 0.99,
            "linesCovered": 99, "linesTotal": 100,
            "branchesCovered": 99, "branchesTotal": 100
        },
        "files": []
    })
    .to_string();
    assert_eq!(ingest(&db, high_on_main).await, 201);

    let project = db.get_project("ratchet").await.unwrap().unwrap();
    assert!(
        project.ratchet_line_floor.unwrap() > 0.98,
        "main-line build failed to advance the floor"
    );
}

// ── Upgrade path ────────────────────────────────────────────────────────

/// Starting against a database created by an older Omnivore must work.
///
/// Regression test for a startup-blocking bug: `run_migrations` applied
/// `schema.sql` before the guarded `ALTER TABLE`s, and `schema.sql` contains an
/// index over `coverage_snapshots.source`. On an existing database
/// `CREATE TABLE IF NOT EXISTS` is a no-op, so the column did not exist yet and
/// index creation failed with "no such column: source" — the server refused to
/// start, and no test caught it because every test built its database from
/// `schema.sql` in the first place.
#[tokio::test]
async fn migrates_a_database_created_by_an_older_version() {
    let dir = std::env::temp_dir().join(format!("omnivore-upgrade-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}?mode=rwc", dir.join("legacy.db").display());

    // The schema as it existed before this change: no `source` column, no
    // tags/ratchet/retention columns, and no sessions or permission_cache.
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        for stmt in [
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT,
                github_repo TEXT, source_root TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "CREATE TABLE coverage_snapshots (id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL REFERENCES projects(id), commit_sha TEXT, branch TEXT,
                target TEXT NOT NULL, line_rate REAL NOT NULL, branch_rate REAL NOT NULL,
                lines_covered INTEGER NOT NULL, lines_total INTEGER NOT NULL,
                branches_covered INTEGER NOT NULL, branches_total INTEGER NOT NULL,
                file_count INTEGER NOT NULL, created_at TEXT NOT NULL, files_json TEXT)",
            "CREATE TABLE settings (id INTEGER PRIMARY KEY CHECK(id = 1),
                default_line_threshold REAL NOT NULL DEFAULT 0.8,
                default_branch_threshold REAL NOT NULL DEFAULT 0.8)",
            "INSERT INTO settings (id) VALUES (1)",
            "INSERT INTO projects VALUES ('legacy','Legacy App',NULL,NULL,NULL,
                '2024-01-01T00:00:00Z','2024-01-01T00:00:00Z')",
            "INSERT INTO coverage_snapshots VALUES ('s1','legacy','abc','main','JVM_UNIT',
                0.5,0.5,5,10,1,2,1,'2024-01-01T00:00:00Z','[]')",
        ] {
            sqlx::query(stmt).execute(&pool).await.unwrap();
        }
        pool.close().await;
    }

    // The actual assertion: this must not error.
    let db = Database::new(&url)
        .await
        .expect("migrating an older database must succeed");

    // Existing data survives, and `source` backfills to the native agent.
    let project = db.get_project("legacy").await.unwrap();
    assert!(
        project.is_some(),
        "the legacy project should still be present"
    );
    assert!(
        !project.unwrap().ratchet_enabled,
        "columns added by the ALTER phase should be readable"
    );

    let snapshot = db.get_latest_snapshot("legacy").await.unwrap().unwrap();
    assert_eq!(snapshot.target, "JVM_UNIT");
    assert_eq!(
        snapshot.source, "omnivore-agent",
        "rows predating multi-source ingestion backfill to the native agent"
    );

    // Re-opening is idempotent.
    Database::new(&url)
        .await
        .expect("running migrations twice must be a no-op");

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Aggregation and series correctness ──────────────────────────────────

type FileBranchSpec<'a> = (&'a str, i64, i64, &'a [(i32, i64)]);

/// Build a report with explicit per-file branch counts.
fn report_with_branches(project_id: &str, target: &str, files: &[FileBranchSpec<'_>]) -> String {
    let file_json: Vec<Value> = files
        .iter()
        .map(|(path, br_cov, br_tot, lines)| {
            let line_json: Vec<Value> = lines
                .iter()
                .map(|(n, h)| serde_json::json!({"lineNumber": n, "hitCount": h}))
                .collect();
            let covered = lines.iter().filter(|(_, h)| *h > 0).count() as f64;
            serde_json::json!({
                "path": path,
                "lineRate": if lines.is_empty() { 0.0 } else { covered / lines.len() as f64 },
                "branchRate": if *br_tot > 0 { *br_cov as f64 / *br_tot as f64 } else { 0.0 },
                "lines": line_json,
                "branchesCovered": br_cov,
                "branchesTotal": br_tot,
            })
        })
        .collect();

    serde_json::json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": project_id, "name": project_id,
            "commitSha": "abc", "branch": "main", "target": target
        },
        "coverage": {
            "lineRate": 0.5, "branchRate": 0.5,
            "linesCovered": 1, "linesTotal": 2,
            "branchesCovered": files.iter().map(|f| f.1).sum::<i64>(),
            "branchesTotal": files.iter().map(|f| f.2).sum::<i64>()
        },
        "files": file_json
    })
    .to_string()
}

/// Composite must union shared files rather than counting them twice.
#[tokio::test]
async fn composite_unions_files_shared_between_targets() {
    let db = test_db().await;

    // The same file, exercised on different lines by two targets.
    let unit = report_with_branches(
        "composite",
        "JVM_UNIT",
        &[("pkg/Shared.kt", 0, 0, &[(1, 1), (2, 0), (3, 0), (4, 0)])],
    );
    let instrumented = report_with_branches(
        "composite",
        "ANDROID_INSTRUMENTED",
        &[("pkg/Shared.kt", 0, 0, &[(1, 0), (2, 1), (3, 0), (4, 0)])],
    );
    assert_eq!(ingest(&db, unit).await, 201);
    assert_eq!(ingest(&db, instrumented).await, 201);

    let (status, html) = get_text(&db, "/projects/composite").await;
    assert_eq!(status, 200);

    // Union: 4 distinct lines, 2 covered. Summing would claim 8 lines — twice
    // as many as the file actually has.
    assert!(
        html.contains("2 / 4 lines"),
        "composite should union the shared file to 2/4 lines; summing would give 2/8"
    );
    assert!(
        !html.contains("/ 8 lines"),
        "composite double-counted a file present in both targets"
    );
}

/// A project with two series must not answer /latest with an arbitrary one.
#[tokio::test]
async fn latest_requires_a_series_when_several_exist() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("multi", "Multi", "a/B.kt")).await,
        201
    );

    // One series: the parameters are optional.
    let req = Request::get("/api/v1/coverage/multi/latest")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(db.clone(), req).await.0, 200);

    // Add a second series.
    let other = serde_json::json!({
        "version": "0.1.0", "format": "omnivore",
        "project": {
            "id": "multi", "name": "Multi",
            "commitSha": "abc", "branch": "main", "target": "ANDROID_INSTRUMENTED"
        },
        "coverage": {
            "lineRate": 0.9, "branchRate": 0.9,
            "linesCovered": 9, "linesTotal": 10,
            "branchesCovered": 9, "branchesTotal": 10
        },
        "files": []
    })
    .to_string();
    assert_eq!(ingest(&db, other).await, 201);

    // Ambiguous now — the caller must choose rather than get a coin flip.
    let req = Request::get("/api/v1/coverage/multi/latest")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(db.clone(), req).await.0, 300);

    // Naming the target resolves it.
    let req = Request::get("/api/v1/coverage/multi/latest?target=ANDROID_INSTRUMENTED")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db.clone(), req).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["target"], "ANDROID_INSTRUMENTED");

    // And the series list tells them what is available.
    let req = Request::get("/api/v1/coverage/multi/series")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body).as_array().unwrap().len(), 2);
}

/// Trends must not interleave two series into one sawtooth line.
#[tokio::test]
async fn trend_returns_a_single_series() {
    let db = test_db().await;
    assert_eq!(ingest(&db, report_with("trendy", "T", "a/B.kt")).await, 201);
    assert_eq!(ingest(&db, report_with("trendy", "T", "a/B.kt")).await, 201);

    let req = Request::get("/api/v1/coverage/trendy/trend?target=JVM_UNIT")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 200);
    let points = json_body(&body);
    let points = points.as_array().unwrap();
    assert_eq!(points.len(), 2);
    assert!(
        points
            .iter()
            .all(|p| p["target"] == "JVM_UNIT" && p["source"] == "omnivore-agent"),
        "trend mixed series"
    );
}

/// Auto-create is convenient by default but must be closable.
#[tokio::test]
async fn project_autocreate_can_be_disabled() {
    // Pin the setting on this Database rather than in the environment. Setting
    // it process-wide made every other test that was mid-ingest at that instant
    // fail intermittently, since they all read the same variable.
    let db = test_db().await.with_project_autocreate(false);

    let status = ingest(&db, report_with("unknown-project", "X", "a/B.kt")).await;
    assert_eq!(
        status, 404,
        "an unknown project is a client error, not a server fault"
    );

    let req = Request::get("/api/v1/projects")
        .body(Body::empty())
        .unwrap();
    let (_, body) = send(db, req).await;
    assert_eq!(
        json_body(&body).as_array().unwrap().len(),
        0,
        "no project should have been created"
    );
}

/// malformed omnivore report.
#[tokio::test]
async fn unknown_json_is_reported_as_unknown_format() {
    let db = test_db().await;
    let req = Request::post("/api/v1/ingest/coverage")
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"some":"unrelated","json":true}"#))
        .unwrap();
    let (status, body) = send(db, req).await;
    assert_eq!(status, 400);
    let message = String::from_utf8_lossy(&body);
    assert!(
        message.contains("detect format"),
        "expected a format-detection error, got: {message}"
    );
}

/// A project ID with quotes must not corrupt the download header.
#[tokio::test]
async fn export_filename_is_sanitized() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("weird\"id", "Weird", "a/B.kt")).await,
        201
    );

    let req = Request::get("/projects/weird%22id/export/report?format=json")
        .body(Body::empty())
        .unwrap();
    let app = build_router(db);
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let disposition = resp
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !disposition.contains("weird\"id"),
        "unsanitized project id reached the header: {disposition}"
    );
}

// ── Resource-exhaustion regressions ─────────────────────────────────────

/// A stored line number decides how much work a *later* request does.
///
/// The file coverage page renders one row per line from 1 up to the highest
/// line it has coverage for, so a single record claiming line 2,000,000,000
/// turned every subsequent view of that page into an attempt to allocate two
/// billion rows. Ingest is unauthenticated on a default install and the record
/// persists, so one small upload was a durable denial of service against
/// whoever opened the page next — including an admin.
#[tokio::test]
async fn implausible_line_numbers_are_dropped_at_ingest() {
    let db = test_db().await;

    let body = serde_json::json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": "line-bomb", "name": "Line Bomb",
            "commitSha": "abc", "branch": "main", "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 1.0, "branchRate": 0.0,
            "linesCovered": 1, "linesTotal": 1,
            "branchesCovered": 0, "branchesTotal": 0
        },
        "files": [{
            "path": "src/Main.kt",
            "lineRate": 1.0,
            "branchRate": 0.0,
            "lines": [
                {"lineNumber": 7, "hitCount": 1},
                {"lineNumber": 2000000000, "hitCount": 1},
                {"lineNumber": 0, "hitCount": 1},
                {"lineNumber": -5, "hitCount": 1}
            ]
        }]
    })
    .to_string();

    // The upload still succeeds — a broken producer keeps the coverage it got
    // right — but the impossible records do not reach storage.
    assert_eq!(ingest(&db, body).await, 201);

    let (status, page) = get_text(&db, "/projects/line-bomb/files/src/Main.kt").await;
    assert_eq!(status, 200);
    assert!(
        !page.contains("2000000000"),
        "an implausible line number reached the rendered page"
    );
    // Line 7 is real, so the page still goes up to it.
    assert!(
        page.contains(">7<"),
        "the plausible line should still render"
    );

    // Stored totals describe the records that were kept, not the raw upload.
    let snapshot = db.get_latest_snapshot("line-bomb").await.unwrap().unwrap();
    assert_eq!((snapshot.lines_covered, snapshot.lines_total), (1, 1));
    assert_eq!(snapshot.line_rate, 1.0);
}

/// The trend embed is an image, so it cannot answer 300. With several series
/// it charts the one uploaded to most recently, never a mix of them.
#[tokio::test]
async fn embed_charts_one_series_when_several_exist() {
    let db = test_db().await;
    // Two JVM_UNIT uploads, then one ANDROID_INSTRUMENTED upload (the newest).
    assert_eq!(
        ingest(&db, report_with("embed-multi", "E", "a/B.kt")).await,
        201
    );
    assert_eq!(
        ingest(&db, report_with("embed-multi", "E", "a/B.kt")).await,
        201
    );
    let instrumented = serde_json::json!({
        "version": "0.1.0", "format": "omnivore",
        "project": {
            "id": "embed-multi", "name": "E",
            "commitSha": "abc", "branch": "main", "target": "ANDROID_INSTRUMENTED"
        },
        "coverage": {
            "lineRate": 0.9, "branchRate": 0.9,
            "linesCovered": 9, "linesTotal": 10,
            "branchesCovered": 9, "branchesTotal": 10
        },
        "files": []
    })
    .to_string();
    assert_eq!(ingest(&db, instrumented).await, 201);

    let points = |svg: &str| -> usize {
        svg.split("<polyline points=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .map_or(0, |p| p.split_whitespace().count())
    };

    // No selection: the newest series (instrumented, one upload) — not all three.
    let (status, svg) = get_text(&db, "/embed/embed-multi/trend").await;
    assert_eq!(status, 200);
    assert_eq!(points(&svg), 1, "expected only the newest series: {svg}");

    // An explicit selection is honoured.
    let (status, svg) = get_text(&db, "/embed/embed-multi/trend?target=JVM_UNIT").await;
    assert_eq!(status, 200);
    assert_eq!(points(&svg), 2, "expected the two JVM_UNIT uploads: {svg}");
}

/// Directory paths must never be interpolated into inline JS event handlers —
/// HTML entity escaping alone (`&#39;`) is decoded by the HTML parser before
/// JS runs, so `onclick="toggleDir(this, '…')"` remained XSS-able.
#[tokio::test]
async fn file_tree_never_interpolates_paths_into_onclick() {
    let db = test_db().await;
    let hostile = "a');alert(1);//";
    assert_eq!(
        ingest(
            &db,
            report_with("onclick-xss", "Onclick", &format!("{hostile}/Foo.kt"))
        )
        .await,
        201
    );

    let (status, html) = get_text(&db, "/projects/onclick-xss").await;
    assert_eq!(status, 200);
    assert!(
        !html.contains("onclick="),
        "strict CSP pages must never emit inline onclick attributes"
    );
    assert!(
        html.contains(r#"class="tree-dir-btn""#) && html.contains("data-dir="),
        "expected accessible tree-dir-btn reading data-dir via external JS"
    );
}

/// Deleting an API key through `/projects/{id}/api-keys/{key_id}/delete` must
/// only delete keys scoped to `{id}` — never global keys or another project's
/// keys (IDOR prevention).
#[tokio::test]
async fn project_api_key_delete_cannot_revoke_other_projects_or_global_keys() {
    let db = test_db().await;
    assert_eq!(ingest(&db, report_with("proj-a", "A", "A.kt")).await, 201);
    assert_eq!(ingest(&db, report_with("proj-b", "B", "B.kt")).await, 201);

    let global_key = db.create_api_key("global-ci", None).await.unwrap();
    let key_b = db.create_api_key("b-ci", Some("proj-b")).await.unwrap();
    let key_a = db.create_api_key("a-ci", Some("proj-a")).await.unwrap();

    // Attempt to delete Project B's key and the global key via Project A's route.
    for victim_id in [&key_b.id, &global_key.id] {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/projects/proj-a/api-keys/{victim_id}/delete"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(""))
            .unwrap();
        let (status, _) = send(db.clone(), req).await;
        assert!(status.is_redirection());
    }

    // Both victim keys must still exist and validate.
    assert!(
        db.validate_api_key(&global_key.key)
            .await
            .unwrap()
            .is_some()
    );
    assert!(db.validate_api_key(&key_b.key).await.unwrap().is_some());

    // Deleting Project A's own key through Project A's route succeeds.
    let req = Request::builder()
        .method("POST")
        .uri(format!("/projects/proj-a/api-keys/{}/delete", key_a.id))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(""))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert!(status.is_redirection());
    assert!(db.validate_api_key(&key_a.key).await.unwrap().is_none());
}

/// Settings confirmation prompts must use `data-confirm` rather than inline
/// `onsubmit="return confirm('…')"` so hostile key/project names cannot break
/// out of a JS string after HTML entity decoding.
#[tokio::test]
async fn settings_forms_avoid_inline_onsubmit_js_interpolation() {
    let db = test_db().await;
    let hostile_name = "');alert(1);//";
    assert_eq!(
        ingest(&db, report_with("confirm-xss", hostile_name, "A.kt")).await,
        201
    );
    db.create_api_key(hostile_name, Some("confirm-xss"))
        .await
        .unwrap();
    db.create_api_key(hostile_name, None).await.unwrap();

    let (status, proj_html) = get_text(&db, "/projects/confirm-xss/settings").await;
    assert_eq!(status, 200);
    assert!(
        !proj_html.contains("onsubmit="),
        "inline onsubmit must not be used"
    );
    assert!(proj_html.contains("data-confirm="));

    let (status, global_html) = get_text(&db, "/settings").await;
    assert_eq!(status, 200);
    assert!(
        !global_html.contains("onsubmit="),
        "inline onsubmit must not be used"
    );
    assert!(global_html.contains("data-confirm="));
}

/// Free-form `?target=` flags (e.g. `unit`, `integration`) work across all
/// coverage formats and reject invalid characters.
#[tokio::test]
async fn custom_target_flag_works_across_formats_and_rejects_invalid_targets() {
    let db = test_db().await;
    let lcov_body = "SF:src/app.ts\nDA:1,1\nDA:2,0\nLF:2\nLH:1\nend_of_record\n";

    for flag in ["unit", "integration"] {
        let req = Request::builder()
            .method("POST")
            .uri(format!(
                "/api/v1/ingest/coverage?format=lcov&project_id=flag-app&target={flag}"
            ))
            .body(Body::from(lcov_body))
            .unwrap();
        let (status, _) = send(db.clone(), req).await;
        assert_eq!(status, 201);
    }

    let series = db.get_series_for_project("flag-app").await.unwrap();
    assert_eq!(
        series,
        vec![
            ("integration".to_string(), "lcov".to_string()),
            ("unit".to_string(), "lcov".to_string()),
        ]
    );

    // Invalid target characters must be rejected with 400.
    let bad_req = Request::builder()
        .method("POST")
        .uri("/api/v1/ingest/coverage?format=lcov&project_id=flag-app&target=../escape")
        .body(Body::from(lcov_body))
        .unwrap();
    let (status, _) = send(db.clone(), bad_req).await;
    assert_eq!(status, 400);
}

/// Coverage ratchets are tracked per `(target, source)` series so a high-coverage
/// unit test suite does not cause false warnings on a lower-coverage instrumented
/// suite in the same project.
#[tokio::test]
async fn per_series_ratchet_isolates_unit_and_instrumented_floors() {
    let db = test_db().await;

    let make_report = |target: &str, rate: f64| {
        let cov = (rate * 100.0).round() as i64;
        serde_json::json!({
            "version": "0.1.0", "format": "omnivore",
            "project": {
                "id": "multi-ratchet", "name": "Multi Ratchet",
                "commitSha": "sha1", "branch": "main", "target": target
            },
            "coverage": {
                "lineRate": rate, "branchRate": rate,
                "linesCovered": cov, "linesTotal": 100,
                "branchesCovered": cov, "branchesTotal": 100
            },
            "files": []
        })
        .to_string()
    };

    let post_report = |db: Database, body: String| async move {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/ingest/coverage")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let (status, bytes) = send(db, req).await;
        assert_eq!(status, 201);
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    };

    // Bootstrap project and enable ratchet with auto-floors.
    post_report(db.clone(), make_report("JVM_UNIT", 0.50)).await;
    db.update_project_ratchet("multi-ratchet", true, None, None)
        .await
        .unwrap();

    // Unit tests at 90% set the JVM_UNIT floor to 90%.
    let res1 = post_report(db.clone(), make_report("JVM_UNIT", 0.90)).await;
    assert!(res1.get("warnings").is_none());

    // First instrumented upload at 35% establishes its own floor without violating JVM_UNIT's 90%.
    let res2 = post_report(db.clone(), make_report("ANDROID_INSTRUMENTED", 0.35)).await;
    assert!(
        res2.get("warnings").is_none(),
        "ANDROID_INSTRUMENTED should not inherit JVM_UNIT's 90% floor: {res2}"
    );

    // Dropping ANDROID_INSTRUMENTED below its own 35% floor triggers a warning.
    let res3 = post_report(db.clone(), make_report("ANDROID_INSTRUMENTED", 0.20)).await;
    let warnings3 = res3["warnings"].as_array().expect("expected warning");
    assert!(
        warnings3
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("35.0%"))
    );

    // Dropping JVM_UNIT below its own 90% floor triggers a warning.
    let res4 = post_report(db.clone(), make_report("JVM_UNIT", 0.80)).await;
    let warnings4 = res4["warnings"].as_array().expect("expected warning");
    assert!(
        warnings4
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("90.0%"))
    );
}

/// File coverage pages honor `?target=&source=` so clicking a file under a
/// specific target section displays that target's line hits rather than the
/// alphabetically first series.
#[tokio::test]
async fn file_coverage_selects_requested_series() {
    let db = test_db().await;

    let report_for = |target: &str, hit: i64, rate: f64| {
        serde_json::json!({
            "version": "0.1.0", "format": "omnivore",
            "project": {
                "id": "series-file", "name": "Series File",
                "commitSha": "abc1234", "branch": "main", "target": target
            },
            "coverage": {
                "lineRate": rate, "branchRate": 0.0,
                "linesCovered": hit, "linesTotal": 1,
                "branchesCovered": 0, "branchesTotal": 0
            },
            "files": [{
                "path": "src/Shared.kt",
                "lineRate": rate, "branchRate": 0.0,
                "lines": [{ "lineNumber": 1, "hitCount": hit }]
            }]
        })
        .to_string()
    };

    assert_eq!(
        ingest(&db, report_for("ANDROID_INSTRUMENTED", 0, 0.0)).await,
        201
    );
    assert_eq!(ingest(&db, report_for("JVM_UNIT", 1, 1.0)).await, 201);

    // Without a linked repository or embedded source, no HTMX source fetch or
    // infinite loading shimmer is emitted.
    let (status, html_no_repo) = get_text(
        &db,
        "/projects/series-file/files/src/Shared.kt?target=JVM_UNIT&source=omnivore-agent",
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        html_no_repo.contains("100.0%"),
        "expected 100.0% for JVM_UNIT"
    );
    assert!(!html_no_repo.contains("hx-get="));
    assert!(!html_no_repo.contains("source-placeholder"));

    // Once a GitHub repository is linked, HTMX source fetch is enabled and preserves series query.
    db.set_project_repository("series-file", Some("acme/series-file"), None)
        .await
        .unwrap();

    let (status, html_unit) = get_text(
        &db,
        "/projects/series-file/files/src/Shared.kt?target=JVM_UNIT&source=omnivore-agent",
    )
    .await;
    assert_eq!(status, 200);
    assert!(html_unit.contains("100.0%"), "expected 100.0% for JVM_UNIT");
    assert!(
        html_unit.contains("?target=JVM_UNIT&amp;source=omnivore-agent")
            || html_unit.contains("?target=JVM_UNIT&source=omnivore-agent"),
        "expected HTMX source fetch URL to preserve series query"
    );

    let (status, html_inst) = get_text(
        &db,
        "/projects/series-file/files/src/Shared.kt?target=ANDROID_INSTRUMENTED&source=omnivore-agent",
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        html_inst.contains("0.0%"),
        "expected 0.0% for ANDROID_INSTRUMENTED"
    );
}

/// Project settings UI form can configure, validate, and clear `github_repo`
/// and `source_root`.
#[tokio::test]
async fn project_repository_settings_form_updates_and_clears_fields() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("repo-ui", "Repo UI", "A.kt")).await,
        201
    );

    // Valid update
    let req = Request::builder()
        .method("POST")
        .uri("/projects/repo-ui/repository")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(
            "github_repo=acme%2Fservice&source_root=%2Fpackages%2Fapi%2F",
        ))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert!(status.is_redirection());

    let proj = db.get_project("repo-ui").await.unwrap().unwrap();
    assert_eq!(proj.github_repo.as_deref(), Some("acme/service"));
    assert_eq!(proj.source_root.as_deref(), Some("packages/api"));

    // Invalid slug is rejected
    let bad_req = Request::builder()
        .method("POST")
        .uri("/projects/repo-ui/repository")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("github_repo=bad+slug&source_root="))
        .unwrap();
    let (status, _) = send(db.clone(), bad_req).await;
    assert_eq!(status, 400);

    // Clearing fields resets them to None
    let clear_req = Request::builder()
        .method("POST")
        .uri("/projects/repo-ui/repository")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("github_repo=&source_root="))
        .unwrap();
    let (status, _) = send(db.clone(), clear_req).await;
    assert!(status.is_redirection());

    let proj = db.get_project("repo-ui").await.unwrap().unwrap();
    assert_eq!(proj.github_repo, None);
    assert_eq!(proj.source_root, None);
}

/// Cobertura XML is auto-detected, supports explicit `?format=cobertura` and
/// custom `?target=` flags, and parses both line and branch coverage.
#[tokio::test]
async fn ingest_cobertura_auto_detected_and_custom_target() {
    let db = test_db().await;
    let xml = r#"<?xml version="1.0" ?>
<coverage line-rate="0.75" branch-rate="0.5" branches-covered="1" branches-valid="2">
  <packages>
    <package name="svc">
      <classes>
        <class name="handler.py" filename="src/handler.py">
          <lines>
            <line number="1" hits="2"/>
            <line number="2" hits="1" branch="true" condition-coverage="50% (1/2)"/>
            <line number="3" hits="1"/>
            <line number="4" hits="0"/>
          </lines>
        </class>
      </classes>
    </package>
  </packages>
</coverage>"#;

    // Auto-detect without ?format=
    let req = Request::builder()
        .method("POST")
        .uri(
            "/api/v1/ingest/coverage?project_id=py-cobertura&project_name=Py+Cobertura&branch=main",
        )
        .body(Body::from(xml))
        .unwrap();
    let (status, bytes) = send(db.clone(), req).await;
    assert_eq!(status, 201);
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["format"], "Cobertura");
    assert!((body["line_rate"].as_f64().unwrap() - 0.75).abs() < 1e-6);
    assert!((body["branch_rate"].as_f64().unwrap() - 0.5).abs() < 1e-6);

    // Explicit format + custom target flag
    let req2 = Request::builder()
        .method("POST")
        .uri("/api/v1/ingest/coverage?format=cobertura&project_id=py-cobertura&target=integration")
        .body(Body::from(xml))
        .unwrap();
    let (status, _) = send(db.clone(), req2).await;
    assert_eq!(status, 201);

    let series = db.get_series_for_project("py-cobertura").await.unwrap();
    assert_eq!(
        series,
        vec![
            ("COBERTURA".to_string(), "cobertura".to_string()),
            ("integration".to_string(), "cobertura".to_string()),
        ]
    );
}

/// Dashboard pages serve all frontend JS from `/static/vendor/` with no
/// external CDN dependencies, and the CSP header reflects `script-src 'self'`.
#[tokio::test]
async fn pages_use_self_hosted_vendor_assets_without_external_cdns() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("offline-app", "Offline", "A.kt")).await,
        201
    );

    let (status, home_html) = get_text(&db, "/").await;
    assert_eq!(status, 200);
    assert!(home_html.contains("/static/theme-init.js"));
    assert!(home_html.contains("/static/app.js"));
    assert!(home_html.contains("/static/projects.js"));
    assert!(!home_html.contains("/static/vendor/htmx.min.js"));
    assert!(!home_html.contains("unpkg.com"));
    assert!(!home_html.contains("cdn.jsdelivr.net"));

    // Single snapshot has no trend chart yet -> skips 205 KB chart.umd.min.js.
    let (status, single_detail_html) = get_text(&db, "/projects/offline-app").await;
    assert_eq!(status, 200);
    assert!(single_detail_html.contains("/static/project_detail.js"));
    assert!(!single_detail_html.contains("/static/vendor/chart.umd.min.js"));

    // Once a second snapshot exists, the trend chart renders with vendored chart.umd.min.js.
    assert_eq!(
        ingest(&db, report_with("offline-app", "Offline", "A.kt")).await,
        201
    );
    let (status, detail_html) = get_text(&db, "/projects/offline-app").await;
    assert_eq!(status, 200);
    assert!(detail_html.contains("/static/vendor/chart.umd.min.js"));
    assert!(detail_html.contains("/static/project_detail.js"));
    assert!(!detail_html.contains("cdn.jsdelivr.net"));

    db.set_project_repository("offline-app", Some("acme/offline-app"), None)
        .await
        .unwrap();
    let (status, file_html) = get_text(&db, "/projects/offline-app/files/A.kt").await;
    assert_eq!(status, 200);
    assert!(file_html.contains("/static/vendor/htmx.min.js"));
    assert!(file_html.contains("/static/file_coverage.js"));

    // Verify vendored JS assets are served by the router with strict `script-src 'self'`.
    let app = omnivore_server::build_router(db.clone());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/static/vendor/htmx.min.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        csp.contains("script-src 'self';"),
        "CSP must enforce strict script-src 'self': {csp}"
    );
    assert!(
        !csp.contains("script-src 'self' 'unsafe-inline'"),
        "CSP must not allow unsafe-inline scripts: {csp}"
    );
    assert!(
        !csp.contains("unpkg.com"),
        "CSP should not allow external CDNs: {csp}"
    );
    assert!(
        !csp.contains("jsdelivr.net"),
        "CSP should not allow external CDNs: {csp}"
    );

    // Periodic space reclamation runs cleanly on the SQLite pool.
    db.reclaim_space().await.unwrap();
}

/// Ingest returns `gate_passed: true` when floors hold and `gate_passed: false`
/// when a ratchet floor is violated.
#[tokio::test]
async fn ingest_returns_gate_passed_false_on_ratchet_violation() {
    let db = test_db().await;

    let make = |rate: f64| {
        let cov = (rate * 100.0).round() as i64;
        serde_json::json!({
            "version": "0.1.0", "format": "omnivore",
            "project": {
                "id": "gated-app", "name": "Gated App",
                "commitSha": "deadbeef", "branch": "main", "target": "JVM_UNIT"
            },
            "coverage": {
                "lineRate": rate, "branchRate": rate,
                "linesCovered": cov, "linesTotal": 100,
                "branchesCovered": cov, "branchesTotal": 100
            },
            "files": []
        })
        .to_string()
    };

    let post = |db: Database, body: String| async move {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/ingest/coverage")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let (status, bytes) = send(db, req).await;
        assert_eq!(status, 201);
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
    };

    let r1 = post(db.clone(), make(0.85)).await;
    assert_eq!(r1["gate_passed"], true);

    db.update_project_ratchet("gated-app", true, Some(0.85), Some(0.85))
        .await
        .unwrap();

    let r2 = post(db.clone(), make(0.70)).await;
    assert_eq!(r2["gate_passed"], false);
    assert!(!r2["warnings"].as_array().unwrap().is_empty());
}

/// Project thresholds form persists and clears the PR patch coverage gate threshold.
#[tokio::test]
async fn project_thresholds_form_persists_patch_threshold() {
    let db = test_db().await;
    assert_eq!(
        ingest(&db, report_with("patch-cfg", "Patch Cfg", "A.kt")).await,
        201
    );

    let req = Request::builder()
        .method("POST")
        .uri("/projects/patch-cfg/thresholds")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(
            "line_threshold=85&branch_threshold=75&line_warn_threshold=60&branch_warn_threshold=50&patch_threshold=80",
        ))
        .unwrap();
    let (status, _) = send(db.clone(), req).await;
    assert!(status.is_redirection());

    let proj = db.get_project("patch-cfg").await.unwrap().unwrap();
    assert!((proj.patch_threshold.unwrap() - 0.80).abs() < 1e-6);

    // Clearing patch_threshold disables patch gating
    let clear = Request::builder()
        .method("POST")
        .uri("/projects/patch-cfg/thresholds")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(
            "line_threshold=&branch_threshold=&line_warn_threshold=&branch_warn_threshold=&patch_threshold=",
        ))
        .unwrap();
    let (status, _) = send(db.clone(), clear).await;
    assert!(status.is_redirection());
    assert_eq!(
        db.get_project("patch-cfg")
            .await
            .unwrap()
            .unwrap()
            .patch_threshold,
        None
    );
}

/// Project detail page renders a branch switcher when multiple branches exist
/// and filters displayed coverage when `?branch=` is specified.
#[tokio::test]
async fn project_detail_branch_filter_isolates_selected_branch() {
    let db = test_db().await;

    let report_on = |branch: &str, rate: f64| {
        let cov = (rate * 100.0).round() as i64;
        serde_json::json!({
            "version": "0.1.0", "format": "omnivore",
            "project": {
                "id": "branch-app", "name": "Branch App",
                "commitSha": "abc1234", "branch": branch, "target": "JVM_UNIT"
            },
            "coverage": {
                "lineRate": rate, "branchRate": rate,
                "linesCovered": cov, "linesTotal": 100,
                "branchesCovered": cov, "branchesTotal": 100
            },
            "files": []
        })
        .to_string()
    };

    assert_eq!(ingest(&db, report_on("main", 0.91)).await, 201);
    assert_eq!(ingest(&db, report_on("feature/exp", 0.27)).await, 201);

    let (status, all_html) = get_text(&db, "/projects/branch-app").await;
    assert_eq!(status, 200);
    assert!(all_html.contains("id=\"branchFilter\""));
    assert!(all_html.contains("feature/exp"));

    let (status, main_html) = get_text(&db, "/projects/branch-app?branch=main").await;
    assert_eq!(status, 200);
    assert!(
        main_html.contains("91.0%"),
        "expected main branch coverage 91.0%"
    );
    assert!(
        !main_html.contains("27.0%"),
        "feature branch coverage should be filtered out"
    );

    let (status, feat_html) = get_text(&db, "/projects/branch-app?branch=feature/exp").await;
    assert_eq!(status, 200);
    assert!(
        feat_html.contains("27.0%"),
        "expected feature branch coverage 27.0%"
    );
    assert!(
        !feat_html.contains("91.0%"),
        "main branch coverage should be filtered out"
    );
}
