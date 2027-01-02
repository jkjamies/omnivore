//! Wave 4 hardening, security, MCP, settings, and page correctness tests.
//!
//! Covers:
//! - P0 `github_repo` hijack protection (OAuth non-admin repo writers & project-scoped API keys)
//! - WHATWG dot-segment URL pivot defense in file tree, hotspots, and file coverage `hx-get`
//! - Settings form body limits (64 KiB), tag/key-name/threshold/retention validation, and 404s
//! - MCP Origin fail-closed without Host, JSON-RPC 2.0 `params` check, negative `hit_count` fast
//!   path, normalized batch `files_json` caching, scoped `list_projects`, and PR patch normalization
//! - Projects page sparkline alignment with latest series and health page UTC/sub-minute formatting

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use omnivore_core::github::{PatchCoverage, PatchFileUncovered};
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::project::CreateProject;
use omnivore_core::storage::Database;
use omnivore_server::{AuthPolicy, OAuthConfig, build_router, build_router_with_policy};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use tower::ServiceExt;

async fn test_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

fn unique_peer() -> ConnectInfo<SocketAddr> {
    static NEXT_IP: AtomicU32 = AtomicU32::new(1);
    let n = NEXT_IP.fetch_add(1, Ordering::Relaxed);
    let ip = IpAddr::V4(Ipv4Addr::new(
        198,
        51,
        ((n >> 8) & 0xFF) as u8,
        (n & 0xFF) as u8,
    ));
    ConnectInfo(SocketAddr::new(ip, 44000))
}

async fn send(app: &axum::Router, mut req: Request<Body>) -> axum::http::Response<Body> {
    req.extensions_mut().insert(unique_peer());
    app.clone().oneshot(req).await.unwrap()
}

