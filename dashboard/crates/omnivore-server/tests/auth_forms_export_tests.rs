use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::project::CreateProject;
use omnivore_core::storage::Database;
use omnivore_server::routes::pages::{TargetSnapshot, build_file_tree, compute_composite};
use omnivore_server::{
    AuthPolicy, OAuthConfig, build_router, build_router_with_policy, cors_layer_from_value,
    maintenance,
};
use std::collections::HashMap;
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
        admin_users: vec!["Alice".into()],
        github_org: None,
        allowed_users: vec![],
    }
}

fn extract_cookie(resp: &axum::response::Response, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    for val in resp.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str()
            && let Some(rest) = s.strip_prefix(&prefix)
        {
            let value = rest.split(';').next().unwrap_or("").to_string();
            return Some(value);
        }
    }
    None
}

fn has_set_cookie_matching(resp: &axum::response::Response, needle: &str) -> bool {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| s.contains(needle))
}

#[allow(clippy::too_many_arguments)]
fn make_snapshot(
    id: &str,
    project_id: &str,
    target: &str,
    source: &str,
    line_rate: f64,
    lines_covered: i64,
    lines_total: i64,
    created_at: chrono::DateTime<Utc>,
    files: Vec<FileCoverage>,
) -> CoverageSnapshot {
    CoverageSnapshot {
        id: id.into(),
        project_id: project_id.into(),
        commit_sha: Some("abcdef1234567890".into()),
        branch: Some("main".into()),
        target: target.into(),
        source: source.into(),
        line_rate,
        branch_rate: line_rate,
        lines_covered,
        lines_total,
        branches_covered: 0,
        branches_total: 0,
        file_count: files.len() as i64,
        created_at,
        files_json: Some(serde_json::to_string(&files).unwrap()),
    }
}

