use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use omnivore_core::storage::Database;
use omnivore_server::build_router;
use omnivore_server::cli::{Command, apply_ci_defaults, parse_args_with_env};
use serde_json::Value;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tower::ServiceExt;

async fn test_db() -> Database {
    Database::new("sqlite::memory:").await.unwrap()
}

fn with_peer(mut req: Request<Body>, ip: Ipv4Addr) -> Request<Body> {
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::new(
            IpAddr::V4(ip),
            44322,
        )));
    req
}

#[test]
fn cli_empty_optional_flags_normalize_to_none_and_fall_back_to_ci_defaults() {
    let cmd = parse_args_with_env(
        [
            "upload",
            "--server",
            "https://omnivore.example.com",
            "--project",
            "my-app",
            "--project-name",
            "   ",
            "--file",
            "report.xml",
            "--format",
            "",
            "--api-key",
            " ",
            "--github-token",
            "",
            "--branch",
            "",
            "--commit",
            "  ",
            "--github-repo",
            "",
            "--pr",
            "  ",
            "--base-branch",
            "",
        ],
        |_| None,
    )
    .expect("empty optional flags should parse cleanly");

    let Command::Upload(mut args) = cmd else {
        panic!("expected Command::Upload");
    };
    assert_eq!(args.project_name, None);
    assert_eq!(args.format, None);
    assert_eq!(args.api_key, None);
    assert_eq!(args.github_token, None);
    assert_eq!(args.branch, None);
    assert_eq!(args.commit_sha, None);
    assert_eq!(args.github_repo, None);
    assert_eq!(args.pr_number, None);
    assert_eq!(args.base_branch, None);

    // CI auto-detection should populate all unset fields cleanly.
    let env_map: HashMap<&str, &str> = HashMap::from([
        ("OMNIVORE_API_KEY", "test-key"),
        ("OMNIVORE_GITHUB_TOKEN", "gh-tok"),
        ("GITHUB_HEAD_REF", "feat/wave8"),
        ("GITHUB_SHA", "0123456789abcdef"),
        ("GITHUB_REPOSITORY", "owner/repo"),
        ("GITHUB_BASE_REF", "main"),
        ("BUILDKITE_PULL_REQUEST", "42"),
    ]);
    apply_ci_defaults(&mut args, |k| env_map.get(k).map(|v| (*v).to_string()));

    assert_eq!(args.api_key.as_deref(), Some("test-key"));
    assert_eq!(args.github_token.as_deref(), Some("gh-tok"));
    assert_eq!(args.branch.as_deref(), Some("feat/wave8"));
    assert_eq!(args.commit_sha.as_deref(), Some("0123456789abcdef"));
    assert_eq!(args.github_repo.as_deref(), Some("owner/repo"));
    assert_eq!(args.base_branch.as_deref(), Some("main"));
    assert_eq!(args.pr_number, Some(42));
}

#[test]
fn cli_invalid_non_empty_pr_number_still_errors() {
    for bad in ["0", "not-a-number", "-5"] {
        let err = parse_args_with_env(
            [
                "upload",
                "--server",
                "https://omnivore.example.com",
                "--project",
                "my-app",
                "--file",
                "report.xml",
                "--pr",
                bad,
            ],
            |_| None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("--pr"),
            "expected --pr error for '{bad}', got: {err}"
        );
    }
}

#[tokio::test]
async fn ingest_empty_format_param_auto_detects_bom_prefixed_reports() {
    let db = test_db().await;
    let app = build_router(db);

    // 1. BOM-prefixed Omnivore JSON with `?format=` (empty)
    let bom_omni = "\u{feff}{\
        \"version\":\"0.1.0\",\
        \"format\":\"omnivore\",\
        \"project\":{\"id\":\"bom-omni-http\",\"name\":\"BOM Omni HTTP\",\"target\":\"JVM_UNIT\"},\
        \"coverage\":{\"lineRate\":0.5,\"branchRate\":0.0,\"linesCovered\":1,\"linesTotal\":2,\"branchesCovered\":0,\"branchesTotal\":0,\"filesCount\":1},\
        \"files\":[{\"path\":\"src/App.kt\",\"lineRate\":0.5,\"branchRate\":0.0,\"lines\":[{\"lineNumber\":1,\"hitCount\":1},{\"lineNumber\":2,\"hitCount\":0}]}]\
    }";
    let req = with_peer(
        Request::builder()
            .method("POST")
            .uri("/api/v1/ingest/coverage?format=")
            .body(Body::from(bom_omni))
            .unwrap(),
        Ipv4Addr::new(10, 8, 0, 1),
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["project_id"], "bom-omni-http");
    assert_eq!(json["format"], "Omnivore");

    // 2. BOM-prefixed Python coverage.py JSON with `?format=%20%20` (whitespace-only)
    let bom_py = "\u{feff}{\
        \"meta\":{\"format\":3},\
        \"files\":{\"pkg/mod.py\":{\"executed_lines\":[1,2,3],\"missing_lines\":[4],\"summary\":{\"covered_lines\":3,\"num_statements\":4,\"num_branches\":0,\"covered_branches\":0}}},\
        \"totals\":{\"covered_lines\":3,\"num_statements\":4,\"num_branches\":0,\"covered_branches\":0}\
    }";
    let req = with_peer(
        Request::builder()
            .method("POST")
            .uri("/api/v1/ingest/coverage?format=%20%20&project_id=bom-py-http&branch=main")
            .body(Body::from(bom_py))
            .unwrap(),
        Ipv4Addr::new(10, 8, 0, 2),
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["project_id"], "bom-py-http");
    assert_eq!(json["format"], "PythonCoverage");
    assert!((json["line_rate"].as_f64().unwrap() - 0.75).abs() < 1e-6);

    // 3. BOM-prefixed llvm-cov JSON with `?format=`
    let bom_llvm = "\u{feff}{\
        \"type\":\"llvm.coverage.json.export\",\
        \"version\":\"2.0.1\",\
        \"data\":[{\
            \"files\":[{\
                \"filename\":\"./src\\\\lib.rs\",\
                \"summary\":{\"lines\":{\"count\":4,\"covered\":3,\"percent\":75.0},\"branches\":{\"count\":2,\"covered\":1,\"percent\":50.0}},\
                \"segments\":[[1,1,1,true,true,false],[2,1,1,true,true,false],[3,1,1,true,true,false],[4,1,0,true,true,false]]\
            }]\
        }]\
    }";
    let req = with_peer(
        Request::builder()
            .method("POST")
            .uri("/api/v1/ingest/coverage?format=&project_id=bom-llvm-http&branch=main")
            .body(Body::from(bom_llvm))
            .unwrap(),
        Ipv4Addr::new(10, 8, 0, 3),
    );
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["project_id"], "bom-llvm-http");
    assert_eq!(json["format"], "LlvmCov");
    assert!((json["line_rate"].as_f64().unwrap() - 0.75).abs() < 1e-6);
    assert!((json["branch_rate"].as_f64().unwrap() - 0.5).abs() < 1e-6);
}
