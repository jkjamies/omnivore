//! Wave 3 integration & security regression tests for `omnivore-server`.
//!
//! Covers comb file-tree stack safety, newline-dense source OOM caps, OAuth
//! enforcement on embedded source, monorepo `source_cache` isolation, OAuth/empty
//! header fail-closed write guards, Omnivore JSON metadata validation, multi-header
//! `X-Forwarded-For` handling, MCP PR patch gap truncation, webhook cap & form
//! validation, CLI uploader retries, and narrow embed title truncation.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use chrono::Utc;
use http_body_util::BodyExt;
use omnivore_core::github::{PatchCoverage, PatchFileUncovered};
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::project::CreateProject;
use omnivore_core::storage::Database;
use omnivore_server::routes::auth::{AuthPolicy, OAuthConfig};
use omnivore_server::routes::pages::build_file_tree;
use omnivore_server::routes::rate_limit::client_key_with_trust;
use omnivore_server::{build_router, build_router_with_policy};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use tower::ServiceExt;

async fn test_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

fn oauth_policy() -> AuthPolicy {
    AuthPolicy {
        oauth: Some(OAuthConfig {
            client_id: "test-client-id".into(),
            client_secret: "test-client-secret".into(),
        }),
        require_login_to_view: false,
        require_api_key: false,
        admin_users: vec!["alice".into()],
        github_org: None,
        allowed_users: vec![],
    }
}

fn unique_peer_req(mut req: Request<Body>) -> Request<Body> {
    static NEXT_IP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT_IP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ip = std::net::Ipv4Addr::new(
        127,
        ((n >> 16) & 0xff) as u8,
        ((n >> 8) & 0xff) as u8,
        (n & 0xff) as u8,
    );
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::from((ip, 44444))));
    req
}

#[tokio::test]
async fn deep_comb_file_tree_builds_and_renders_without_stack_overflow() {
    // A 1,500-file branching comb (`a/x`, `a/a/x`, `a/a/a/x`, ...) where every
    // directory has 1 subdir AND 1 leaf would defeat single-child collapsing and
    // stack-overflow a recursive builder or renderer.
    let mut files = Vec::with_capacity(1500);
    let mut prefix = String::new();
    for i in 0..1500 {
        prefix.push_str("a/");
        files.push(FileCoverage {
            path: format!("{prefix}f{i}.rs"),
            line_rate: 0.5,
            branch_rate: 0.0,
            lines: vec![
                LineCoverage {
                    line_number: 1,
                    hit_count: 1,
                },
                LineCoverage {
                    line_number: 2,
                    hit_count: 0,
                },
            ],
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        });
    }

    let tree = build_file_tree(&files, &HashMap::new());
    assert_eq!(tree.len(), 1);
    assert_eq!(tree[0].file_count, 1500);

    // Also render through the real HTTP route `GET /projects/{id}` on Tokio.
    let db = test_db().await;
    let snap = CoverageSnapshot {
        id: "comb-1".into(),
        project_id: "comb-proj".into(),
        commit_sha: Some("1234567".into()),
        branch: Some("main".into()),
        target: "llvm_cov".into(),
        source: "llvm-cov".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        lines_covered: 1500,
        lines_total: 3000,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1500,
        created_at: Utc::now(),
        files_json: Some(serde_json::to_string(&files).unwrap()),
    };
    db.ingest_snapshot(&snap, Some("Comb Project"))
        .await
        .unwrap();

    let app = build_router(db);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/projects/comb-proj")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("f0.rs"));
    assert!(html.contains("f1499.rs"));
}