#[tokio::test]
async fn oauth_login_callback_logout_and_me_lifecycle() {
    let db = test_db().await;
    let app = build_router_with_policy(db.clone(), oauth_policy());

    // 1. /auth/login redirects to GitHub, sets state cookie with Max-Age & HttpOnly,
    //    AND carries all global security headers (proving auth_routes is inside middleware).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let loc = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(loc.starts_with("https://github.com/login/oauth/authorize?"));
    assert!(loc.contains("client_id=test-client-id"));
    assert_eq!(
        resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(resp.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
    assert_eq!(
        resp.headers().get(header::REFERRER_POLICY).unwrap(),
        "same-origin"
    );
    assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, private"
    );
    assert!(has_set_cookie_matching(&resp, "omnivore_oauth_state="));
    assert!(has_set_cookie_matching(&resp, "HttpOnly"));
    assert!(has_set_cookie_matching(&resp, "Max-Age=600"));
    let state = extract_cookie(&resp, "omnivore_oauth_state").unwrap();
    assert!(!state.is_empty());

    // 2. /auth/callback without state cookie -> 400 (with security headers).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/callback?code=abc&state=xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(resp.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");

    // 3. /auth/callback with mismatched state -> 400 AND clears state cookie.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/callback?code=abc&state=wrong-state")
                .header(header::COOKIE, format!("omnivore_oauth_state={state}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        has_set_cookie_matching(&resp, "omnivore_oauth_state=;"),
        "state mismatch must clear the single-use state cookie"
    );

    // 4. /auth/me when logged out.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, private"
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["oauth_enabled"], true);
    assert_eq!(json["logged_in"], false);
    assert!(json.get("csrf_token").is_none());

    // 5. /auth/me when logged in issues CSRF cookie + token.
    let session = db
        .create_session(
            "alice",
            "gho_token",
            Some("https://avatars.githubusercontent.com/u/1"),
        )
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/me")
                .header(header::COOKIE, format!("omnivore_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let csrf_cookie = extract_cookie(&resp, "omnivore_csrf").unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["logged_in"], true);
    assert_eq!(json["username"], "alice");
    assert_eq!(json["csrf_token"], csrf_cookie);

    // 6. /auth/logout rejects missing/wrong CSRF with 403.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!(
                        "omnivore_session={}; omnivore_csrf={csrf_cookie}",
                        session.id
                    ),
                )
                .body(Body::from("csrf_token=forged"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(db.get_session(&session.id).await.unwrap().is_some());

    // 7. /auth/logout with valid CSRF deletes DB session and clears both cookies.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!(
                        "omnivore_session={}; omnivore_csrf={csrf_cookie}",
                        session.id
                    ),
                )
                .body(Body::from(format!("csrf_token={csrf_cookie}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(has_set_cookie_matching(&resp, "omnivore_session=;"));
    assert!(has_set_cookie_matching(&resp, "omnivore_csrf=;"));
    assert!(db.get_session(&session.id).await.unwrap().is_none());
}

#[tokio::test]
async fn require_login_to_view_fails_closed_without_oauth_and_enforces_with_oauth() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "sec-proj".into(),
        name: "Secret Project".into(),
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

    // Case A: require_login_to_view=true WITHOUT OAuth -> fail closed (503) across
    // read pages, read APIs, admin settings, and project settings (never fail open!).
    let misconfigured = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: None,
            require_login_to_view: true,
            require_api_key: false,
            admin_users: vec![],
            github_org: None,
            allowed_users: vec![],
        },
    );
    for (method, uri) in [
        ("GET", "/"),
        ("GET", "/api/v1/projects"),
        ("GET", "/settings"),
        ("POST", "/settings/api-keys"),
        ("GET", "/projects/sec-proj/settings"),
    ] {
        let resp = misconfigured
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {uri} must fail closed with 503 when login-to-view is set without OAuth"
        );
    }
    // Machine endpoints (/api/v1/webhooks, /mcp, hotspots.md) must also fail
    // closed with 401 when require_login_to_view=true and OAuth is unset.
    for (method, uri, body_bytes) in [
        ("GET", "/api/v1/webhooks", &b""[..]),
        (
            "POST",
            "/api/v1/webhooks",
            &br#"{"project_id":"sec-proj","name":"x","url":"https://example.com/hook","events":"all"}"#[..],
        ),
        ("DELETE", "/api/v1/webhooks/nonexistent", &b""[..]),
        (
            "POST",
            "/mcp",
            &br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#[..],
        ),
        ("GET", "/api/v1/projects/sec-proj/hotspots.md", &b""[..]),
    ] {
        let resp = misconfigured
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body_bytes.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri} must fail closed with 401 when login-to-view is set without OAuth"
        );
    }
    // Health endpoint stays reachable for load balancers.
    let health = misconfigured
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    // Case B: require_login_to_view=true WITH OAuth.
    let mut locked_policy = oauth_policy();
    locked_policy.require_login_to_view = true;
    let locked = build_router_with_policy(db.clone(), locked_policy);

    // Browser Accept: text/html -> 303 redirect to /auth/login
    let resp = locked
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/auth/login");

    // HTMX partial request -> 401 (not HTML login page swapped into fragment)
    let resp = locked
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::ACCEPT, "text/html")
                .header("HX-Request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // API client -> 401
    let resp = locked
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects")
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Authenticated session -> 200
    let session = db.create_session("viewer", "tok", None).await.unwrap();
    let resp = locked
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects")
                .header(header::COOKIE, format!("omnivore_session={}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn admin_project_write_org_cache_and_csrf_guards() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "linked-proj".into(),
        name: "Linked".into(),
        description: None,
        github_repo: Some("acme/app".into()),
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    })
    .await
    .unwrap();
    db.create_project(&CreateProject {
        id: "unlinked-proj".into(),
        name: "Unlinked".into(),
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

    let app = build_router_with_policy(db.clone(), oauth_policy());

    // Unauthenticated GET with text/html -> 303; POST -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/settings")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("default_line_threshold=80"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Non-admin user gets 403 on /settings and unlinked project settings.
    let bob_sess = db.create_session("bob", "tok", None).await.unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .header(header::COOKIE, format!("omnivore_session={}", bob_sess.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/unlinked-proj/settings")
                .header(header::COOKIE, format!("omnivore_session={}", bob_sess.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Cached repo permissions: read -> 403, write -> 200.
    db.cache_permission("bob", "acme/app", "read")
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/linked-proj/settings")
                .header(header::COOKIE, format!("omnivore_session={}", bob_sess.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    db.cache_permission("bob", "acme/app", "write")
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/linked-proj/settings")
                .header(header::COOKIE, format!("omnivore_session={}", bob_sess.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, private"
    );

    // Case-insensitive admin ("alice" matches "Alice") gets /settings + CSRF token.
    let alice_sess = db.create_session("alice", "tok", None).await.unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .header(
                    header::COOKIE,
                    format!("omnivore_session={}", alice_sess.id),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let csrf = extract_cookie(&resp, "omnivore_csrf").unwrap();

    // POST /settings without CSRF -> 403; with valid CSRF -> 303.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/settings")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!("omnivore_session={}; omnivore_csrf={csrf}", alice_sess.id),
                )
                .body(Body::from("default_line_threshold=85"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/settings")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!("omnivore_session={}; omnivore_csrf={csrf}", alice_sess.id),
                )
                .body(Body::from(format!(
                    "csrf_token={csrf}&default_line_threshold=85"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    // Org-based admin resolution using cached org:<org> role.
    let org_app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: oauth_policy().oauth,
            require_login_to_view: false,
            require_api_key: false,
            admin_users: vec![],
            github_org: Some("acme".into()),
            allowed_users: vec![],
        },
    );
    let carol = db.create_session("carol", "tok", None).await.unwrap();
    let dave = db.create_session("dave", "tok", None).await.unwrap();
    db.cache_permission("carol", "org-v2:acme", "admin")
        .await
        .unwrap();
    db.cache_permission("dave", "org-v2:acme", "member")
        .await
        .unwrap();

    let resp = org_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .header(header::COOKIE, format!("omnivore_session={}", carol.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = org_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .header(header::COOKIE, format!("omnivore_session={}", dave.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn api_auth_enforces_require_api_key_strict_authorization_and_oauth_webhook_guard() {
    let db = test_db().await;

    // 1. OMNIVORE_REQUIRE_API_KEY=true with zero keys in DB fails closed on all machine endpoints.
    let strict_app = build_router_with_policy(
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
    let ingest_req = Request::builder()
        .method("POST")
        .uri("/api/v1/ingest/coverage?format=lcov&project_id=p1")
        .body(Body::from("SF:a.rs\nDA:1,1\nend_of_record\n"))
        .unwrap();
    assert_eq!(
        strict_app
            .clone()
            .oneshot(ingest_req)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let create_proj_req = Request::builder()
        .method("POST")
        .uri("/api/v1/projects")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"id":"p1","name":"P1"}"#))
        .unwrap();
    assert_eq!(
        strict_app
            .clone()
            .oneshot(create_proj_req)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let mcp_req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        ))
        .unwrap();
    assert_eq!(
        strict_app.clone().oneshot(mcp_req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // 2. Open mode rejects malformed Authorization headers instead of silently ignoring them.
    let open_app = build_router_with_policy(db.clone(), AuthPolicy::default());
    for bad_auth in ["Basic dXNlcjpwYXNz", "Bearer a b", "Bearer"] {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/projects")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, bad_auth)
            .body(Body::from(r#"{"id":"p1","name":"P1"}"#))
            .unwrap();
        assert_eq!(
            open_app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "malformed Authorization '{bad_auth}' must be rejected even in open mode"
        );
    }

    // 3. Webhook API fails closed when OAuth is enabled even with zero keys.
    let oauth_app = build_router_with_policy(db.clone(), oauth_policy());
    let resp = oauth_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/webhooks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 4. Case-insensitive `Authorization: bearer <key>` succeeds and uses 12-char prefix.
    let created_key = db.create_api_key("ci", None).await.unwrap();
    assert_eq!(created_key.key_prefix.len(), 12);
    let resp = strict_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("bearer {}", created_key.key))
                .body(Body::from(r#"{"id":"p1","name":"P1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn file_source_fragment_checks_oauth_repo_perms_escapes_html_and_renders_badges() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "src-proj".into(),
        name: "Source Proj".into(),
        description: None,
        github_repo: Some("acme/src".into()),
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    })
    .await
    .unwrap();

    let snap = make_snapshot(
        "s1",
        "src-proj",
        "JVM_UNIT",
        "kover",
        2.0 / 3.0,
        2,
        3,
        Utc::now(),
        vec![FileCoverage {
            path: "src/main.rs".into(),
            line_rate: 2.0 / 3.0,
            branch_rate: 0.0,
            branches_covered: 0,
            branches_total: 0,
            lines: vec![
                LineCoverage {
                    line_number: 1,
                    hit_count: 5,
                },
                LineCoverage {
                    line_number: 2,
                    hit_count: 1,
                },
                LineCoverage {
                    line_number: 3,
                    hit_count: 0,
                },
            ],
            source_content: None,
        }],
    );
    db.insert_snapshot(&snap).await.unwrap();
    db.cache_source(
        "acme/src",
        "src/main.rs",
        "abcdef1234567890",
        "let x = \"<script>alert(1)</script>\";\nlet y = 1;\nlet z = 0;\n",
    )
    .await
    .unwrap();

    let app = build_router_with_policy(db.clone(), oauth_policy());

    // Unauthenticated under OAuth -> 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/src-proj/files/src/main.rs?target=JVM_UNIT&source=kover")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Authenticated without repo access -> 403.
    let bob = db.create_session("bob", "tok", None).await.unwrap();
    db.cache_permission("bob", "acme/src", "none")
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/src-proj/files/src/main.rs?target=JVM_UNIT&source=kover")
                .header(header::COOKIE, format!("omnivore_session={}", bob.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Authenticated with read access -> 200, Cache-Control: no-store, escaped source, badges.
    db.cache_permission("bob", "acme/src", "read")
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/source/src-proj/files/src/main.rs?target=JVM_UNIT&source=kover")
                .header(header::COOKIE, format!("omnivore_session={}", bob.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, private"
    );
    let html = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(
        html.contains("5&times;"),
        "multi-hit line should render 5× badge"
    );
    assert!(
        html.contains("&check;"),
        "1-hit line should render check badge"
    );
    assert!(html.contains("&times;"), "0-hit line should render × badge");
}

#[tokio::test]
async fn settings_ui_forms_cover_tags_api_keys_webhooks_and_project_delete() {
    let db = test_db().await;
    db.create_project(&CreateProject {
        id: "ui-proj".into(),
        name: "UI Proj".into(),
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

    // Save project tags (trimmed and normalized).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/projects/ui-proj/tags")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("tags=+backend+%2C++%2C+rust+"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        db.get_project("ui-proj")
            .await
            .unwrap()
            .unwrap()
            .tags
            .as_deref(),
        Some("backend, rust")
    );

    // Create & delete global API key via UI form (no-store header on key reveal page!).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/settings/api-keys")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("name=GlobalKey"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, private"
    );
    let global_keys = db.list_api_keys(None).await.unwrap();
    assert_eq!(global_keys.len(), 1);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/settings/api-keys/{}/delete", global_keys[0].id))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(db.list_api_keys(None).await.unwrap().is_empty());

    // Create & delete project API key via UI form.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/projects/ui-proj/api-keys")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("name=ProjKey"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, private"
    );
    let proj_keys = db.list_api_keys(Some("ui-proj")).await.unwrap();
    assert_eq!(proj_keys.len(), 1);

    // Create global and project webhooks via UI form.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/settings/webhooks")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "name=GlobalHook&url=https%3A%2F%2Fhooks.example.com%2Fabc%2Fsecret&format=slack&events=gate_failed",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let ghooks = db.list_webhooks(None).await.unwrap();
    assert_eq!(ghooks.len(), 1);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/settings/webhooks/{}/delete", ghooks[0].id))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(db.list_webhooks(None).await.unwrap().is_empty());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/projects/ui-proj/webhooks")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    "name=ProjHook&url=https%3A%2F%2Fhooks.example.com%2Fp%2Ftok&format=discord",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(db.list_webhooks(Some("ui-proj")).await.unwrap().len(), 1);

    // Delete project via UI form cascades keys and webhooks.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/projects/ui-proj/delete")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(db.get_project("ui-proj").await.unwrap().is_none());
    assert!(db.list_api_keys(Some("ui-proj")).await.unwrap().is_empty());
    assert!(db.list_webhooks(Some("ui-proj")).await.unwrap().is_empty());
}

#[tokio::test]
async fn export_multi_series_current_baseline_alignment_and_isolation() {
    let db = test_db().await;
    for pid in ["exp-a", "exp-other"] {
        db.create_project(&CreateProject {
            id: pid.into(),
            name: pid.into(),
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
    }

    let t1 = Utc::now() - Duration::hours(4);
    let t2 = Utc::now() - Duration::hours(2);
    let t3 = Utc::now();

    // Series A has t1 (50%), t2 (75%), t3 (90%).
    // Series B has t1 (40%) and t2 (80%).
    // Other project has its own snapshot that must be ignored on cross-project query.
    db.insert_snapshot(&make_snapshot(
        "a-t1",
        "exp-a",
        "JVM_UNIT",
        "kover",
        0.50,
        50,
        100,
        t1,
        vec![],
    ))
    .await
    .unwrap();
    db.insert_snapshot(&make_snapshot(
        "a-t2",
        "exp-a",
        "JVM_UNIT",
        "kover",
        0.75,
        75,
        100,
        t2,
        vec![],
    ))
    .await
    .unwrap();
    db.insert_snapshot(&make_snapshot(
        "a-t3",
        "exp-a",
        "JVM_UNIT",
        "kover",
        0.90,
        90,
        100,
        t3,
        vec![],
    ))
    .await
    .unwrap();
    db.insert_snapshot(&make_snapshot(
        "b-t1",
        "exp-a",
        "RUST_UNIT",
        "llvm-cov",
        0.40,
        40,
        100,
        t1,
        vec![],
    ))
    .await
    .unwrap();
    db.insert_snapshot(&make_snapshot(
        "b-t2",
        "exp-a",
        "RUST_UNIT",
        "llvm-cov",
        0.80,
        80,
        100,
        t2,
        vec![],
    ))
    .await
    .unwrap();
    db.insert_snapshot(&make_snapshot(
        "other-1",
        "exp-other",
        "JVM_UNIT",
        "kover",
        0.10,
        10,
        100,
        t1,
        vec![],
    ))
    .await
    .unwrap();

    let app = build_router(db.clone());

    // Pick current=a-t2, baseline=a-t1 -> JVM_UNIT delta = +0.25, RUST_UNIT delta = +0.40.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/exp-a/export/report?format=json&current=a-t2&baseline=a-t1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let targets = json["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    let jvm = targets.iter().find(|t| t["target"] == "JVM_UNIT").unwrap();
    let rust = targets.iter().find(|t| t["target"] == "RUST_UNIT").unwrap();
    assert!((jvm["lineRate"].as_f64().unwrap() - 0.75).abs() < 1e-6);
    assert!((jvm["lineDelta"].as_f64().unwrap() - 0.25).abs() < 1e-6);
    assert!((rust["lineRate"].as_f64().unwrap() - 0.80).abs() < 1e-6);
    assert!((rust["lineDelta"].as_f64().unwrap() - 0.40).abs() < 1e-6);

    // Self-comparison (current == baseline) filters baseline out -> no delta.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/exp-a/export/report?format=json&current=a-t2&baseline=a-t2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let jvm = json["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["target"] == "JVM_UNIT")
        .unwrap();
    assert!(jvm["lineDelta"].is_null());

    // Cross-project baseline snapshot ID is ignored (no data leak).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/projects/exp-a/export/report?format=json&baseline=other-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(json["baseline"].is_null());
}

#[tokio::test]
async fn security_headers_compression_static_cache_cors_health_503_and_maintenance_shutdown() {
    let db = test_db().await;
    let app = build_router(db.clone());

    // 1. Security headers + gzip compression on static asset with Cache-Control.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/static/style.css")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=3600"
    );
    assert_eq!(
        resp.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    assert_eq!(resp.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
    assert_eq!(
        resp.headers().get("cross-origin-opener-policy").unwrap(),
        "same-origin"
    );
    assert_eq!(
        resp.headers().get("permissions-policy").unwrap(),
        "camera=(), microphone=(), geolocation=()"
    );

    // 1b. /embed/{project_id}/trend allows documented iframe embedding (sandbox + frame-ancestors *, no X-Frame-Options: DENY).
    db.create_project(&CreateProject {
        id: "embed-proj".into(),
        name: "Embed Proj".into(),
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
    let embed_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/embed/embed-proj/trend")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(embed_resp.status(), StatusCode::OK);
    let embed_csp = embed_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(embed_csp.contains("frame-ancestors *"), "got {embed_csp}");
    assert!(embed_csp.contains("sandbox"), "got {embed_csp}");
    assert!(
        embed_resp.headers().get(header::X_FRAME_OPTIONS).is_none(),
        "embed SVG must not send X-Frame-Options: DENY"
    );

    // 1c. POST /mcp > 64 KiB returns a spec-compliant JSON-RPC 2.0 413 error,
    // and disallowed Origin is rejected with 403 before reading the body.
    let huge_mcp_body = vec![b' '; 70 * 1024];
    let bad_origin = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::ORIGIN, "https://evil.example.com")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(huge_mcp_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    let too_large = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(huge_mcp_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let rpc_err: serde_json::Value =
        serde_json::from_slice(&too_large.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(rpc_err["jsonrpc"], "2.0");
    assert_eq!(rpc_err["error"]["code"], -32600);
    assert!(
        rpc_err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("too large")
    );

    // 2. CORS helper verifies Access-Control-Allow-Origin for empty, wildcard, and explicit origin lists.
    for (cfg, req_origin, expected_acao) in [
        ("", "https://a.example.com", None),
        ("*", "https://any.example.com", Some("*")),
        (
            "https://a.example.com, https://b.example.com, bad\norigin",
            "https://b.example.com",
            Some("https://b.example.com"),
        ),
        (
            "https://a.example.com, https://b.example.com",
            "https://evil.example.com",
            None,
        ),
    ] {
        let cors_app = axum::Router::new()
            .route("/ping", axum::routing::get(|| async { "ok" }))
            .layer(cors_layer_from_value(cfg));
        let resp = cors_app
            .oneshot(
                Request::builder()
                    .uri("/ping")
                    .header(header::ORIGIN, req_origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let actual = resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok());
        assert_eq!(
            actual, expected_acao,
            "cors cfg={cfg:?} origin={req_origin:?}"
        );
    }

    // 3. Maintenance task exits promptly when shutdown watch flips to true.
    let (tx, rx) = tokio::sync::watch::channel(false);
    let handle = maintenance::spawn_with_shutdown(db.clone(), rx);
    tx.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), handle)
        .await
        .expect("maintenance loop should exit promptly on shutdown")
        .unwrap();

    // 4. Closing the DB pool causes both /api/v1/health and /health to fail closed with 503.
    db.close().await;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(json["status"], "error");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let html = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Degraded"));
}

#[test]
fn file_tree_handles_absolute_windows_duplicate_nan_and_weighted_deltas_without_crashing() {
    let mk = |path: &str, lr: f64, br: f64, bc: i64, bt: i64, lines: &[(i32, i64)]| FileCoverage {
        path: path.into(),
        line_rate: lr,
        branch_rate: br,
        branches_covered: bc,
        branches_total: bt,
        lines: lines
            .iter()
            .map(|&(line_number, hit_count)| LineCoverage {
                line_number,
                hit_count,
            })
            .collect(),
        source_content: None,
    };

    // Regression for P0 stack overflow: multiple leading-slash absolute paths.
    let abs_files = vec![
        mk("/home/app/a.rs", 1.0, 0.0, 0, 0, &[(1, 1)]),
        mk("/usr/lib/b.rs", 0.5, 0.0, 0, 0, &[(1, 1), (2, 0)]),
        mk("/root.rs", 0.0, 0.0, 0, 0, &[(1, 0)]),
        mk("//home//app//a.rs", 0.0, 0.0, 0, 0, &[(1, 0)]), // duplicate normalized path
        mk("///", 0.0, 0.0, 0, 0, &[]),                     // empty segments skipped
    ];
    let tree = build_file_tree(&abs_files, &HashMap::new());
    // Expect two dirs (`home/app`, `usr/lib`) and one sorted root file (`root.rs`), no duplicate counting.
    assert_eq!(tree.len(), 3);
    assert!(tree[0].is_dir && tree[0].name == "home/app" && tree[0].file_count == 1);
    assert!(tree[1].is_dir && tree[1].name == "usr/lib" && tree[1].file_count == 1);
    assert!(!tree[2].is_dir && tree[2].name == "root.rs");

    // Windows backslashes + normalized prev_rates lookup + non-diluting branchless deltas + NaN guard.
    let win_files = vec![
        mk(r"src\pkg\Branched.cs", 1.0, 1.0, 2, 2, &[(1, 1), (2, 1)]),
        mk(r"src\pkg\Straight1.cs", 1.0, 0.0, 0, 0, &[(1, 1)]),
        mk(
            r"src\pkg\Straight2.cs",
            f64::NAN,
            f64::INFINITY,
            0,
            0,
            &[(1, 0)],
        ),
    ];
    let mut prev = HashMap::new();
    prev.insert("src/pkg/Branched.cs".to_string(), (0.5, 0.5));
    prev.insert("src/pkg/Straight1.cs".to_string(), (1.0, 0.0));
    prev.insert("src/pkg/Straight2.cs".to_string(), (0.0, 0.0));

    let tree = build_file_tree(&win_files, &prev);
    assert_eq!(tree.len(), 1);
    let pkg = &tree[0];
    assert_eq!(pkg.name, "src/pkg");
    assert!(pkg.line_rate.is_finite());
    assert!(pkg.branch_rate.is_finite());
    // Branchless Straight1/Straight2 must NOT dilute Branched.cs's +0.50 branch delta!
    assert!((pkg.branch_delta.unwrap() - 0.50).abs() < 1e-6);
    // Leaves sorted alphabetically: Branched.cs, Straight1.cs, Straight2.cs.
    let leaf_names: Vec<&str> = pkg.children.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        leaf_names,
        vec!["Branched.cs", "Straight1.cs", "Straight2.cs"]
    );

    // compute_composite hybrid (1 target with file data + 1 pruned target) omits line_delta,
    // and cross-platform paths (`src\a.rs` vs `./src/a.rs`) union as a single file.
    let make_win = || TargetSnapshot {
        target: "WIN".into(),
        label: "WIN".into(),
        source: "s".into(),
        source_label: "".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        lines_covered: 1,
        lines_total: 2,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        line_delta: Some(0.1),
        branch_delta: Some(0.0),
        files: vec![mk(r"src\a.rs", 0.5, 0.0, 0, 0, &[(1, 1), (2, 0)])],
        file_tree: vec![],
        trend: vec![],
    };
    let t_posix = TargetSnapshot {
        target: "POSIX".into(),
        label: "POSIX".into(),
        source: "s".into(),
        source_label: "".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        lines_covered: 1,
        lines_total: 2,
        branches_covered: 0,
        branches_total: 0,
        file_count: 1,
        line_delta: Some(0.1),
        branch_delta: Some(0.0),
        files: vec![mk("./src/a.rs", 0.5, 0.0, 0, 0, &[(1, 0), (2, 1)])],
        file_tree: vec![],
        trend: vec![],
    };
    let union_comp = compute_composite(&[make_win(), t_posix]).unwrap();
    assert_eq!(union_comp.file_count, 1);
    assert_eq!(union_comp.lines_covered, 2);
    assert_eq!(union_comp.lines_total, 2);
    assert!(union_comp.lines_are_union);
    assert!(union_comp.line_delta.is_none());

    let t_pruned = TargetSnapshot {
        target: "PRUNED".into(),
        label: "PRUNED".into(),
        source: "s".into(),
        source_label: "".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        lines_covered: 5,
        lines_total: 10,
        branches_covered: 0,
        branches_total: 0,
        file_count: 2,
        line_delta: Some(0.2),
        branch_delta: Some(0.0),
        files: vec![],
        file_tree: vec![],
        trend: vec![],
    };
    let hybrid_comp = compute_composite(&[make_win(), t_pruned]).unwrap();
    assert!(!hybrid_comp.lines_are_union);
    assert!(
        hybrid_comp.line_delta.is_none(),
        "hybrid union+pruned composite must omit line_delta"
    );
}
