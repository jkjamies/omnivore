use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use omnivore_core::storage::Database;
use omnivore_server::{AuthPolicy, OAuthConfig, build_router, build_router_with_policy};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tower::ServiceExt;

async fn test_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

fn with_peer(mut req: Request<Body>, ip: Ipv4Addr) -> Request<Body> {
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::new(
            IpAddr::V4(ip),
            44321,
        )));
    req
}

fn extract_cookie(resp: &axum::response::Response, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    for val in resp.headers().get_all(header::SET_COOKIE) {
        if let Ok(s) = val.to_str()
            && let Some(rest) = s.strip_prefix(&prefix)
        {
            return Some(rest.split(';').next().unwrap_or("").to_string());
        }
    }
    None
}

async fn ingest_with_embedded_source(db: &Database, project_id: &str, secret_src: &str) {
    let app = build_router(db.clone());
    let payload = json!({
        "version": "0.1.0",
        "format": "omnivore",
        "project": {
            "id": project_id,
            "name": project_id,
            "commitSha": "abcdef1234567",
            "branch": "main",
            "target": "JVM_UNIT"
        },
        "coverage": {
            "lineRate": 0.5,
            "branchRate": 0.5,
            "linesCovered": 1,
            "linesTotal": 2,
            "branchesCovered": 1,
            "branchesTotal": 2
        },
        "files": [
            {
                "path": "src/Secret.kt",
                "lineRate": 0.5,
                "branchRate": 0.5,
                "lines": [
                    {"lineNumber": 1, "hitCount": 1},
                    {"lineNumber": 2, "hitCount": 0}
                ],
                "branchesCovered": 1,
                "branchesTotal": 2,
                "sourceContent": secret_src
            }
        ]
    });
    let req = with_peer(
        Request::post("/api/v1/ingest/coverage")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap(),
        Ipv4Addr::new(127, 7, 0, 1),
    );
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn latest_api_strips_embedded_source_content_while_source_endpoint_remains_auth_gated() {
    let db = test_db().await;
    let secret_code = "val proprietaryFormula = 42 // TOP_SECRET_SOURCE\nprintln(1)\n";
    ingest_with_embedded_source(&db, "src-leak-proj", secret_code).await;

    let app = build_router(db.clone());

    // 1. GET /api/v1/coverage/{project_id}/latest MUST NOT leak sourceContent.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/api/v1/coverage/src-leak-proj/latest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body_str = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        !body_str.contains("TOP_SECRET_SOURCE"),
        "latest API must strip embedded sourceContent: {body_str}"
    );
    assert!(!body_str.contains("sourceContent"));
    // Coverage metadata and per-line hit counts remain intact.
    let snap: Value = serde_json::from_slice(&body).unwrap();
    let files_raw = snap["files_json"].as_str().unwrap();
    let files: Value = serde_json::from_str(files_raw).unwrap();
    assert_eq!(files[0]["path"], "src/Secret.kt");
    assert_eq!(files[0]["lines"].as_array().unwrap().len(), 2);

    // 2. Under OAuth, /api/v1/source/{project_id}/files/{*path} rejects unauthenticated
    //    callers BEFORE touching DB (401 even for nonexistent projects — no existence oracle).
    let oauth_app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: Some(OAuthConfig {
                client_id: "cid".into(),
                client_secret: "csec".into(),
            }),
            require_login_to_view: false,
            require_api_key: false,
            admin_users: vec!["alice".into()],
            github_org: None,
            allowed_users: vec![],
        },
    );
    let resp = oauth_app
        .clone()
        .oneshot(
            Request::get("/api/v1/source/nonexistent-proj/files/nope.kt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "unauthenticated source lookup must return 401 before DB lookup, not 404"
    );

    // Non-admin random GitHub user cannot read embedded source on an unlinked
    // project when no org/allowlist boundary is configured (403 Forbidden).
    let rando = db.create_session("rando", "tok", None).await.unwrap();
    let resp = oauth_app
        .clone()
        .oneshot(
            Request::get("/api/v1/source/src-leak-proj/files/src/Secret.kt")
                .header(header::COOKIE, format!("omnivore_session={}", rando.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "random GitHub user must be denied embedded source on unlinked project without org/allowlist"
    );

    // Authorized dashboard admin can still read embedded source via /api/v1/source/...
    let alice = db.create_session("alice", "tok", None).await.unwrap();
    let resp = oauth_app
        .clone()
        .oneshot(
            Request::get("/api/v1/source/src-leak-proj/files/src/Secret.kt")
                .header(header::COOKIE, format!("omnivore_session={}", alice.id))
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
    assert!(html.contains("TOP_SECRET_SOURCE"));
}

#[tokio::test]
async fn org_and_allowed_users_scoping_blocks_unauthorized_github_users_across_views_and_hotspots()
{
    let db = test_db().await;
    ingest_with_embedded_source(&db, "priv-proj", "fun secret() = 1\n").await;
    db.set_project_repository("priv-proj", Some("acme/priv-repo"), None)
        .await
        .unwrap();

    // 1. Org-scoped instance (`OMNIVORE_GITHUB_ORG=acme` + `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`)
    let org_app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: Some(OAuthConfig {
                client_id: "cid".into(),
                client_secret: "csec".into(),
            }),
            require_login_to_view: true,
            require_api_key: false,
            admin_users: vec![],
            github_org: Some("acme".into()),
            allowed_users: vec![],
        },
    );

    let member = db.create_session("orgmember", "tok", None).await.unwrap();
    let stranger = db.create_session("stranger", "tok", None).await.unwrap();
    db.cache_permission("orgmember", "org-v2:acme", "member")
        .await
        .unwrap();
    db.cache_permission("orgmember", "acme/priv-repo", "read")
        .await
        .unwrap();
    db.cache_permission("stranger", "org-v2:acme", "none")
        .await
        .unwrap();
    // Even if stranger had a legacy pre-Wave-7 `org:acme -> member` row AND
    // cached repo write permission, org-v2 scoping must block BOTH reads AND project settings!
    db.cache_permission("stranger", "org:acme", "member")
        .await
        .unwrap();
    db.cache_permission("stranger", "acme/priv-repo", "write")
        .await
        .unwrap();

    for path in [
        "/",
        "/api/v1/projects",
        "/api/v1/coverage/priv-proj/latest",
        "/api/v1/projects/priv-proj/hotspots.md",
        "/api/v1/source/priv-proj/files/src/Secret.kt",
    ] {
        let resp_ok = org_app
            .clone()
            .oneshot(with_peer(
                Request::get(path)
                    .header(header::COOKIE, format!("omnivore_session={}", member.id))
                    .body(Body::empty())
                    .unwrap(),
                Ipv4Addr::new(127, 7, 1, 1),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp_ok.status(),
            StatusCode::OK,
            "active org member should access {path}"
        );

        let resp_denied = org_app
            .clone()
            .oneshot(with_peer(
                Request::get(path)
                    .header(header::COOKIE, format!("omnivore_session={}", stranger.id))
                    .body(Body::empty())
                    .unwrap(),
                Ipv4Addr::new(127, 7, 1, 2),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp_denied.status(),
            StatusCode::FORBIDDEN,
            "non-org GitHub user must get 403 on {path}"
        );
    }

    // Org-excluded session must also be denied project-write routes even with cached repo write.
    let resp_write_denied = org_app
        .clone()
        .oneshot(
            Request::get("/projects/priv-proj/settings")
                .header(header::COOKIE, format!("omnivore_session={}", stranger.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp_write_denied.status(),
        StatusCode::FORBIDDEN,
        "org-excluded user must not retain project settings/write access"
    );

    // 2. Allowlist-scoped instance (`OMNIVORE_ALLOWED_USERS=bob`, `OMNIVORE_ADMIN_USERS=alice`)
    let allow_app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: Some(OAuthConfig {
                client_id: "cid".into(),
                client_secret: "csec".into(),
            }),
            require_login_to_view: true,
            require_api_key: false,
            admin_users: vec!["alice".into()],
            github_org: None,
            allowed_users: vec!["bob".into()],
        },
    );
    let bob = db.create_session("Bob", "tok", None).await.unwrap();
    let eve = db.create_session("eve", "tok", None).await.unwrap();

    let resp_bob = allow_app
        .clone()
        .oneshot(
            Request::get("/api/v1/projects")
                .header(header::COOKIE, format!("omnivore_session={}", bob.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bob.status(), StatusCode::OK);

    let resp_eve = allow_app
        .clone()
        .oneshot(
            Request::get("/api/v1/projects")
                .header(header::COOKIE, format!("omnivore_session={}", eve.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_eve.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn csrf_tokens_are_session_bound_and_logout_enforces_body_limit() {
    let db = test_db().await;
    let app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: Some(OAuthConfig {
                client_id: "cid".into(),
                client_secret: "csec".into(),
            }),
            require_login_to_view: false,
            require_api_key: false,
            admin_users: vec!["alice".into()],
            github_org: None,
            allowed_users: vec![],
        },
    );

    let alice = db.create_session("alice", "tok", None).await.unwrap();
    let attacker = db.create_session("attacker", "tok", None).await.unwrap();

    // Attacker legitimately fetches a server-signed CSRF token for THEIR session via /auth/me.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/auth/me")
                .header(header::COOKIE, format!("omnivore_session={}", attacker.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let attacker_csrf = extract_cookie(&resp, "omnivore_csrf").unwrap();

    // Attacker cookie-tosses their validly-signed CSRF token onto victim admin Alice's browser
    // and submits POST /settings -> MUST be rejected with 403 because CSRF is bound to session ID!
    let resp = app
        .clone()
        .oneshot(
            Request::post("/settings")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!(
                        "omnivore_session={}; omnivore_csrf={attacker_csrf}",
                        alice.id
                    ),
                )
                .body(Body::from(format!(
                    "csrf_token={attacker_csrf}&default_line_threshold=10"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "CSRF token bound to attacker's session must be rejected for Alice's session"
    );

    // Same cross-session rejection on POST /auth/logout.
    let resp = app
        .clone()
        .oneshot(
            Request::post("/auth/logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!(
                        "omnivore_session={}; omnivore_csrf={attacker_csrf}",
                        alice.id
                    ),
                )
                .body(Body::from(format!("csrf_token={attacker_csrf}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(db.get_session(&alice.id).await.unwrap().is_some());

    // Alice's own session-bound CSRF token succeeds.
    let resp = app
        .clone()
        .oneshot(
            Request::get("/auth/me")
                .header(header::COOKIE, format!("omnivore_session={}", alice.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alice_csrf = extract_cookie(&resp, "omnivore_csrf").unwrap();
    assert_ne!(alice_csrf, attacker_csrf);

    let resp = app
        .clone()
        .oneshot(
            Request::post("/settings")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!("omnivore_session={}; omnivore_csrf={alice_csrf}", alice.id),
                )
                .body(Body::from(format!(
                    "csrf_token={alice_csrf}&default_line_threshold=85"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    // POST /auth/logout rejects oversized (>64 KiB) payloads with 413.
    let big_body = "x".repeat(70 * 1024);
    let resp = app
        .clone()
        .oneshot(
            Request::post("/auth/logout")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(big_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn oauth_callback_rejects_unsigned_state_and_rate_limits_with_retry_after() {
    let db = test_db().await;
    let app = build_router_with_policy(
        db.clone(),
        AuthPolicy {
            oauth: Some(OAuthConfig {
                client_id: "cid".into(),
                client_secret: "csec".into(),
            }),
            require_login_to_view: false,
            require_api_key: false,
            admin_users: vec!["alice".into()],
            github_org: None,
            allowed_users: vec![],
        },
    );

    // 1. /auth/login issues a 3-part signed state (<64-hex>.<ts>.<32-hex>).
    let resp = app
        .clone()
        .oneshot(with_peer(
            Request::get("/auth/login").body(Body::empty()).unwrap(),
            Ipv4Addr::new(127, 7, 2, 1),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    let state = extract_cookie(&resp, "omnivore_oauth_state").unwrap();
    let parts: Vec<&str> = state.split('.').collect();
    assert_eq!(parts.len(), 3, "state must be <rand>.<ts>.<sig>: {state}");
    assert_eq!(parts[0].len(), 64);
    assert!(parts[1].parse::<i64>().is_ok());
    assert_eq!(parts[2].len(), 32);

    // 2. An attacker tossing an unsigned state cookie matching ?state= is rejected with 400
    //    WITHOUT ever hitting GitHub's token endpoint!
    let resp = app
        .clone()
        .oneshot(with_peer(
            Request::get("/auth/callback?code=fake&state=attacker-tossed-state")
                .header(header::COOKIE, "omnivore_oauth_state=attacker-tossed-state")
                .body(Body::empty())
                .unwrap(),
            Ipv4Addr::new(127, 7, 2, 2),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 3. Flooding /auth/callback from one IP hits 429 with Retry-After header.
    let flood_ip = Ipv4Addr::new(127, 7, 2, 99);
    let mut saw_429 = false;
    for _ in 0..35 {
        let resp = app
            .clone()
            .oneshot(with_peer(
                Request::get("/auth/callback?code=x&state=y")
                    .body(Body::empty())
                    .unwrap(),
                flood_ip,
            ))
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            let ra = resp
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            assert!(ra >= 1, "429 must include numeric Retry-After >= 1");
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "expected /auth/callback to rate limit with 429");
}

#[tokio::test]
async fn mcp_rate_limits_before_auth_and_buckets_are_isolated_across_subsystems() {
    let db = test_db().await;
    ingest_with_embedded_source(&db, "rl-proj", "fun x() = 1\n").await;
    let app = build_router_with_policy(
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

    // 1. Hammer POST /mcp with invalid credentials from one IP -> hits 429 (with Retry-After)
    //    instead of staying 401 forever (proving rate limit runs BEFORE DB auth!).
    let mcp_ip = Ipv4Addr::new(127, 7, 3, 50);
    let mut saw_mcp_429 = false;
    for _ in 0..65 {
        let resp = app
            .clone()
            .oneshot(with_peer(
                Request::post("/mcp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("X-API-Key", "invalid-key")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
                    ))
                    .unwrap(),
                mcp_ip,
            ))
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            let ra = resp
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            assert!(ra >= 1);
            saw_mcp_429 = true;
            break;
        }
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(
        saw_mcp_429,
        "POST /mcp must rate limit invalid keys pre-auth"
    );

    // 2. Even though `mcp_ip` is rate-limited on MCP, its Ingest bucket is completely isolated
    //    (so hitting ingest returns 401 auth failure, NOT 429!).
    let resp = app
        .clone()
        .oneshot(with_peer(
            Request::post("/api/v1/ingest/coverage")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
            mcp_ip,
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "exhausting MCP rate limit must not bleed into Ingest rate-limit bucket"
    );
}

#[tokio::test]
async fn read_json_capped_accepts_small_payload_and_rejects_oversized_payload() {
    let router = axum::Router::new()
        .route("/small", axum::routing::get(|| async { r#"{"ok":true}"# }))
        .route(
            "/big",
            axum::routing::get(|| async { format!(r#"{{"pad":"{}"}}"#, "a".repeat(2048)) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = omnivore_core::http_client();
    let small_resp = client
        .get(format!("http://{addr}/small"))
        .send()
        .await
        .unwrap();
    let parsed: Value = omnivore_core::read_json_capped(small_resp, 1024)
        .await
        .unwrap();
    assert_eq!(parsed["ok"], true);

    let big_resp = client
        .get(format!("http://{addr}/big"))
        .send()
        .await
        .unwrap();
    let err = omnivore_core::read_json_capped::<Value>(big_resp, 512)
        .await
        .unwrap_err();
    assert!(
        err.contains("limit"),
        "oversized response must be rejected by cap, got: {err}"
    );

    srv.abort();
}