#[tokio::test]
async fn file_source_caps_newline_dense_source_and_enforces_oauth_on_embedded_source() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "secret-src".into(),
        name: "Secret Source".into(),
        description: None,
        github_repo: Some("acme/private-repo".into()),
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    })
    .await
    .unwrap();

    // 120,000 newlines inside an embedded source_content (< 2 MiB) must be
    // capped at MAX_RENDERED_LINES (50,000) rows instead of OOMing.
    let huge_newlines = "\n".repeat(120_000);
    let files = vec![
        FileCoverage {
            path: "src/secret.rs".into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: 1,
            }],
            branches_covered: 0,
            branches_total: 0,
            source_content: Some("const TOP_SECRET: &str = \"classified\";".into()),
        },
        FileCoverage {
            path: "src/newlines.rs".into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: 1,
            }],
            branches_covered: 0,
            branches_total: 0,
            source_content: Some(huge_newlines),
        },
    ];
    let snap = CoverageSnapshot {
        id: "src-1".into(),
        project_id: "secret-src".into(),
        commit_sha: Some("abcdef1".into()),
        branch: Some("main".into()),
        target: "llvm_cov".into(),
        source: "llvm-cov".into(),
        line_rate: 1.0,
        branch_rate: 0.0,
        lines_covered: 2,
        lines_total: 2,
        branches_covered: 0,
        branches_total: 0,
        file_count: 2,
        created_at: Utc::now(),
        files_json: Some(serde_json::to_string(&files).unwrap()),
    };
    db.ingest_snapshot(&snap, Some("Secret Source"))
        .await
        .unwrap();

    // 1. Open router renders newline-dense file capped at 50,000 rows.
    let open_app = build_router(db.clone());
    let resp = open_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/secret-src/files/src/newlines.rs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let row_count = html.matches("<tr ").count();
    assert_eq!(row_count, 50_000, "must clamp rendered rows at 50,000");

    // 2. OAuth router: logged-in non-admin user with cached "none" repo permission
    //    MUST get 403 FORBIDDEN even though `source_content` is embedded!
    let bob_session = db
        .create_session("bob", "gho_bob_token", None)
        .await
        .unwrap();
    db.cache_permission("bob", "acme/private-repo", "none")
        .await
        .unwrap();

    let oauth_app = build_router_with_policy(db.clone(), oauth_policy());
    let forbidden = oauth_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/secret-src/files/src/secret.rs")
                .header(
                    header::COOKIE,
                    format!("omnivore_session={}", bob_session.id),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        forbidden.status(),
        StatusCode::FORBIDDEN,
        "embedded source_content must not bypass OAuth repo permission check"
    );

    // Same user once granted "read" permission receives the embedded source.
    db.cache_permission("bob", "acme/private-repo", "read")
        .await
        .unwrap();
    let allowed = oauth_app
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/secret-src/files/src/secret.rs")
                .header(
                    header::COOKIE,
                    format!("omnivore_session={}", bob_session.id),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    let body = String::from_utf8(
        allowed
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("TOP_SECRET"));
}

