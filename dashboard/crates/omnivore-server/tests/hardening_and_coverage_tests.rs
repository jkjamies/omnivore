//! End-to-end security hardening, edge-case, UI, MCP, CLI, and route coverage
//! integration tests for `omnivore-server`.
//!
//! All tests run on isolated in-memory SQLite databases and NEVER mutate
//! process-wide environment variables so parallel execution is 100% deterministic.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use omnivore_core::storage::Database;
use omnivore_server::cli::{parse_args, split_file_and_target, validate_upload_transport};
use serde_json::{Value, json};
use std::path::PathBuf;
use tower::ServiceExt;

async fn setup() -> (axum::Router, Database) {
    let db = Database::new("sqlite::memory:").await.unwrap();
    let app = omnivore_server::build_router(db.clone());
    (app, db)
}

async fn body_text(resp: axum::response::Response) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn body_json(resp: axum::response::Response) -> Value {
    let text = body_text(resp).await;
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("Invalid JSON ({e}): {text}"))
}

fn omnivore_payload(
    id: &str,
    name: &str,
    target: &str,
    sha: Option<&str>,
    line_rate: f64,
    branch_rate: f64,
    files: Value,
) -> String {
    json!({
        "format": "omnivore",
        "version": "1",
        "project": {
            "id": id,
            "name": name,
            "commitSha": sha,
            "branch": "main",
            "target": target,
            "source": "kover"
        },
        "coverage": {
            "lineRate": line_rate,
            "branchRate": branch_rate,
            "linesCovered": 60,
            "linesTotal": 100,
            "branchesCovered": 6,
            "branchesTotal": 10
        },
        "files": files
    })
    .to_string()
}

#[tokio::test]
async fn create_project_validates_id_name_thresholds_and_conflict() {
    let (app, _) = setup().await;

    let bad_bodies = [
        json!({ "id": "", "name": "Empty ID" }),
        json!({ "id": "   ", "name": "Blank ID" }),
        json!({ "id": ".", "name": "Dot ID" }),
        json!({ "id": "..", "name": "DotDot ID" }),
        json!({ "id": "a/b", "name": "Slash ID" }),
        json!({ "id": "a\\b", "name": "Backslash ID" }),
        json!({ "id": "bad\nid", "name": "Control ID" }),
        json!({ "id": "a".repeat(129), "name": "Long ID" }),
        json!({ "id": "valid-1", "name": "   " }),
        json!({ "id": "valid-2", "name": "x".repeat(257) }),
        json!({ "id": "valid-3", "name": "Bad\x00Name" }),
        json!({ "id": "valid-4", "name": "Bad Threshold", "line_threshold": 1.5 }),
        json!({ "id": "valid-5", "name": "Neg Threshold", "branch_threshold": -0.1 }),
        json!({ "id": "valid-6", "name": "Bad Repo", "github_repo": "../escape" }),
    ];

    for payload in bad_bodies {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/projects")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for payload {payload}"
        );
    }

    // Valid project trims blank github_repo to None and strips leading/trailing slashes on source_root.
    let ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "  clean-app  ",
                        "name": "  Clean App  ",
                        "github_repo": "   ",
                        "source_root": "/packages/api/",
                        "line_threshold": 0.75,
                        "branch_threshold": 0.50
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::CREATED);
    let created = body_json(ok).await;
    assert_eq!(created["id"], "clean-app");
    assert_eq!(created["name"], "Clean App");
    assert!(created.get("github_repo").is_none());
    assert_eq!(created["source_root"], "packages/api");

    // Duplicate returns 409 Conflict.
    let dup = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "id": "clean-app", "name": "Dup" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn ingest_rejects_malformed_project_id_and_name_before_autocreate() {
    let (app, db) = setup().await;

    let lcov_body = "SF:src/lib.rs\nDA:1,1\nend_of_record\n";
    for bad_id in ["..", ".", "a%2Fb", "..%2Fsettings", "%20%20%20"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/v1/ingest/coverage?format=lcov&project_id={bad_id}&project_name=Test"
                    ))
                    .body(Body::from(lcov_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "ingest must reject malformed project_id={bad_id}"
        );
    }

    // Omnivore JSON with embedded path-traversal project.id or blank project.name is also rejected.
    let evil_json = omnivore_payload("../pwn", "Evil", "JVM_UNIT", None, 0.8, 0.8, json!([]));
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(evil_json))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let blank_name = omnivore_payload("good-id", "   ", "JVM_UNIT", None, 0.8, 0.8, json!([]));
    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(blank_name))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::BAD_REQUEST);

    let trailing_ctrl_name =
        omnivore_payload("good-id", "Demo\r\n", "JVM_UNIT", None, 0.8, 0.8, json!([]));
    let resp3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(trailing_ctrl_name))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::BAD_REQUEST);

    assert!(
        db.list_projects().await.unwrap().is_empty(),
        "rejected ingests must not autocreate projects"
    );
}

