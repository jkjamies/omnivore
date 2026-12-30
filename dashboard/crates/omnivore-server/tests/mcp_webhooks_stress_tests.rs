use axum::Router;
use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use http_body_util::BodyExt;
use omnivore_core::github::{PatchCoverage, PatchFileUncovered};
use omnivore_core::storage::Database;
use omnivore_core::webhooks::{CoverageAlertEvent, send_webhook, sign_hmac_sha256};
use omnivore_server::build_router;
use omnivore_server::cli::{UploadArgs, run_healthcheck, run_upload};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;
use tower::ServiceExt;

async fn setup_memory_app() -> (Router, Database) {
    let db = Database::new("sqlite::memory:").await.unwrap();
    let app = build_router(db.clone());
    (app, db)
}

async fn response_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn sample_lcov() -> String {
    "\
TN:
SF:src/auth/token.rs
DA:10,5
DA:11,5
DA:12,0
DA:13,0
DA:14,0
DA:20,1
DA:25,0
end_of_record
SF:src/api/handler.rs
DA:1,2
DA:2,2
DA:3,2
DA:4,0
end_of_record
"
    .to_string()
}

#[tokio::test]
async fn mcp_initialize_and_all_five_tools_work_end_to_end() {
    let (app, db) = setup_memory_app().await;

    // GET /mcp returns 405 Method Not Allowed per Streamable HTTP spec.
    let get_resp = app
        .clone()
        .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(get_resp.headers().get("allow").unwrap(), "POST");

    // Ingest sample lcov coverage.
    let ingest_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage?format=lcov&project_id=mcp-demo&project_name=MCP+Demo&branch=main&commit_sha=abc1234")
                .body(Body::from(sample_lcov()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ingest_resp.status(), StatusCode::CREATED);

    // Seed persisted PR patch coverage as produced by PR diff ingest.
    let patch = PatchCoverage {
        lines_covered: 3,
        lines_total: 6,
        line_rate: 0.5,
        uncovered_files: vec![PatchFileUncovered {
            path: "src/auth/token.rs".to_string(),
            uncovered_lines: vec![12, 13, 14],
            lines_covered: 2,
            lines_total: 5,
        }],
    };
    db.upsert_pr_patch_coverage(
        "mcp-demo",
        42,
        "DEFAULT",
        "lcov",
        Some("deadbeef"),
        Some("feat/auth"),
        &patch,
    )
    .await
    .unwrap();

    // 1. initialize
    let init_resp = app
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
                        "method": "initialize",
                        "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init_resp.status(), StatusCode::OK);
    let init_json = response_json(init_resp).await;
    assert_eq!(init_json["result"]["serverInfo"]["name"], "omnivore");

    // Notification returns 202 Accepted.
    let notif_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notif_resp.status(), StatusCode::ACCEPTED);

    // 2. tools/list lists all 5 read-only tools.
    let list_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let list_json = response_json(list_resp).await;
    let tools = list_json["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 5);
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == json!(true))
    );

    // 3. list_projects
    let projects_call = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": { "name": "list_projects", "arguments": {} }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let projects_json = response_json(projects_call).await;
    assert_eq!(projects_json["result"]["isError"], json!(false));
    assert_eq!(
        projects_json["result"]["structuredContent"]["projects"][0]["id"],
        "mcp-demo"
    );

    // 4. get_project_summary
    let summary_call = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "tools/call",
                        "params": { "name": "get_project_summary", "arguments": { "project_id": "mcp-demo" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let summary_json = response_json(summary_call).await;
    assert_eq!(summary_json["result"]["isError"], json!(false));
    assert_eq!(
        summary_json["result"]["structuredContent"]["latest"]["lines_total"],
        11
    );

    // 5. get_uncovered_hotspots
    let hotspots_call = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 5,
                        "method": "tools/call",
                        "params": { "name": "get_uncovered_hotspots", "arguments": { "project_id": "mcp-demo", "limit": 5 } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let hotspots_json = response_json(hotspots_call).await;
    let hotspots = hotspots_json["result"]["structuredContent"]["hotspots"]
        .as_array()
        .unwrap();
    assert_eq!(hotspots[0]["path"], "src/auth/token.rs");
    assert_eq!(hotspots[0]["lines_uncovered"], 4);

    // 6. get_file_uncovered_lines (suffix match + compact ranges)
    let file_call = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 6,
                        "method": "tools/call",
                        "params": { "name": "get_file_uncovered_lines", "arguments": { "project_id": "mcp-demo", "path": "token.rs" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let file_json = response_json(file_call).await;
    assert_eq!(file_json["result"]["isError"], json!(false));
    assert_eq!(
        file_json["result"]["structuredContent"]["uncovered_ranges"],
        json!(["12-14", "25"])
    );

    // 7. get_pr_patch_gaps
    let pr_call = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 7,
                        "method": "tools/call",
                        "params": { "name": "get_pr_patch_gaps", "arguments": { "project_id": "mcp-demo", "pr_number": 42 } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let pr_json = response_json(pr_call).await;
    assert_eq!(pr_json["result"]["isError"], json!(false));
    assert_eq!(
        pr_json["result"]["structuredContent"]["pull_requests"][0]["uncovered_files"][0]["uncovered_ranges"],
        json!(["12-14"])
    );

    // 8. Markdown hotspots endpoint for non-MCP scripts
    let md_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects/mcp-demo/hotspots.md")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(md_resp.status(), StatusCode::OK);
    let md_body = String::from_utf8(
        md_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(md_body.contains("src/auth/token.rs"));
    assert!(md_body.contains("12-14, 25"));
}

#[tokio::test]
async fn mcp_enforces_api_keys_and_project_scope() {
    let (app, db) = setup_memory_app().await;

    // Seed two projects before creating keys.
    for pid in ["proj-a", "proj-b"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/ingest/coverage?format=lcov&project_id={pid}"
                    ))
                    .body(Body::from(sample_lcov()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    let scoped_key = db
        .create_api_key("proj-a-only", Some("proj-a"))
        .await
        .unwrap();

    // Missing key is rejected once keys exist.
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Bearer token for proj-a lists only proj-a.
    let scoped_list = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", scoped_key.key))
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": { "name": "list_projects", "arguments": {} }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scoped_list.status(), StatusCode::OK);
    let scoped_json = response_json(scoped_list).await;
    let listed = scoped_json["result"]["structuredContent"]["projects"]
        .as_array()
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], "proj-a");

    // Querying proj-b with proj-a's key is blocked.
    let cross_proj = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", scoped_key.key))
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": { "name": "get_project_summary", "arguments": { "project_id": "proj-b" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let cross_json = response_json(cross_proj).await;
    assert_eq!(cross_json["result"]["isError"], json!(true));
}

#[tokio::test]
async fn webhooks_api_ssrf_and_signed_delivery() {
    let (app, db) = setup_memory_app().await;

    // API rejects private/loopback URLs by default (SSRF protection).
    let ssrf_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "Local SSRF",
                        "url": "http://127.0.0.1:9999/hook",
                        "format": "generic"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ssrf_resp.status(), StatusCode::BAD_REQUEST);

    // Valid HTTPS webhook succeeds and masks raw secret in responses.
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "Eng Slack",
                        "url": "https://hooks.slack.com/services/T00/B00/XXXX",
                        "format": "slack",
                        "events": "gate_failed,coverage_drop",
                        "secret": "top-secret-hmac"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created = response_json(create_resp).await;
    assert_eq!(created["has_secret"], json!(true));
    assert!(created.get("secret").is_none());
    let hook_id = created["id"].as_str().unwrap().to_string();

    // Delete webhook via API.
    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/webhooks/{hook_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    // Verify signed HTTP delivery against an ephemeral local receiver.
    type CapturedWebhooks = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;
    let received: CapturedWebhooks = Arc::new(Mutex::new(Vec::new()));
    let receiver_app = Router::new()
        .route(
            "/hook",
            post(
                |AxumState(store): AxumState<CapturedWebhooks>,
                 headers: HeaderMap,
                 body: axum::body::Bytes| async move {
                    let event = headers
                        .get("x-omnivore-event")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let sig = headers
                        .get("x-omnivore-signature-256")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    store.lock().await.push((event, sig, body.to_vec()));
                    StatusCode::OK
                },
            ),
        )
        .with_state(received.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, receiver_app).await;
    });

    let hook = db
        .create_webhook(
            None,
            "Local Test Hook",
            &format!("http://{addr}/hook"),
            "slack",
            Some("my-hmac-key"),
            "gate_failed",
        )
        .await
        .unwrap();

    let ev = CoverageAlertEvent {
        event: "gate_failed".to_string(),
        project_id: "demo".to_string(),
        project_name: "Demo".to_string(),
        target: "JVM_UNIT".to_string(),
        source: "kover".to_string(),
        branch: Some("main".to_string()),
        commit_sha: Some("1111111".to_string()),
        line_rate: 0.65,
        branch_rate: 0.50,
        previous_line_rate: Some(0.80),
        patch_line_rate: None,
        gate_passed: false,
        warnings: vec!["Line coverage 65.0% is below ratchet floor 80.0%".to_string()],
        dashboard_url: None,
    };

    let status = send_webhook(&hook, &ev, true).await.unwrap();
    assert_eq!(status, 200);

    let captures = received.lock().await;
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0].0, "gate_failed");
    assert_eq!(
        captures[0].1,
        sign_hmac_sha256("my-hmac-key", &captures[0].2)
    );
    let payload: Value = serde_json::from_slice(&captures[0].2).unwrap();
    assert!(payload["blocks"].is_array());
}

#[tokio::test]
async fn cli_upload_and_healthcheck_work_against_live_server() {
    let (app, db) = setup_memory_app().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Healthcheck subcommand succeeds.
    run_healthcheck(Some(format!("http://{addr}/api/v1/health")))
        .await
        .unwrap();

    let tmp_dir = std::env::temp_dir().join(format!("omnivore-cli-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let lcov_path = tmp_dir.join("coverage.lcov");
    std::fs::write(&lcov_path, sample_lcov()).unwrap();

    // First upload succeeds and passes gate.
    run_upload(UploadArgs {
        server: format!("http://{addr}"),
        project_id: "cli-demo".to_string(),
        project_name: Some("CLI Demo".to_string()),
        files: vec![(lcov_path.clone(), Some("UNIT".to_string()))],
        format: Some("lcov".to_string()),
        branch: Some("main".to_string()),
        commit_sha: Some("abc999".to_string()),
        fail_on_gate: true,
        ..Default::default()
    })
    .await
    .unwrap();

    // Set ratchet floor to 95% (above sample's ~54.5%) and verify --fail-on-gate errors.
    db.update_project_ratchet("cli-demo", true, Some(0.95), None)
        .await
        .unwrap();

    let res = run_upload(UploadArgs {
        server: format!("http://{addr}"),
        project_id: "cli-demo".to_string(),
        files: vec![(lcov_path.clone(), Some("UNIT".to_string()))],
        format: Some("lcov".to_string()),
        branch: Some("feature/low".to_string()),
        fail_on_gate: true,
        ..Default::default()
    })
    .await;
    assert!(
        res.is_err(),
        "expected --fail-on-gate to fail below ratchet floor"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn stress_large_corpus_and_concurrent_wal_ingests() {
    let tmp_dir = std::env::temp_dir().join(format!("omnivore-wal-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("stress.db");
    let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

    let db = Database::new(&db_url).await.unwrap();
    let app = build_router(db.clone());

    // 1. Large 250-file x 80-line (20,000 executable lines) lcov corpus.
    let mut big_lcov = String::with_capacity(256 * 1024);
    for f in 0..250 {
        big_lcov.push_str(&format!("SF:pkg/mod_{f:03}/service_{f:03}.rs\n"));
        for line in 1..=80 {
            let hits = if line <= (f % 80) { 1 } else { 0 };
            big_lcov.push_str(&format!("DA:{line},{hits}\n"));
        }
        big_lcov.push_str("end_of_record\n");
    }

    let big_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage?format=lcov&project_id=big-monorepo&branch=main")
                .body(Body::from(big_lcov))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(big_resp.status(), StatusCode::CREATED);
    let big_json = response_json(big_resp).await;
    assert!(big_json["line_rate"].as_f64().unwrap() > 0.4);

    // Query MCP hotspots against the 250-file corpus.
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
                        "params": { "name": "get_uncovered_hotspots", "arguments": { "project_id": "big-monorepo", "limit": 5 } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), StatusCode::OK);
    let mcp_json = response_json(mcp_resp).await;
    assert_eq!(
        mcp_json["result"]["structuredContent"]["hotspots"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    // 2. 20 concurrent CI ingest streams against the file-backed SQLite WAL DB
    //    across multiple formats (lcov, go, python, cobertura, jacoco).
    let mut set = tokio::task::JoinSet::new();
    for i in 0..20usize {
        let app_clone = app.clone();
        set.spawn(async move {
            let (fmt, body) = match i % 5 {
                0 => ("lcov", sample_lcov()),
                1 => (
                    "go",
                    "mode: set\ngithub.com/acme/svc/main.go:10.1,15.2 4 1\ngithub.com/acme/svc/main.go:16.1,20.2 3 0\n".to_string(),
                ),
                2 => (
                    "python",
                    json!({
                        "meta": { "version": "7.6.0" },
                        "files": {
                            "app/main.py": {
                                "executed_lines": [1, 2, 3],
                                "missing_lines": [4, 5],
                                "summary": { "covered_lines": 3, "num_statements": 5, "percent_covered": 60.0 }
                            }
                        },
                        "totals": { "covered_lines": 3, "num_statements": 5, "percent_covered": 60.0 }
                    })
                    .to_string(),
                ),
                3 => (
                    "cobertura",
                    r#"<coverage line-rate="0.5" branch-rate="0.0"><packages><package name="app"><classes><class name="Main" filename="src/main.py" line-rate="0.5" branch-rate="0.0"><lines><line number="1" hits="1"/><line number="2" hits="0"/></lines></class></classes></package></packages></coverage>"#.to_string(),
                ),
                _ => (
                    "jacoco",
                    r#"<report name="demo"><package name="com/acme"><sourcefile name="App.kt"><line nr="1" mi="0" ci="3" mb="0" cb="0"/><line nr="2" mi="2" ci="0" mb="0" cb="0"/></sourcefile></package></report>"#.to_string(),
                ),
            };
            let pid = format!("concurrent-{}", i % 4);
            let uri = format!(
                "/api/v1/ingest/coverage?format={fmt}&project_id={pid}&branch=main&commit_sha=sha{i:04}"
            );
            let resp = app_clone
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            resp.status()
        });
    }

    while let Some(res) = set.join_next().await {
        assert_eq!(res.unwrap(), StatusCode::CREATED);
    }

    let projects = db.list_projects().await.unwrap();
    assert!(projects.len() >= 5);

    db.close().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn adversarial_hardening_regressions() {
    let (app, db) = setup_memory_app().await;

    // 1. MCP Origin DNS-rebinding guard rejects mismatched Origin AND matching non-loopback attacker Origin/Host.
    let bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "localhost:3000")
                .header("origin", "https://evil.example")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    let rebind_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "attacker.example:3000")
                .header("origin", "http://attacker.example:3000")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rebind_origin.status(), StatusCode::FORBIDDEN);

    // 2. Invalid JSON returns JSON-RPC -32700 Parse error; id: null returns -32600.
    let parse_err = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from("{not-json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(parse_err.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response_json(parse_err).await["error"]["code"], -32700);

    let null_id = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(null_id.status(), StatusCode::OK);
    assert_eq!(response_json(null_id).await["error"]["code"], -32600);

    // 3. Batch JSON-RPC request works.
    let batch_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!([
                        { "jsonrpc": "2.0", "id": "a", "method": "ping" },
                        { "jsonrpc": "2.0", "method": "notifications/initialized" },
                        { "jsonrpc": "2.0", "id": "b", "method": "ping" }
                    ])
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(batch_resp.status(), StatusCode::OK);
    let batch_json = response_json(batch_resp).await;
    assert_eq!(batch_json.as_array().unwrap().len(), 2);

    // 4. Ambiguous suffix path in get_file_uncovered_lines returns an error listing matches.
    let multi_lib = "\
SF:crates/a/src/lib.rs
DA:1,0
end_of_record
SF:crates/b/src/lib.rs
DA:1,0
end_of_record
";
    let ing = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage?format=lcov&project_id=ambig")
                .body(Body::from(multi_lib))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ing.status(), StatusCode::CREATED);

    let ambig_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "tools/call",
                        "params": { "name": "get_file_uncovered_lines", "arguments": { "project_id": "ambig", "path": "lib.rs" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let ambig_json = response_json(ambig_resp).await;
    assert_eq!(ambig_json["result"]["isError"], json!(true));
    assert!(
        ambig_json["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("matches multiple files")
    );

    // 5. get_pr_patch_gaps defaults to ONLY the single latest PR, and filters target/source in SQL.
    let patch = PatchCoverage {
        lines_covered: 1,
        lines_total: 2,
        line_rate: 0.5,
        uncovered_files: vec![],
    };
    db.upsert_pr_patch_coverage("ambig", 10, "JVM_UNIT", "kover", None, None, &patch)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    db.upsert_pr_patch_coverage("ambig", 11, "JVM_UNIT", "kover", None, None, &patch)
        .await
        .unwrap();

    let latest_pr = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "tools/call",
                        "params": { "name": "get_pr_patch_gaps", "arguments": { "project_id": "ambig" } }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let latest_pr_json = response_json(latest_pr).await;
    let prs = latest_pr_json["result"]["structuredContent"]["pull_requests"]
        .as_array()
        .unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0]["pr_number"], 11);

    // 6. Webhook API masks secret URLs, rejects nonexistent project_id with 404,
    //    and send_webhook fails closed if has_secret is true with missing decrypted secret.
    let missing_proj = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "Missing Proj Hook",
                        "project_id": "does-not-exist",
                        "url": "https://hooks.slack.com/services/T00/B00/SECRET"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_proj.status(), StatusCode::NOT_FOUND);

    let created_wh = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "name": "Masked Slack",
                        "url": "https://hooks.slack.com/services/T00/B00/SUPERSECRET"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created_wh.status(), StatusCode::CREATED);
    let created_wh_json = response_json(created_wh).await;
    assert!(
        !created_wh_json["url"]
            .as_str()
            .unwrap()
            .contains("SUPERSECRET")
    );

    let unreadable_secret_hook = omnivore_core::model::webhook::Webhook {
        id: "h1".into(),
        project_id: None,
        name: "Signed".into(),
        url: "http://127.0.0.1:1/hook".into(),
        format: "generic".into(),
        secret: None,
        has_secret: true,
        events: "all".into(),
        enabled: true,
        created_at: chrono::Utc::now(),
    };
    let ev = CoverageAlertEvent {
        event: "test".into(),
        project_id: "p".into(),
        project_name: "P".into(),
        target: "T".into(),
        source: "S".into(),
        branch: None,
        commit_sha: None,
        line_rate: 1.0,
        branch_rate: 1.0,
        previous_line_rate: None,
        patch_line_rate: None,
        gate_passed: true,
        warnings: vec![],
        dashboard_url: None,
    };
    let err = send_webhook(&unreadable_secret_hook, &ev, true)
        .await
        .unwrap_err();
    assert!(err.contains("could not be decrypted"));

    // 7. Authorization: Bearer works on /api/v1/ingest/coverage as documented.
    let key = db.create_api_key("ci-bearer", None).await.unwrap();
    let bearer_ingest = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage?format=lcov&project_id=bearer-test")
                .header("authorization", format!("BEARER {}", key.key))
                .body(Body::from(sample_lcov()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bearer_ingest.status(), StatusCode::CREATED);

    // 8. CLI upload fails on HTTP 302 redirect and on non-JSON 200 reverse-proxy HTML page.
    let trap_app = Router::new()
        .route(
            "/redir/api/v1/ingest/coverage",
            post(|| async {
                (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "http://evil.example/steal")],
                )
            }),
        )
        .route(
            "/html/api/v1/ingest/coverage",
            post(|| async { (StatusCode::OK, "<html><body>Sign in</body></html>") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, trap_app).await;
    });

    let tmp = std::env::temp_dir().join(format!("omnivore-trap-{}.lcov", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, sample_lcov()).unwrap();

    let redir_err = run_upload(UploadArgs {
        server: format!("http://{addr}/redir"),
        project_id: "p".into(),
        files: vec![(tmp.clone(), None)],
        api_key: Some("secret".into()),
        ..Default::default()
    })
    .await;
    assert!(redir_err.is_err(), "CLI must refuse redirects");

    let html_err = run_upload(UploadArgs {
        server: format!("http://{addr}/html"),
        project_id: "p".into(),
        files: vec![(tmp.clone(), None)],
        fail_on_gate: true,
        ..Default::default()
    })
    .await;
    assert!(
        html_err.is_err(),
        "CLI must fail on non-JSON 200 proxy response"
    );

    let _ = std::fs::remove_file(&tmp);
}
