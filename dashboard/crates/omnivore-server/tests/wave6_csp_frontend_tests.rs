use axum::body::Body;
use chrono::Utc;
use http_body_util::BodyExt;
use hyper::{Request, StatusCode};
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::project::CreateProject;
use omnivore_core::storage::Database;
use omnivore_server::build_router;
use serde_json::{Value, json};
use tower::ServiceExt;

fn make_project(id: &str, name: &str) -> CreateProject {
    CreateProject {
        id: id.into(),
        name: name.into(),
        description: None,
        github_repo: None,
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    }
}

async fn test_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

async fn send_full(
    db: Database,
    mut req: Request<Body>,
) -> (StatusCode, hyper::HeaderMap, Vec<u8>) {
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
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn ingest_sample(
    db: &Database,
    project_id: &str,
    target: &str,
    source: &str,
    commit_sha: &str,
    path: &str,
    source_content: Option<&str>,
) -> String {
    let mut file_obj = json!({
        "path": path,
        "lineRate": 0.75,
        "branchRate": 0.5,
        "lines": [
            {"lineNumber": 1, "hitCount": 2},
            {"lineNumber": 2, "hitCount": 0}
        ],
        "branchesCovered": 1,
        "branchesTotal": 2
    });
    if let Some(src) = source_content {
        file_obj["sourceContent"] = json!(src);
    }
    let payload = json!({
        "version": "0.1.0",
        "format": "omnivore",
        "source": source,
        "project": {
            "id": project_id,
            "name": project_id,
            "commitSha": commit_sha,
            "branch": "main",
            "target": target
        },
        "coverage": {
            "lineRate": 0.75,
            "branchRate": 0.5,
            "linesCovered": 1,
            "linesTotal": 2,
            "branchesCovered": 1,
            "branchesTotal": 2
        },
        "files": [file_obj]
    });
    let req = Request::post("/api/v1/ingest/coverage")
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let (status, _, body) = send_full(db.clone(), req).await;
    assert_eq!(status, StatusCode::CREATED);
    let v: Value = serde_json::from_slice(&body).unwrap();
    v["snapshot_id"]
        .as_str()
        .or_else(|| v["id"].as_str())
        .unwrap()
        .to_string()
}

fn assert_strict_csp_and_no_inline_scripts(path: &str, headers: &hyper::HeaderMap, html: &str) {
    let csp = headers
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        csp.contains("script-src 'self';"),
        "{path}: expected strict script-src 'self'; got CSP: {csp}"
    );
    assert!(
        !csp.contains("script-src 'self' 'unsafe-inline'"),
        "{path}: CSP must not allow unsafe-inline scripts: {csp}"
    );

    // Zero inline executable <script> tags: every <script> tag must either have `src=`
    // or be a non-executable `type="application/json"` data island.
    let mut rest = html;
    while let Some(idx) = rest.find("<script") {
        let after = &rest[idx..];
        let tag_end = after.find('>').expect("unclosed <script tag");
        let open_tag = &after[..=tag_end];
        let is_external = open_tag.contains(" src=");
        let is_json_island = open_tag.contains("type=\"application/json\"");
        assert!(
            is_external || is_json_island,
            "{path}: disallowed inline <script> tag found: {open_tag}"
        );
        rest = &after[tag_end + 1..];
    }

    // Zero inline event handler attributes (onclick=, onchange=, oninput=, onsubmit=, etc.)
    for attr in [
        " onclick=",
        " onchange=",
        " oninput=",
        " onsubmit=",
        " onkeydown=",
        " onload=",
        " onerror=",
    ] {
        assert!(
            !html.contains(attr),
            "{path}: disallowed inline handler attribute `{attr}` found"
        );
    }
}

#[tokio::test]
async fn all_html_pages_enforce_strict_csp_with_zero_inline_scripts_and_serve_static_js() {
    let db = test_db().await;
    ingest_sample(
        &db,
        "csp-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "1111111",
        "src/core/App.kt",
        Some("fun main() {}\nprintln(1)\n"),
    )
    .await;
    // Second snapshot so trend chart data island + chart.umd.min.js render.
    ingest_sample(
        &db,
        "csp-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "2222222",
        "src/core/App.kt",
        Some("fun main() {}\nprintln(2)\n"),
    )
    .await;

    let pages = [
        "/",
        "/projects/csp-proj",
        "/projects/csp-proj/files/src/core/App.kt",
        "/projects/csp-proj/settings",
        "/settings",
        "/health",
    ];
    for path in pages {
        let req = Request::get(path).body(Body::empty()).unwrap();
        let (status, headers, body) = send_full(db.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "GET {path} failed");
        let html = String::from_utf8(body).unwrap();
        assert_strict_csp_and_no_inline_scripts(path, &headers, &html);
    }

    // API key creation confirmation page also obeys strict CSP.
    let create_key_req = Request::post("/settings/api-keys")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("name=ci-test-key"))
        .unwrap();
    let (status, headers, body) = send_full(db.clone(), create_key_req).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).unwrap();
    assert_strict_csp_and_no_inline_scripts("/settings/api-keys", &headers, &html);

    // Every extracted JS module is served with 200 OK.
    for asset in [
        "/static/theme-init.js",
        "/static/app.js",
        "/static/projects.js",
        "/static/project_detail.js",
        "/static/file_coverage.js",
        "/static/style.css",
    ] {
        let req = Request::get(asset).body(Body::empty()).unwrap();
        let (status, _, body) = send_full(db.clone(), req).await;
        assert_eq!(status, StatusCode::OK, "GET {asset} failed");
        assert!(!body.is_empty(), "{asset} must not be empty");
    }
}