#[tokio::test]
async fn settings_forms_reject_non_finite_floats_and_mask_webhook_urls_in_html() {
    let (app, db) = setup().await;

    // Submit NaN / Inf / negative retention to global settings form.
    let save = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/settings")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "default_line_threshold=NaN&default_branch_threshold=inf&default_line_warn_threshold=-inf&default_branch_warn_threshold=nan&retention_full=-5&retention_summary=-10",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save.status(), StatusCode::BAD_REQUEST);

    let gs = db.get_global_settings().await.unwrap();
    assert!(gs.default_line_threshold.is_finite());
    assert_eq!(gs.default_line_threshold, 0.8);
    assert_eq!(gs.default_branch_threshold, 0.8);
    assert_eq!(gs.default_line_warn_threshold, 0.5);
    assert_eq!(gs.default_branch_warn_threshold, 0.5);
    assert_eq!(gs.retention_full, 30);
    assert_eq!(gs.retention_summary, 60);

    // Create project and submit NaN to thresholds + ratchet forms (rejected with 400).
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "id": "sec-proj", "name": "Sec Proj" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let bad_thr = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/projects/sec-proj/thresholds")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("line_threshold=NaN&patch_threshold=Infinity"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_thr.status(), StatusCode::BAD_REQUEST);
    let bad_ratchet = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/projects/sec-proj/ratchet")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "ratchet_enabled=on&ratchet_line_floor=NaN&ratchet_branch_floor=-Infinity",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_ratchet.status(), StatusCode::BAD_REQUEST);
    let proj = db.get_project("sec-proj").await.unwrap().unwrap();
    assert!(proj.line_threshold.is_none());
    assert!(proj.patch_threshold.is_none());
    assert!(proj.ratchet_line_floor.is_none());
    assert!(proj.ratchet_branch_floor.is_none());

    // Create global multi-segment Slack webhook and project single-segment webhook.
    db.create_webhook(
        None,
        "Global Slack",
        "https://hooks.slack.com/services/T1/B2/SUPER_SECRET_SLACK_TOKEN",
        "slack",
        None,
        "gate_failed",
    )
    .await
    .unwrap();
    db.create_webhook(
        Some("sec-proj"),
        "Single Segment Relay",
        "https://webhook.site/SECRET_SINGLE_SEG_TOKEN",
        "generic",
        None,
        "gate_failed",
    )
    .await
    .unwrap();

    let global_html = body_text(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(!global_html.contains("SUPER_SECRET_SLACK_TOKEN"));
    assert!(global_html.contains("https://hooks.slack.com/services/••••"));

    let proj_html = body_text(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/projects/sec-proj/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(!proj_html.contains("SECRET_SINGLE_SEG_TOKEN"));
    assert!(proj_html.contains("https://webhook.site/••••"));
}

#[tokio::test]
async fn templates_percent_encode_special_project_ids_and_file_paths() {
    let (app, db) = setup().await;

    let special_id = "team#1 100%";
    let encoded_id = "team%231%20100%25";
    let special_file = "src/dir #2/file?v=1.rs";
    let encoded_file = "src/dir%20%232/file%3Fv%3D1.rs";

    let payload = omnivore_payload(
        special_id,
        "Special Team",
        "JVM_UNIT",
        Some("1234567890"),
        0.5,
        0.5,
        json!([{
            "path": special_file,
            "lineRate": 0.5,
            "branchRate": 0.5,
            "lines": [
                { "lineNumber": 1, "hitCount": 1 },
                { "lineNumber": 2, "hitCount": 0 }
            ]
        }]),
    );
    let ing = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ing.status(), StatusCode::CREATED);

    let home = body_text(
        app.clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert!(home.contains(&format!("/projects/{encoded_id}")));
    assert!(!home.contains(&format!("href=\"/projects/{special_id}\"")));

    let detail = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/projects/{encoded_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_html = body_text(detail).await;
    assert!(detail_html.contains(&format!("/projects/{encoded_id}/settings")));
    assert!(detail_html.contains(&format!("/projects/{encoded_id}/files/{encoded_file}")));

    let settings = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/projects/{encoded_id}/settings"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(settings.status(), StatusCode::OK);
    let settings_html = body_text(settings).await;
    assert!(settings_html.contains(&format!("/badge/{encoded_id}")));
    assert!(settings_html.contains(&format!("action=\"/projects/{encoded_id}/thresholds\"")));

    db.set_project_repository(special_id, Some("acme/special"), None)
        .await
        .unwrap();

    let file_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/projects/{encoded_id}/files/{encoded_file}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(file_resp.status(), StatusCode::OK);
    let file_html = body_text(file_resp).await;
    assert!(
        file_html.contains(&format!(
            "hx-get=\"/api/v1/source/{encoded_id}/files/{encoded_file}?"
        )),
        "HTMX source URL must percent-encode project_id and file_path"
    );
}

#[tokio::test]
async fn project_detail_and_file_coverage_use_branch_thresholds_and_unicode_sha() {
    let (app, db) = setup().await;

    db.update_project_thresholds(
        "thresh-app",
        Some(0.90),
        Some(0.50),
        Some(0.85),
        Some(0.30),
        None,
    )
    .await
    .unwrap();

    let create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "thresh-app",
                        "name": "Thresh App",
                        "line_threshold": 0.90,
                        "line_warn_threshold": 0.85,
                        "branch_threshold": 0.50,
                        "branch_warn_threshold": 0.30
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::CREATED);

    let payload = omnivore_payload(
        "thresh-app",
        "Thresh App",
        "JVM_UNIT",
        Some("αβγδεζηθικ"), // multi-byte UTF-8 commit SHA
        0.60,               // red under line_warn_threshold=0.85
        0.60,               // green under branch_threshold=0.50
        json!([{
            "path": "src/main.rs",
            "lineRate": 0.60,
            "branchRate": 0.60,
            "lines": [
                { "lineNumber": 1, "hitCount": 1 },
                { "lineNumber": 2, "hitCount": 0 }
            ]
        }]),
    );
    let ing = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ing.status(), StatusCode::CREATED);

    let detail = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/thresh-app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);
    let detail_html = body_text(detail).await;
    assert!(detail_html.contains("αβγδεζη"));
    assert!(detail_html.contains("color:var(--red)\">60.0%"));
    assert!(detail_html.contains("color:var(--green)\">60.0%"));

    let file_page = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/thresh-app/files/src/main.rs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(file_page.status(), StatusCode::OK);
    let file_html = body_text(file_page).await;
    assert!(file_html.contains("color:var(--red)\">60.0%"));
    assert!(file_html.contains("color:var(--green)\">60.0%"));
}