#[tokio::test]
async fn monorepo_source_cache_isolates_projects_by_source_root_with_nul_separator() {
    let db = test_db().await;
    for (id, root, file_path, marker) in [
        ("mono-a", "a", "b/c.rs", "FROM_ROOT_A_FILE_BC"),
        ("mono-ab", "a/b", "c.rs", "FROM_ROOT_AB_FILE_C"),
    ] {
        db.create_project(&CreateProject {
            id: id.into(),
            name: id.into(),
            description: None,
            github_repo: Some("acme/mono".into()),
            source_root: Some(root.into()),
            line_threshold: None,
            branch_threshold: None,
            line_warn_threshold: None,
            branch_warn_threshold: None,
        })
        .await
        .unwrap();

        let files = vec![FileCoverage {
            path: file_path.into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines: vec![LineCoverage {
                line_number: 1,
                hit_count: 1,
            }],
            branches_covered: 0,
            branches_total: 0,
            source_content: None,
        }];
        let snap = CoverageSnapshot {
            id: format!("snap-{id}"),
            project_id: id.into(),
            commit_sha: Some("deadbeef".into()),
            branch: Some("main".into()),
            target: "llvm_cov".into(),
            source: "llvm-cov".into(),
            line_rate: 1.0,
            branch_rate: 0.0,
            lines_covered: 1,
            lines_total: 1,
            branches_covered: 0,
            branches_total: 0,
            file_count: 1,
            created_at: Utc::now(),
            files_json: Some(serde_json::to_string(&files).unwrap()),
        };
        db.ingest_snapshot(&snap, Some(id)).await.unwrap();
        db.cache_source(
            "acme/mono",
            &format!("{root}\0{file_path}"),
            "deadbeef",
            marker,
        )
        .await
        .unwrap();
    }

    let app = build_router(db);
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/mono-a/files/b/c.rs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let b1 =
        String::from_utf8(r1.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(b1.contains("FROM_ROOT_A_FILE_BC"));
    assert!(!b1.contains("FROM_ROOT_AB_FILE_C"));

    let r2 = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/mono-ab/files/c.rs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let b2 =
        String::from_utf8(r2.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(b2.contains("FROM_ROOT_AB_FILE_C"));
    assert!(!b2.contains("FROM_ROOT_A_FILE_BC"));
}

#[tokio::test]
async fn oauth_fails_closed_on_projects_and_ingest_empty_x_api_key_rejected_and_fields_validated() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "existing".into(),
        name: "Existing".into(),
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

    // 1. OAuth enabled with zero API keys: POST /api/v1/projects, PATCH /api/v1/projects/{id},
    //    and POST /api/v1/ingest/coverage must ALL fail closed with 401.
    let oauth_app = build_router_with_policy(db.clone(), oauth_policy());
    let lcov = "SF:src/a.rs\nDA:1,1\nLF:1\nLH:1\nend_of_record\n";
    for (method, uri, body) in [
        (
            "POST",
            "/api/v1/projects",
            r#"{"id":"new-p","name":"New P"}"#.to_string(),
        ),
        (
            "PATCH",
            "/api/v1/projects/existing",
            r#"{"github_repo":"evil/repo"}"#.to_string(),
        ),
        (
            "POST",
            "/api/v1/ingest/coverage?project_id=existing&format=lcov",
            lcov.to_string(),
        ),
    ] {
        let resp = oauth_app
            .clone()
            .oneshot(unique_peer_req(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must fail closed under OAuth even with zero API keys"
        );
    }

    // 2. Open mode still rejects present-but-empty `X-API-Key` header with 401.
    let open_app = build_router(db.clone());
    let empty_key_resp = open_app
        .clone()
        .oneshot(unique_peer_req(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage?project_id=existing&format=lcov")
                .header("X-API-Key", "   ")
                .body(Body::from(lcov))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(empty_key_resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Project validation rejects traversal source_root and control-char/oversized description.
    for payload in [
        r#"{"id":"p-bad-sr","name":"Bad SR","source_root":"../../etc"}"#.to_string(),
        r#"{"id":"p-bad-desc","name":"Bad Desc","description":"hi\u0007bell"}"#.to_string(),
        serde_json::json!({
            "id": "p-long-desc",
            "name": "Long Desc",
            "description": "x".repeat(2000),
        })
        .to_string(),
    ] {
        let resp = open_app
            .clone()
            .oneshot(unique_peer_req(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/projects")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn omnivore_json_ingest_validates_and_normalizes_target_source_branch_and_sha() {
    let db = test_db().await;
    let app = build_router(db.clone());

    // Valid Omnivore JSON with legacy target alias `JvmUnit` normalizes to `jvm_unit`.
    let legacy_alias = serde_json::json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": "norm-proj",
            "name": "Norm Proj",
            "target": "JvmUnit",
            "source": "Agent",
            "branch": " main ",
            "commitSha": " abcdef1 "
        },
        "coverage": {
            "lineRate": 1.0,
            "branchRate": 0.0,
            "linesCovered": 1,
            "linesTotal": 1,
            "branchesCovered": 0,
            "branchesTotal": 0
        },
        "files": [{
            "path": "src/App.kt",
            "lineRate": 1.0,
            "branchRate": 0.0,
            "lines": [{"lineNumber": 1, "hitCount": 1}]
        }]
    });
    let ok = app
        .clone()
        .oneshot(unique_peer_req(
            Request::builder()
                .method("POST")
                .uri("/api/v1/ingest/coverage")
                .header(header::CONTENT_TYPE, "application/json")
                .header("X-GitHub-Token", "   ")
                .body(Body::from(legacy_alias.to_string()))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::CREATED);
    let latest = db
        .get_latest_snapshot_by_series("norm-proj", "JVM_UNIT", "agent")
        .await
        .unwrap()
        .expect("legacy JvmUnit + Agent should normalize to JVM_UNIT / agent");
    assert_eq!(latest.branch.as_deref(), Some("main"));
    assert_eq!(latest.commit_sha.as_deref(), Some("abcdef1"));

    // Invalid embedded target, source, control-char branch, and oversized commitSha -> 400.
    for (field, bad_val) in [
        ("target", "../bad/target"),
        ("source", "bad source!"),
        ("branch", "main\ninjected"),
        ("commitSha", &"a".repeat(200)),
    ] {
        let mut payload = legacy_alias.clone();
        payload["project"][field] = serde_json::Value::String(bad_val.to_string());
        let resp = app
            .clone()
            .oneshot(unique_peer_req(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/ingest/coverage")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "embedded {field}={bad_val:?} must be rejected with 400"
        );
    }
}

#[tokio::test]
async fn rate_limit_multi_header_xff_mcp_pr_patch_truncation_and_webhook_cap() {
    // 1. Multiple X-Forwarded-For headers: rightmost header wins; malformed rightmost
    //    header falls back to peer IP (never earlier spoofed header).
    let peer: IpAddr = "10.0.0.9".parse().unwrap();
    let mut multi = HeaderMap::new();
    multi.append("x-forwarded-for", "1.1.1.1".parse().unwrap());
    multi.append("x-forwarded-for", "203.0.113.9".parse().unwrap());
    assert_eq!(
        client_key_with_trust(&multi, Some(peer), true),
        "203.0.113.9"
    );
    assert_eq!(client_key_with_trust(&multi, Some(peer), false), "10.0.0.9");

    let mut bad_right = HeaderMap::new();
    bad_right.append("x-forwarded-for", "1.1.1.1".parse().unwrap());
    bad_right.append("x-forwarded-for", "not-an-ip".parse().unwrap());
    assert_eq!(
        client_key_with_trust(&bad_right, Some(peer), true),
        "10.0.0.9"
    );

    // 2. MCP get_pr_patch_gaps caps files at 50 and lines at 500 with truncation flags.
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "pr-big".into(),
        name: "PR Big".into(),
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

    let uncovered_files: Vec<PatchFileUncovered> = (0..75)
        .map(|i| PatchFileUncovered {
            path: format!("src/f{i:03}.rs"),
            uncovered_lines: if i == 0 {
                (1..=1200).step_by(2).collect() // 600 non-contiguous lines -> exercises both 500-line and 100-range caps
            } else {
                vec![10, 20]
            },
            lines_covered: 1,
            lines_total: 10,
        })
        .collect();
    db.upsert_pr_patch_coverage(
        "pr-big",
        7,
        "llvm_cov",
        "llvm-cov",
        Some("abc1234"),
        Some("feat"),
        &PatchCoverage {
            line_rate: 0.25,
            lines_covered: 75,
            lines_total: 300,
            uncovered_files,
        },
    )
    .await
    .unwrap();

    let app = build_router(db.clone());
    let rpc = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "get_pr_patch_gaps",
            "arguments": {"project_id": "pr-big", "pr_number": 7}
        }
    });
    let resp = app
        .clone()
        .oneshot(unique_peer_req(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(rpc.to_string()))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let pr0 = &body["result"]["structuredContent"]["pull_requests"][0];
    assert_eq!(pr0["uncovered_files_total"], 75);
    assert_eq!(pr0["files_truncated"], true);
    assert_eq!(pr0["uncovered_files"].as_array().unwrap().len(), 50);
    assert_eq!(pr0["uncovered_files"][0]["truncated"], true);
    assert_eq!(
        pr0["uncovered_files"][0]["uncovered_lines"]
            .as_array()
            .unwrap()
            .len(),
        500
    );
    assert_eq!(
        pr0["uncovered_files"][0]["uncovered_ranges"]
            .as_array()
            .unwrap()
            .len(),
        100
    );

    // 3. Webhook API enforces 20-per-scope cap and webhook form rejects unknown format.
    for i in 0..20 {
        let r = app
            .clone()
            .oneshot(unique_peer_req(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/webhooks")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": format!("h{i}"),
                            "url": "https://hooks.example.com/a",
                            "format": "generic",
                            "events": "gate_failed"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }
    let over_cap = app
        .clone()
        .oneshot(unique_peer_req(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "name": "h21",
                        "url": "https://hooks.example.com/a",
                        "format": "generic",
                        "events": "gate_failed"
                    })
                    .to_string(),
                ))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(over_cap.status(), StatusCode::BAD_REQUEST);

    let bad_form = app
        .oneshot(unique_peer_req(
            Request::builder()
                .method("POST")
                .uri("/settings/webhooks")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "name=badfmt&url=https%3A%2F%2Fhooks.example.com%2Fx&format=bogus&events=all",
                ))
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(bad_form.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cli_upload_retries_transient_503_trims_credentials_and_strips_server_query() {
    use axum::routing::post;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_cl = attempts.clone();

    let mock_router = axum::Router::new().route(
        "/api/v1/ingest/coverage",
        post(move |headers: HeaderMap| {
            let attempts = attempts_cl.clone();
            async move {
                let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                assert_eq!(
                    headers.get("X-API-Key").and_then(|v| v.to_str().ok()),
                    Some("test-key-trimmed")
                );
                assert!(
                    headers.get("X-GitHub-Token").is_none(),
                    "whitespace-only github_token must be omitted"
                );
                if n == 1 {
                    (StatusCode::SERVICE_UNAVAILABLE, "transient overload".to_string())
                } else {
                    (
                        StatusCode::CREATED,
                        r#"{"id":"s1","project_id":"p1","format":"Lcov","line_rate":1.0,"branch_rate":0.0,"gate_passed":true,"warnings":[]}"#.to_string(),
                    )
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let dir = std::env::temp_dir().join(format!("omnivore-cli-retry-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let lcov_file = dir.join("cov.info");
    std::fs::write(&lcov_file, "SF:a.rs\nDA:1,1\nLF:1\nLH:1\nend_of_record\n").unwrap();

    let args = omnivore_server::cli::UploadArgs {
        server: format!("http://{addr}/?stray=1#frag"),
        project_id: "p1".into(),
        project_name: None,
        api_key: Some("  test-key-trimmed\n".into()),
        format: Some("lcov".into()),
        commit_sha: None,
        branch: None,
        github_repo: None,
        github_token: Some("   ".into()),
        pr_number: None,
        base_branch: None,
        fail_on_gate: true,
        files: vec![(lcov_file, None)],
    };

    omnivore_server::cli::run_upload(args).await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn embed_truncates_long_title_and_empty_badge_embed_succeed() {
    let db = test_db().await;
    let long_name = "VeryLongMonorepoProjectNameWith<Special>&CharsThatWouldOverlapThePercent";
    db.create_project(&CreateProject {
        id: "long-embed".into(),
        name: long_name.into(),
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

    let app = build_router(db.clone());
    // Empty badge and embed succeed without panics.
    let empty_badge = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/badge/long-embed")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_badge.status(), StatusCode::OK);
    let badge_svg = String::from_utf8(
        empty_badge
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(badge_svg.contains("unknown"));

    let empty_embed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/embed/long-embed/trend")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_embed.status(), StatusCode::OK);
    let empty_svg = String::from_utf8(
        empty_embed
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(empty_svg.contains("No data"));

    // After ingest, narrow width=160 truncates title with ellipsis and preserves XML escaping.
    let snap = CoverageSnapshot {
        id: "e1".into(),
        project_id: "long-embed".into(),
        commit_sha: None,
        branch: Some("main".into()),
        target: "llvm_cov".into(),
        source: "llvm-cov".into(),
        line_rate: 0.91,
        branch_rate: 0.0,
        lines_covered: 91,
        lines_total: 100,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        created_at: Utc::now(),
        files_json: Some("[]".into()),
    };
    db.ingest_snapshot(&snap, Some(long_name)).await.unwrap();

    let narrow_embed = app
        .oneshot(
            Request::builder()
                .uri("/embed/long-embed/trend?width=160")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(narrow_embed.status(), StatusCode::OK);
    let svg = String::from_utf8(
        narrow_embed
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        svg.contains('…'),
        "narrow embed should truncate title: {svg}"
    );
    assert!(!svg.contains("<Special>"), "must remain XML-escaped");
    assert!(svg.contains("91.0%"));
}