#[tokio::test]
async fn project_detail_renders_accessible_tree_sort_modal_percents_and_escaped_trend_island() {
    let db = test_db().await;
    db.create_project(&make_project("ui-proj", "UI Proj"))
        .await
        .unwrap();
    // Insert directly into DB to verify defense-in-depth escaping of `</script>`
    // inside the `<script type="application/json" id="trend-data">` data island.
    let xss_target = "unit</script><img src=x>";
    let files_json = serde_json::to_string(&vec![FileCoverage {
        path: "pkg/Service.kt".into(),
        line_rate: 0.75,
        branch_rate: 0.5,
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
        branches_covered: 1,
        branches_total: 2,
        source_content: None,
    }])
    .unwrap();
    for (id, sha, offset) in [("s1", "aaa1111", 0), ("s2", "bbb2222", 60)] {
        db.insert_snapshot(&CoverageSnapshot {
            id: id.into(),
            project_id: "ui-proj".into(),
            commit_sha: Some(sha.into()),
            branch: Some("main".into()),
            target: xss_target.into(),
            source: "kover".into(),
            line_rate: 0.75,
            branch_rate: 0.5,
            lines_covered: 3,
            lines_total: 4,
            branches_covered: 1,
            branches_total: 2,
            file_count: 1,
            created_at: Utc::now() + chrono::Duration::seconds(offset),
            files_json: Some(files_json.clone()),
        })
        .await
        .unwrap();
    }

    let req = Request::get("/projects/ui-proj")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send_full(db.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body).unwrap();
    assert_strict_csp_and_no_inline_scripts("/projects/ui-proj", &headers, &html);

    // File tree accessibility: SSR aria-expanded="false", button controls, and `%` units.
    assert!(html.contains(r#"class="tree-dir-btn" aria-expanded="false""#));
    assert!(html.contains(r#"class="sort-btn" data-sort-col="line""#));
    assert!(html.contains(r#"class="sort-btn" data-sort-col="branch""#));
    assert!(html.contains("75.0%</span>"));
    assert!(html.contains("50.0%</span>"));

    // Accessible export modal dialog attributes.
    assert!(html.contains(r#"role="dialog" aria-modal="true" aria-labelledby="exportModalTitle""#));

    // Trend JSON data island escapes `</script>` so HTML parser cannot break out.
    assert!(html.contains(r#"<script type="application/json" id="trend-data">"#));
    assert!(!html.contains("unit</script>"));
    assert!(html.contains(r"unit\u003c/script\u003e"));
}

#[tokio::test]
async fn export_report_enforces_no_store_returns_404_on_invalid_or_cross_project_current_and_uses_picked_metadata()
 {
    let db = test_db().await;
    let snap_old = ingest_sample(
        &db,
        "exp-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "0000aaa",
        "src/A.kt",
        None,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let snap_new = ingest_sample(
        &db,
        "exp-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "9999fff",
        "src/A.kt",
        None,
    )
    .await;
    let other_proj_snap = ingest_sample(
        &db,
        "other-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "1234abc",
        "src/B.kt",
        None,
    )
    .await;

    // Nonexistent ?current= returns 404 (not silent fallback to latest).
    let req_missing =
        Request::get("/projects/exp-proj/export/report?format=json&current=does-not-exist")
            .body(Body::empty())
            .unwrap();
    let (status, _, _) = send_full(db.clone(), req_missing).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cross-project ?current= returns 404.
    let req_cross = Request::get(format!(
        "/projects/exp-proj/export/report?format=json&current={other_proj_snap}"
    ))
    .body(Body::empty())
    .unwrap();
    let (status, _, _) = send_full(db.clone(), req_cross).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Explicit ?current= and ?baseline= returns 200 with Cache-Control: no-store
    // and report.current reflecting the explicitly picked snapshot metadata.
    let req_ok = Request::get(format!(
        "/projects/exp-proj/export/report?format=json&current={snap_new}&baseline={snap_old}"
    ))
    .body(Body::empty())
    .unwrap();
    let (status, headers, body) = send_full(db.clone(), req_ok).await;
    assert_eq!(status, StatusCode::OK);
    let cc = headers
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        cc.contains("no-store"),
        "export report must set Cache-Control: no-store, got: {cc}"
    );
    let report: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(report["current"]["commitSha"], "9999fff");
    assert_eq!(report["baseline"]["commitSha"], "0000aaa");
}

#[tokio::test]
async fn badge_and_embed_svgs_strip_xml_noncharacters_adapt_ticks_and_singularize_point_count() {
    let db = test_db().await;
    // Project name containing XML 1.0 illegal noncharacters U+FFFE and U+FFFF.
    db.create_project(&make_project("svg-proj", "My\u{FFFE}Proj\u{FFFF}Name"))
        .await
        .unwrap();
    db.insert_snapshot(&CoverageSnapshot {
        id: "svg-s1".into(),
        project_id: "svg-proj".into(),
        commit_sha: Some("abc1234".into()),
        branch: Some("main".into()),
        target: "JVM_UNIT".into(),
        source: "omnivore-agent".into(),
        line_rate: 0.85,
        branch_rate: 0.70,
        lines_covered: 17,
        lines_total: 20,
        branches_covered: 7,
        branches_total: 10,
        file_count: 0,
        created_at: Utc::now(),
        files_json: Some("[]".into()),
    })
    .await
    .unwrap();

    // Badge SVG renders cleanly with role="img" and coverage value.
    let (status, _, body) = send_full(
        db.clone(),
        Request::get("/badge/svg-proj").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let badge_svg = String::from_utf8(body).unwrap();
    assert!(badge_svg.contains(r#"role="img""#));
    assert!(badge_svg.contains("85.0%"));

    // Min height=60 embed: 2 Y-axis ticks (0% and 100%, NO 50%), singular "1 point",
    // role="img", <title>, <clipPath id="hdr">, and stripped noncharacters.
    let (status, _, body) = send_full(
        db.clone(),
        Request::get("/embed/svg-proj/trend?height=60")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let svg60 = String::from_utf8(body).unwrap();
    assert!(!svg60.contains('\u{FFFE}'));
    assert!(!svg60.contains('\u{FFFF}'));
    assert!(svg60.contains(r#"role="img""#));
    assert!(svg60.contains("<title>"));
    assert!(svg60.contains(r#"<clipPath id="hdr">"#));
    assert!(svg60.contains("1 point</text>"));
    assert!(!svg60.contains("1 points"));
    assert!(svg60.contains(">0%</text>"));
    assert!(svg60.contains(">100%</text>"));
    assert!(!svg60.contains(">50%</text>"));

    // Mid height=90 embed: 3 Y-axis ticks (0%, 50%, 100%, NO 25%).
    let (status, _, body) = send_full(
        db.clone(),
        Request::get("/embed/svg-proj/trend?height=90")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let svg90 = String::from_utf8(body).unwrap();
    assert!(svg90.contains(">50%</text>"));
    assert!(!svg90.contains(">25%</text>"));

    // Full height=120 embed: all 5 Y-axis ticks including 25% and 75%.
    let (status, _, body) = send_full(
        db.clone(),
        Request::get("/embed/svg-proj/trend?height=120")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let svg120 = String::from_utf8(body).unwrap();
    assert!(svg120.contains(">25%</text>"));
    assert!(svg120.contains(">75%</text>"));
}

#[tokio::test]
async fn file_coverage_gates_htmx_and_source_placeholder_on_source_availability() {
    let db = test_db().await;
    // Project with NO github_repo and NO embedded source_content.
    ingest_sample(
        &db,
        "nosrc-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "1234567",
        "src/NoSrc.kt",
        None,
    )
    .await;

    let (status, _, body) = send_full(
        db.clone(),
        Request::get("/projects/nosrc-proj/files/src/NoSrc.kt")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html_no_src = String::from_utf8(body).unwrap();
    assert!(!html_no_src.contains("hx-get="));
    assert!(!html_no_src.contains("htmx.min.js"));
    assert!(!html_no_src.contains("source-placeholder"));

    // Project WITH embedded source_content enables lazy HTMX source loading + htmx-config meta.
    ingest_sample(
        &db,
        "src-proj",
        "JVM_UNIT",
        "omnivore-agent",
        "7654321",
        "src/HasSrc.kt",
        Some("fun hi() = 42\n"),
    )
    .await;

    let (status, _, body) = send_full(
        db.clone(),
        Request::get("/projects/src-proj/files/src/HasSrc.kt")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html_with_src = String::from_utf8(body).unwrap();
    assert!(html_with_src.contains("hx-get="));
    assert!(html_with_src.contains("htmx.min.js"));
    assert!(html_with_src.contains(r#"<meta name="htmx-config""#));
    assert!(html_with_src.contains("source-placeholder"));
}