async fn body_text(resp: axum::http::Response<Body>) -> String {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn body_json(resp: axum::http::Response<Body>) -> Value {
    let text = body_text(resp).await;
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON ({e}): {text}"))
}

fn oauth_policy(admins: &[&str]) -> AuthPolicy {
    AuthPolicy {
        oauth: Some(OAuthConfig {
            client_id: "test-client-id".into(),
            client_secret: "test-client-secret".into(),
        }),
        require_login_to_view: false,
        require_api_key: false,
        admin_users: admins.iter().map(|s| s.to_string()).collect(),
        github_org: None,
        allowed_users: vec![],
    }
}

fn extract_csrf_cookie_and_token(
    resp: &axum::http::Response<Body>,
    html: &str,
) -> (String, String) {
    let csrf_cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|s| s.starts_with("omnivore_csrf="))
        .expect("expected omnivore_csrf Set-Cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let marker = r#"name="csrf_token" value=""#;
    let start = html.find(marker).expect("expected hidden csrf_token input") + marker.len();
    let end = html[start..].find('"').unwrap();
    let token = html[start..start + end].to_string();
    (csrf_cookie, token)
}

fn make_snapshot(
    project_id: &str,
    target: &str,
    source: &str,
    line_rate: f64,
    created_at: chrono::DateTime<chrono::Utc>,
    files: Vec<FileCoverage>,
) -> CoverageSnapshot {
    CoverageSnapshot {
        id: uuid::Uuid::new_v4().to_string(),
        project_id: project_id.to_string(),
        commit_sha: Some("abc1234".to_string()),
        branch: Some("main".to_string()),
        target: target.to_string(),
        source: source.to_string(),
        line_rate,
        branch_rate: 0.5,
        lines_covered: (line_rate * 100.0) as i64,
        lines_total: 100,
        branches_covered: 5,
        branches_total: 10,
        file_count: files.len() as i64,
        files_json: Some(serde_json::to_string(&files).unwrap()),
        created_at,
    }
}

#[tokio::test]
async fn github_repo_hijack_blocked_for_non_admin_oauth_writers_and_scoped_api_keys() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "hijack-proj".into(),
        name: "Hijack Proj".into(),
        description: None,
        github_repo: Some("org/repo-a".into()),
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    })
    .await
    .unwrap();

    // 1. OAuth UI: non-admin user with `write` on `org/repo-a` can update `source_root`,
    //    but MUST receive 403 when attempting to re-point or clear `github_repo`.
    let policy = oauth_policy(&["alice-admin"]);
    let app = build_router_with_policy(db.clone(), policy);

    let writer_session = db
        .create_session("bob-writer", "tok_bob", None)
        .await
        .unwrap();
    db.cache_permission("bob-writer", "org/repo-a", "write")
        .await
        .unwrap();

    let writer_cookie = format!("omnivore_session={}", writer_session.id);
    let settings_resp = send(
        &app,
        Request::builder()
            .uri("/projects/hijack-proj/settings")
            .header("cookie", &writer_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(settings_resp.status(), StatusCode::OK);
    let settings_headers_copy = settings_resp.headers().clone();
    let settings_html = body_text(settings_resp).await;
    let mut dummy_resp = axum::http::Response::new(Body::empty());
    *dummy_resp.headers_mut() = settings_headers_copy;
    let (csrf_cookie, csrf_token) = extract_csrf_cookie_and_token(&dummy_resp, &settings_html);
    let full_cookie = format!("{writer_cookie}; {csrf_cookie}");

    // Changing github_repo to another repo -> 403 Forbidden.
    let rebind = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/hijack-proj/repository")
            .header("cookie", &full_cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf_token}&github_repo=org%2Fsecret-repo&source_root=app"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(rebind.status(), StatusCode::FORBIDDEN);

    // Clearing github_repo -> 403 Forbidden.
    let clear = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/hijack-proj/repository")
            .header("cookie", &full_cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf_token}&github_repo=&source_root=app"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(clear.status(), StatusCode::FORBIDDEN);

    // Keeping github_repo unchanged while updating source_root -> 303 See Other.
    let src_only = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/hijack-proj/repository")
            .header("cookie", &full_cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={csrf_token}&github_repo=org%2Frepo-a&source_root=services/api"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(src_only.status(), StatusCode::SEE_OTHER);
    let proj = db.get_project("hijack-proj").await.unwrap().unwrap();
    assert_eq!(proj.github_repo.as_deref(), Some("org/repo-a"));
    assert_eq!(proj.source_root.as_deref(), Some("services/api"));

    // Dashboard admin CAN re-point github_repo -> 303 See Other.
    let admin_session = db
        .create_session("alice-admin", "tok_alice", None)
        .await
        .unwrap();
    let admin_cookie = format!("omnivore_session={}", admin_session.id);
    let admin_page = send(
        &app,
        Request::builder()
            .uri("/projects/hijack-proj/settings")
            .header("cookie", &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(admin_page.status(), StatusCode::OK);
    let admin_headers = admin_page.headers().clone();
    let admin_html = body_text(admin_page).await;
    let mut admin_dummy = axum::http::Response::new(Body::empty());
    *admin_dummy.headers_mut() = admin_headers;
    let (admin_csrf_cookie, admin_csrf_token) =
        extract_csrf_cookie_and_token(&admin_dummy, &admin_html);

    let admin_rebind = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/hijack-proj/repository")
            .header("cookie", format!("{admin_cookie}; {admin_csrf_cookie}"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "csrf_token={admin_csrf_token}&github_repo=org%2Frepo-b&source_root=services/api"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(admin_rebind.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        db.get_project("hijack-proj")
            .await
            .unwrap()
            .unwrap()
            .github_repo
            .as_deref(),
        Some("org/repo-b")
    );

    // 2. REST API: project-scoped API key cannot re-point github_repo, but can update source_root;
    //    global API key can re-point github_repo.
    let scoped = db
        .create_api_key("scoped", Some("hijack-proj"))
        .await
        .unwrap();
    let global = db.create_api_key("global", None).await.unwrap();

    let scoped_hijack = send(
        &app,
        Request::builder()
            .method("PATCH")
            .uri("/api/v1/projects/hijack-proj")
            .header("x-api-key", &scoped.key)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "github_repo": "attacker/repo" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(scoped_hijack.status(), StatusCode::FORBIDDEN);

    let scoped_src = send(
        &app,
        Request::builder()
            .method("PATCH")
            .uri("/api/v1/projects/hijack-proj")
            .header("x-api-key", &scoped.key)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "github_repo": "org/repo-b", "source_root": "packages/core" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(scoped_src.status(), StatusCode::OK);

    let global_rebind = send(
        &app,
        Request::builder()
            .method("PATCH")
            .uri("/api/v1/projects/hijack-proj")
            .header("x-api-key", &global.key)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "github_repo": "org/repo-c" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(global_rebind.status(), StatusCode::OK);
    assert_eq!(
        db.get_project("hijack-proj")
            .await
            .unwrap()
            .unwrap()
            .github_repo
            .as_deref(),
        Some("org/repo-c")
    );
}

#[tokio::test]
async fn settings_validation_body_limits_404s_and_template_accessibility() {
    let db = test_db().await;
    let app = build_router(db.clone());
    db.create_project(&CreateProject {
        id: "val-proj".into(),
        name: "Val Proj".into(),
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

    // 1. Global settings: warn > good -> 400; retention > 100_000 -> 400.
    let inv_global = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/settings")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(
                "default_line_threshold=50&default_line_warn_threshold=90&default_branch_threshold=80&default_branch_warn_threshold=50",
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(inv_global.status(), StatusCode::BAD_REQUEST);

    let huge_ret = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/settings")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("retention_full=999999"))
            .unwrap(),
    )
    .await;
    assert_eq!(huge_ret.status(), StatusCode::BAD_REQUEST);

    // 2. Project thresholds: partial override inverting effective global defaults -> 400.
    let partial_warn_high = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/thresholds")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("line_warn_threshold=95&line_threshold="))
            .unwrap(),
    )
    .await;
    assert_eq!(partial_warn_high.status(), StatusCode::BAD_REQUEST);

    let partial_good_low = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/thresholds")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("line_threshold=30&line_warn_threshold="))
            .unwrap(),
    )
    .await;
    assert_eq!(partial_good_low.status(), StatusCode::BAD_REQUEST);

    // REST POST /api/v1/projects also rejects inverted thresholds against global defaults.
    let inv_create = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/api/v1/projects")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "id": "inv-p", "name": "Inv", "line_warn_threshold": 0.95 }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(inv_create.status(), StatusCode::BAD_REQUEST);

    // 3. Tags: >20 tags -> 400, >32 byte tag -> 400, comma-only -> None (not Some("")),
    //    duplicates deduped case-insensitively, >64 KiB body -> 413.
    let too_many_tags = (0..25)
        .map(|i| format!("tag{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let r_many = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/tags")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("tags={too_many_tags}")))
            .unwrap(),
    )
    .await;
    assert_eq!(r_many.status(), StatusCode::BAD_REQUEST);

    let r_long_tag = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/tags")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("tags={}", "a".repeat(33))))
            .unwrap(),
    )
    .await;
    assert_eq!(r_long_tag.status(), StatusCode::BAD_REQUEST);

    let r_oversized_body = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/tags")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("tags={}", "a,".repeat(40_000))))
            .unwrap(),
    )
    .await;
    assert_eq!(r_oversized_body.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let r_dedup = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/tags")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("tags=Backend,%20backend,%20Mobile"))
            .unwrap(),
    )
    .await;
    assert_eq!(r_dedup.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        db.get_project("val-proj")
            .await
            .unwrap()
            .unwrap()
            .tags
            .as_deref(),
        Some("Backend, Mobile")
    );

    let r_commas = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/val-proj/tags")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("tags=%20,%20,%20"))
            .unwrap(),
    )
    .await;
    assert_eq!(r_commas.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        db.get_project("val-proj").await.unwrap().unwrap().tags,
        None
    );

    // 4. API key name limits + 404 (not 500!) on nonexistent project.
    let long_key = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/settings/api-keys")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("name={}", "k".repeat(129))))
            .unwrap(),
    )
    .await;
    assert_eq!(long_key.status(), StatusCode::BAD_REQUEST);

    let missing_proj_key = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/does-not-exist/api-keys")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("name=ci"))
            .unwrap(),
    )
    .await;
    assert_eq!(missing_proj_key.status(), StatusCode::NOT_FOUND);

    let missing_proj_thr = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/projects/does-not-exist/thresholds")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("line_threshold=80"))
            .unwrap(),
    )
    .await;
    assert_eq!(missing_proj_thr.status(), StatusCode::NOT_FOUND);

    // 5. Templates render accessible labels, autocomplete="new-password", and accurate auth hint.
    let settings_html = body_text(
        send(
            &app,
            Request::builder()
                .uri("/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert!(settings_html.contains(r#"for="default_line_warn_threshold""#));
    assert!(settings_html.contains(r#"for="global_api_key_name""#));
    assert!(settings_html.contains(r#"autocomplete="new-password""#));
    assert!(settings_html.contains("the ingest endpoint is open"));

    let locked_app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: None,
            require_login_to_view: false,
            require_api_key: true,
            admin_users: vec![],
            github_org: None,
            allowed_users: vec![],
        },
    );
    let locked_settings_html = body_text(
        send(
            &locked_app,
            Request::builder()
                .uri("/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert!(locked_settings_html.contains("Authentication is enforced on this instance"));

    let proj_settings_html = body_text(
        send(
            &app,
            Request::builder()
                .uri("/projects/val-proj/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert!(proj_settings_html.contains(r#"for="line_warn_threshold""#));
    assert!(proj_settings_html.contains(r#"for="project_api_key_name""#));
    assert!(proj_settings_html.contains(r#"autocomplete="new-password""#));
    assert!(proj_settings_html.contains("?target=JVM_UNIT"));
}

#[tokio::test]
async fn dot_segment_coverage_paths_never_emit_clickable_href_or_hx_get() {
    let db = test_db().await;
    let app = build_router(db.clone());
    db.create_project(&CreateProject {
        id: "dot-proj".into(),
        name: "Dot Proj".into(),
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

    let snap = make_snapshot(
        "dot-proj",
        "JVM_UNIT",
        "omnivore-agent",
        0.5,
        chrono::Utc::now(),
        vec![
            FileCoverage {
                path: "../../../../settings".into(),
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
                path: "src/safe.rs".into(),
                line_rate: 1.0,
                branch_rate: 0.0,
                lines: vec![LineCoverage {
                    line_number: 1,
                    hit_count: 1,
                }],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            },
        ],
    );
    db.insert_snapshot(&snap).await.unwrap();

    let detail_html = body_text(
        send(
            &app,
            Request::builder()
                .uri("/projects/dot-proj")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert!(
        !detail_html.contains("%2E%2E"),
        "dot-segment path must not be emitted as an href URL"
    );
    assert!(detail_html.contains(r#"<a href="/projects/dot-proj/files/src/safe.rs"#));
}

#[tokio::test]
async fn mcp_hardening_origin_params_negative_hits_batch_cache_and_pr_patch_normalization() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "mcp-a".into(),
        name: "MCP A".into(),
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
    db.create_project(&CreateProject {
        id: "mcp-b".into(),
        name: "MCP B".into(),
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

    // Insert legacy snapshot with BOTH sorted negative hit_count (fast path) and
    // duplicate lines (fallback path) to verify consistent uncovered counts.
    let snap = make_snapshot(
        "mcp-a",
        "JVM_UNIT",
        "kover",
        0.5,
        chrono::Utc::now(),
        vec![
            FileCoverage {
                path: "src/sorted_neg.rs".into(),
                line_rate: 0.5,
                branch_rate: 0.0,
                lines: vec![
                    LineCoverage {
                        line_number: 1,
                        hit_count: -1,
                    },
                    LineCoverage {
                        line_number: 2,
                        hit_count: 1,
                    },
                ],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            },
            FileCoverage {
                path: "src/dup_lines.rs".into(),
                line_rate: 0.5,
                branch_rate: 0.0,
                lines: vec![
                    LineCoverage {
                        line_number: 10,
                        hit_count: 0,
                    },
                    LineCoverage {
                        line_number: 10,
                        hit_count: 0,
                    },
                    LineCoverage {
                        line_number: 11,
                        hit_count: 0,
                    },
                    LineCoverage {
                        line_number: 11,
                        hit_count: 4,
                    },
                ],
                branches_covered: 0,
                branches_total: 0,
                source_content: None,
            },
        ],
    );
    db.insert_snapshot(&snap).await.unwrap();

    db.upsert_pr_patch_coverage(
        "mcp-a",
        7,
        "JVM_UNIT",
        "kover",
        Some("abc"),
        Some("feat"),
        &PatchCoverage {
            lines_covered: 1,
            lines_total: 2,
            line_rate: 0.5,
            uncovered_files: vec![PatchFileUncovered {
                path: "src/sorted_neg.rs".into(),
                lines_covered: 1,
                lines_total: 2,
                uncovered_lines: vec![1],
            }],
        },
    )
    .await
    .unwrap();

    let app = build_router(db.clone());

    // 1. Loopback Origin with NO Host header and NO URI authority must fail closed (403).
    let no_host = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("origin", "http://localhost:3000")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(no_host.status(), StatusCode::FORBIDDEN);

    // Non-http scheme Origin -> 403 even with loopback Host.
    let bad_scheme = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("origin", "ftp://localhost:3000")
            .header("host", "localhost:3000")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(bad_scheme.status(), StatusCode::FORBIDDEN);

    // 2. JSON-RPC 2.0 primitive `params: 123` -> -32602.
    let bad_params = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": 123}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(bad_params.status(), StatusCode::OK);
    let bp_json = body_json(bad_params).await;
    assert_eq!(bp_json["error"]["code"], -32602);

    // 3. Batch exercising normalized BatchFilesCache, negative hit_count, duplicate lines,
    //    validation errors (bad limit, oversized path, non-string target), and PR patch target normalization.
    let batch_req = json!([
        {
            "jsonrpc": "2.0", "id": "neg", "method": "tools/call",
            "params": { "name": "get_file_uncovered_lines", "arguments": { "project_id": "mcp-a", "path": "src/sorted_neg.rs" } }
        },
        {
            "jsonrpc": "2.0", "id": "dup", "method": "tools/call",
            "params": { "name": "get_file_uncovered_lines", "arguments": { "project_id": "mcp-a", "path": "src/dup_lines.rs", "target": "JvmUnit" } }
        },
        {
            "jsonrpc": "2.0", "id": "badlim", "method": "tools/call",
            "params": { "name": "get_uncovered_hotspots", "arguments": { "project_id": "mcp-a", "limit": 0 } }
        },
        {
            "jsonrpc": "2.0", "id": "longpath", "method": "tools/call",
            "params": { "name": "get_file_uncovered_lines", "arguments": { "project_id": "mcp-a", "path": "a".repeat(1025) } }
        },
        {
            "jsonrpc": "2.0", "id": "prnorm", "method": "tools/call",
            "params": { "name": "get_pr_patch_gaps", "arguments": { "project_id": "mcp-a", "target": "JvmUnit", "source": "" } }
        },
        {
            "jsonrpc": "2.0", "id": "badtarget", "method": "tools/call",
            "params": { "name": "get_uncovered_hotspots", "arguments": { "project_id": "mcp-a", "target": 42 } }
        }
    ]);
    let batch_resp = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(batch_req.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(batch_resp.status(), StatusCode::OK);
    let results = body_json(batch_resp).await;
    let arr = results.as_array().unwrap();
    assert_eq!(arr.len(), 6);

    // Negative hit_count must count as uncovered (1/2 covered, line 1 uncovered).
    let neg_sc = &arr[0]["result"]["structuredContent"];
    assert_eq!(neg_sc["lines_total"], 2);
    assert_eq!(neg_sc["lines_covered"], 1);
    assert_eq!(neg_sc["lines_uncovered"], 1);
    assert_eq!(neg_sc["uncovered_lines"], json!([1]));

    // Duplicate lines (10: 0+0, 11: 0+4) -> 1/2 covered, only line 10 uncovered.
    let dup_sc = &arr[1]["result"]["structuredContent"];
    assert_eq!(dup_sc["lines_total"], 2);
    assert_eq!(dup_sc["lines_covered"], 1);
    assert_eq!(dup_sc["lines_uncovered"], 1);
    assert_eq!(dup_sc["uncovered_lines"], json!([10]));

    assert_eq!(arr[2]["result"]["isError"], true);
    assert_eq!(arr[3]["result"]["isError"], true);
    assert_eq!(arr[4]["result"]["isError"], false);
    assert_eq!(
        arr[4]["result"]["structuredContent"]["pull_requests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(arr[5]["result"]["isError"], true);

    // 4. Scoped API key fast path + `limit` on `list_projects`.
    let scoped = db
        .create_api_key("mcp-a-only", Some("mcp-a"))
        .await
        .unwrap();
    let list_scoped = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("x-api-key", &scoped.key)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0", "id": 10, "method": "tools/call",
                    "params": { "name": "list_projects", "arguments": { "limit": 10 } }
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    let ls_json = body_json(list_scoped).await;
    let listed = ls_json["result"]["structuredContent"]["projects"]
        .as_array()
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], "mcp-a");
}

#[tokio::test]
async fn projects_page_sparkline_matches_latest_series_and_health_formats_subminute_uptime() {
    let db = test_db().await;
    let app = build_router(db.clone());
    db.create_project(&CreateProject {
        id: "spark-proj".into(),
        name: "Spark Proj".into(),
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

    let now = chrono::Utc::now();
    // Alphabetically earlier series ("ANDROID_INSTRUMENTED") has only 1 old snapshot (0.10).
    db.insert_snapshot(&make_snapshot(
        "spark-proj",
        "ANDROID_INSTRUMENTED",
        "kover",
        0.10,
        now - chrono::Duration::hours(5),
        vec![],
    ))
    .await
    .unwrap();
    // Alphabetically later series ("JVM_UNIT") is the active/latest series with 3 snapshots.
    for (i, rate) in [0.60, 0.75, 0.90].into_iter().enumerate() {
        db.insert_snapshot(&make_snapshot(
            "spark-proj",
            "JVM_UNIT",
            "kover",
            rate,
            now - chrono::Duration::minutes(30 - (i as i64) * 10),
            vec![],
        ))
        .await
        .unwrap();
    }

    let home_html = body_text(
        send(
            &app,
            Request::builder().uri("/").body(Body::empty()).unwrap(),
        )
        .await,
    )
    .await;
    // Sparkline must reflect the latest series (0.600,0.750,0.900), NOT the 1-point old series (0.100).
    assert!(
        home_html.contains("0.600,0.750,0.900"),
        "expected sparkline for latest series in home HTML"
    );

    // Health page: sub-minute uptime displays seconds (not "0m") and UTC timestamp.
    let health_html = body_text(
        send(
            &app,
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert!(health_html.contains("Healthy"));
    assert!(health_html.contains(" UTC"));
    assert!(!health_html.contains(">0m<"));
}