#[tokio::test]
async fn badge_embed_and_export_enforce_csp_thresholds_and_unicode_sha() {
    let (app, _) = setup().await;

    // Create project with low line_threshold (0.60) and high branch_threshold (0.90).
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "id": "viz-app",
                        "name": "Viz App",
                        "line_threshold": 0.60,
                        "line_warn_threshold": 0.40,
                        "branch_threshold": 0.90,
                        "branch_warn_threshold": 0.70
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    // Empty embed renders "No data" with CSP + nosniff.
    let empty_embed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/embed/viz-app/trend")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_embed.status(), StatusCode::OK);
    assert_eq!(
        empty_embed
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert!(body_text(empty_embed).await.contains("No data"));

    // Ingest one snapshot with emoji SHA and line_rate=0.65 (passing), branch_rate=0.50 (failing).
    let p1 = omnivore_payload(
        "viz-app",
        "Viz App",
        "JVM_UNIT",
        Some("🚀🔥✅🎯🛡️⚡💎🎉"),
        0.65,
        0.50,
        json!([]),
    );
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(p1))
                .unwrap(),
        )
        .await
        .unwrap();

    // Line badge: green (#2ecc71) + CSP + nosniff.
    let line_badge = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/badge/viz-app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(line_badge.status(), StatusCode::OK);
    assert_eq!(
        line_badge
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        "default-src 'none'; style-src 'unsafe-inline'; sandbox"
    );
    assert_eq!(
        line_badge
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    let line_svg = body_text(line_badge).await;
    assert!(line_svg.contains("65.0%"));
    assert!(line_svg.contains("#2ecc71"));

    // Branch badge: red (#e74c3c).
    let branch_badge = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/badge/viz-app?metric=branch")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let branch_svg = body_text(branch_badge).await;
    assert!(branch_svg.contains("branch coverage"));
    assert!(branch_svg.contains("50.0%"));
    assert!(branch_svg.contains("#e74c3c"));

    // Dark-theme single-point branch embed renders cleanly with no NaN.
    let dark_embed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/embed/viz-app/trend?theme=dark&metric=branch")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let dark_svg = body_text(dark_embed).await;
    assert!(dark_svg.contains("#1a1d27"));
    assert!(dark_svg.contains("Branch Coverage"));
    assert!(dark_svg.contains("1 point"));
    assert!(!dark_svg.contains("1 points"));
    assert!(!dark_svg.contains("NaN"));

    // Export honors project line_threshold=0.60 -> status "Passing", handles emoji SHA.
    let export_json_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/viz-app/export/report?format=json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_json_resp.status(), StatusCode::OK);
    let export_json = body_json(export_json_resp).await;
    assert_eq!(export_json["overview"]["status"], "Passing");

    let export_md_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/viz-app/export/report?format=md")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_md_resp.status(), StatusCode::OK);
    let export_md = body_text(export_md_resp).await;
    assert!(export_md.contains("**Status:** Passing"));

    // Second series makes unfiltered badge return "unknown", while ?target= selects it.
    let p2 = omnivore_payload(
        "viz-app",
        "Viz App",
        "ANDROID_INSTRUMENTED",
        None,
        0.95,
        0.95,
        json!([]),
    );
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(p2))
                .unwrap(),
        )
        .await
        .unwrap();

    let ambig_svg = body_text(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/badge/viz-app")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(ambig_svg.contains("unknown"));

    let scoped_svg = body_text(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/badge/viz-app?target=ANDROID_INSTRUMENTED")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert!(scoped_svg.contains("95.0%"));
}

#[tokio::test]
async fn mcp_protocol_edge_cases_origin_rebinding_batches_and_truncation() {
    let (app, _) = setup().await;

    // GET /mcp -> 405 with Allow: POST
    let get_mcp = app
        .clone()
        .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(get_mcp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(get_mcp.headers().get(header::ALLOW).unwrap(), "POST");

    // Oversized body (> 64 KiB) -> 413
    let big_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(" ".repeat(70 * 1024)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Malformed JSON -> 400 with -32700
    let bad_json = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(bad_json).await["error"]["code"], -32700);

    // Empty batch and >20 batch -> 400 with -32600
    for batch in [
        json!([]),
        Value::Array(vec![json!({"jsonrpc":"2.0","id":1,"method":"ping"}); 21]),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from(batch.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(resp).await["error"]["code"], -32600);
    }

    // Notification-only batch -> 202 Accepted
    let notif = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }])
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(notif.status(), StatusCode::ACCEPTED);

    // Mixed batch: ping + notification + unknown method + invalid tool + null id
    let mixed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!([
                        { "jsonrpc": "2.0", "id": 1, "method": "ping" },
                        { "jsonrpc": "2.0", "method": "notifications/initialized" },
                        { "jsonrpc": "2.0", "id": 2, "method": "no/such/method" },
                        { "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "bogus" } },
                        { "jsonrpc": "2.0", "id": null, "method": "ping" }
                    ])
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mixed.status(), StatusCode::OK);
    let arr = body_json(mixed).await;
    let items = arr.as_array().unwrap();
    assert_eq!(items.len(), 4, "notification produces no response");
    assert_eq!(items[0]["id"], 1);
    assert_eq!(items[1]["error"]["code"], -32601);
    assert_eq!(items[2]["error"]["code"], -32602);
    assert_eq!(items[3]["error"]["code"], -32600);

    // Origin / Host DNS-rebinding & header-smuggling matrix
    let blocked_origins = [
        ("https://evil.example", "127.0.0.1:3000"),
        ("http://127.0.0.1:3000", "attacker.example"),
        ("http://127.0.0.1:3000", "attacker@127.0.0.1"),
        ("http://127.0.0.1:3000", "127.0.0.1/evil"),
    ];
    for (origin, host) in blocked_origins {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("origin", origin)
                    .header("host", host)
                    .body(Body::from(
                        json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for Origin={origin}, Host={host}"
        );
    }

    // Present non-UTF-8 Host header must fail closed (403) even with loopback Origin.
    let bad_utf8_host = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("origin", "http://127.0.0.1:3000")
                .header(
                    header::HOST,
                    axum::http::HeaderValue::from_bytes(b"evil\xff.example").unwrap(),
                )
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_utf8_host.status(), StatusCode::FORBIDDEN);

    for (origin, host) in [
        ("http://127.0.0.2:3000", "127.0.0.2:3000"),
        ("http://[::1]:3000", "[::1]:3000"),
        ("http://localhost.:3000", "localhost.:3000"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("origin", origin)
                    .header("host", host)
                    .body(Body::from(
                        json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "expected 200 for loopback Origin={origin}, Host={host}"
        );
    }

    // File with 600 uncovered lines -> truncated at 500; hotspots.md neutralizes `\|` pipes.
    let big_lines: Vec<Value> = (1..=600)
        .map(|n| json!({ "lineNumber": n, "hitCount": 0 }))
        .collect();
    let payload = omnivore_payload(
        "trunc-app",
        "Trunc App",
        "JVM_UNIT",
        None,
        0.0,
        0.0,
        json!([{
            "path": "src/big\\|file.rs",
            "lineRate": 0.0,
            "branchRate": 0.0,
            "lines": big_lines
        }]),
    );
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();

    let trunc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 9,
                        "method": "tools/call",
                        "params": {
                            "name": "get_file_uncovered_lines",
                            "arguments": { "project_id": "trunc-app", "path": "big\\|file.rs" }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let sc = &body_json(trunc_resp).await["result"]["structuredContent"];
    assert_eq!(sc["truncated"], true);
    assert_eq!(sc["lines_uncovered"], 600);
    assert_eq!(sc["uncovered_lines"].as_array().unwrap().len(), 500);

    let md_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects/trunc-app/hotspots.md")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(md_resp.status(), StatusCode::OK);
    let md = body_text(md_resp).await;
    assert!(md.contains("big/¦file.rs"));
    assert!(!md.contains("big/|file.rs"));
    assert!(!md.contains("big\\|file.rs"));
    assert_eq!(
        omnivore_core::validation::sanitize_markdown_cell("big\\|file.rs"),
        "big\\¦file.rs"
    );
}

#[test]
fn cli_arg_parsing_and_transport_validation_cover_edge_cases() {
    assert!(parse_args(["unknown"]).is_err());
    assert!(parse_args(["upload", "--unknown"]).is_err());
    assert!(parse_args(["upload", "--server"]).is_err());
    assert!(
        parse_args([
            "upload",
            "--server=https://x",
            "--project=p",
            "--file=a.xml",
            "--pr=0"
        ])
        .is_err()
    );
    assert!(
        parse_args([
            "upload",
            "--server=https://x",
            "--project=p",
            "--file=a.xml",
            "--fail-on-gate=true"
        ])
        .is_err()
    );
    assert!(parse_args(["upload", "--server=https://x", "--project=p"]).is_err());

    assert_eq!(
        split_file_and_target(r"C:\build\report.xml"),
        (PathBuf::from(r"C:\build\report.xml"), None)
    );
    assert_eq!(
        split_file_and_target("build/report.xml:JVM_UNIT"),
        (PathBuf::from("build/report.xml"), Some("JVM_UNIT".into()))
    );
    assert_eq!(
        split_file_and_target("build/report.xml:bad target"),
        (PathBuf::from("build/report.xml:bad target"), None)
    );

    assert!(validate_upload_transport("http://127.0.0.2:8080", true).is_ok());
    assert!(validate_upload_transport("http://[::1]:3000", true).is_ok());
    assert!(validate_upload_transport("http://localhost.:3000", true).is_ok());
    assert!(validate_upload_transport("http://10.0.0.1:3000", true).is_err());
    assert!(validate_upload_transport("ftp://example.com", false).is_err());
}

#[tokio::test]
async fn maintenance_sweep_and_health_endpoints_work_end_to_end() {
    let (app, db) = setup().await;
    omnivore_server::maintenance::sweep(&db).await;

    let api_health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_health.status(), StatusCode::OK);
    let h = body_json(api_health).await;
    assert_eq!(h["status"], "ok");

    let html_health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_health.status(), StatusCode::OK);
    assert!(body_text(html_health).await.contains("System Health"));
}
