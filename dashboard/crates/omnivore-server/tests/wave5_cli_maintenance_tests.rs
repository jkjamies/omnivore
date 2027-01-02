use axum::http::{HeaderMap, HeaderValue, StatusCode};
use chrono::{Duration, Utc};
use omnivore_core::model::coverage::CoverageSnapshot;
use omnivore_core::model::settings::GlobalSettings;
use omnivore_core::storage::Database;
use omnivore_server::cli::{
    UploadArgs, apply_ci_defaults, is_retryable_status, parse_retry_after, run_upload,
};
use omnivore_server::maintenance;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn env_lookup<'a>(map: &'a HashMap<&'a str, String>) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| {
        map.get(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

#[test]
fn cli_apply_ci_defaults_handles_github_pr_gitlab_mr_and_buildkite() {
    let dir = std::env::temp_dir().join(format!("omnivore-ci-env-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let event_path = dir.join("event.json");
    std::fs::write(
        &event_path,
        r#"{
            "pull_request": {
                "number": 142,
                "head": { "sha": "headsha1234567890", "ref": "feat/pr-branch" },
                "base": { "ref": "develop" }
            }
        }"#,
    )
    .unwrap();

    // GitHub pull_request_target: prefer pull_request.head.sha over synthetic GITHUB_SHA,
    // and pull_request.head.ref over GITHUB_REF_NAME (which is the base branch on pull_request_target).
    let gh_env = HashMap::from([
        ("OMNIVORE_SERVER", "https://cov.example.com".to_string()),
        ("GITHUB_EVENT_NAME", "pull_request_target".to_string()),
        (
            "GITHUB_EVENT_PATH",
            event_path.to_string_lossy().to_string(),
        ),
        ("GITHUB_SHA", "synthetic-merge-sha".to_string()),
        ("GITHUB_REF_NAME", "main".to_string()),
        ("GITHUB_REPOSITORY", "acme/widgets".to_string()),
    ]);
    let mut args = UploadArgs::default();
    apply_ci_defaults(&mut args, env_lookup(&gh_env));
    assert_eq!(args.server, "https://cov.example.com");
    assert_eq!(args.commit_sha.as_deref(), Some("headsha1234567890"));
    assert_eq!(args.branch.as_deref(), Some("feat/pr-branch"));
    assert_eq!(args.pr_number, Some(142));
    assert_eq!(args.base_branch.as_deref(), Some("develop"));
    assert_eq!(args.github_repo.as_deref(), Some("acme/widgets"));

    // Explicit CLI flags always win over CI environment variables.
    let mut explicit = UploadArgs {
        commit_sha: Some("explicit-sha".into()),
        branch: Some("explicit-branch".into()),
        pr_number: Some(9),
        base_branch: Some("release".into()),
        ..Default::default()
    };
    apply_ci_defaults(&mut explicit, env_lookup(&gh_env));
    assert_eq!(explicit.commit_sha.as_deref(), Some("explicit-sha"));
    assert_eq!(explicit.branch.as_deref(), Some("explicit-branch"));
    assert_eq!(explicit.pr_number, Some(9));
    assert_eq!(explicit.base_branch.as_deref(), Some("release"));

    // GitLab MR environment.
    let gl_env = HashMap::from([
        ("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME", "mr-feat".to_string()),
        ("CI_MERGE_REQUEST_TARGET_BRANCH_NAME", "main".to_string()),
        ("CI_MERGE_REQUEST_IID", "88".to_string()),
        ("CI_COMMIT_SHA", "glsha999".to_string()),
    ]);
    let mut gl = UploadArgs::default();
    apply_ci_defaults(&mut gl, env_lookup(&gl_env));
    assert_eq!(gl.branch.as_deref(), Some("mr-feat"));
    assert_eq!(gl.base_branch.as_deref(), Some("main"));
    assert_eq!(gl.pr_number, Some(88));
    assert_eq!(gl.commit_sha.as_deref(), Some("glsha999"));

    // Buildkite: filter out literal "HEAD" commit and "false" PR value.
    let bk_env = HashMap::from([
        ("BUILDKITE_BRANCH", "bk-branch".to_string()),
        ("BUILDKITE_COMMIT", "HEAD".to_string()),
        ("BUILDKITE_PULL_REQUEST", "false".to_string()),
        ("BUILDKITE_PULL_REQUEST_BASE_BRANCH", "main".to_string()),
    ]);
    let mut bk = UploadArgs::default();
    apply_ci_defaults(&mut bk, env_lookup(&bk_env));
    assert_eq!(bk.branch.as_deref(), Some("bk-branch"));
    assert_eq!(bk.commit_sha, None, "BUILDKITE_COMMIT=HEAD must be ignored");
    assert_eq!(
        bk.pr_number, None,
        "BUILDKITE_PULL_REQUEST=false must be ignored"
    );
    assert_eq!(bk.base_branch.as_deref(), Some("main"));

    // Malformed / directory GITHUB_EVENT_PATH falls back gracefully to GITHUB_SHA.
    let bad_event_env = HashMap::from([
        ("GITHUB_EVENT_NAME", "pull_request".to_string()),
        ("GITHUB_EVENT_PATH", dir.to_string_lossy().to_string()),
        ("GITHUB_SHA", "fallback-sha".to_string()),
    ]);
    let mut fallback = UploadArgs::default();
    apply_ci_defaults(&mut fallback, env_lookup(&bad_event_env));
    assert_eq!(fallback.commit_sha.as_deref(), Some("fallback-sha"));
    assert_eq!(fallback.pr_number, None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_retry_after_parsing_and_retryable_status_codes() {
    let parse = |val: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_str(val).unwrap());
        parse_retry_after(&headers)
    };

    assert_eq!(parse("0"), Some(std::time::Duration::from_secs(0)));
    assert_eq!(parse("7"), Some(std::time::Duration::from_secs(7)));
    assert_eq!(parse("9999"), Some(std::time::Duration::from_secs(60)));
    assert_eq!(
        parse("99999999999999999999999999"),
        Some(std::time::Duration::from_secs(60)),
        "overflowing Retry-After integer must clamp to 60s"
    );
    assert_eq!(parse("not-a-date"), None);
    assert_eq!(parse(""), None);

    let future = (Utc::now() + Duration::seconds(120)).to_rfc2822();
    assert_eq!(parse(&future), Some(std::time::Duration::from_secs(60)));
    let past = (Utc::now() - Duration::seconds(120)).to_rfc2822();
    assert_eq!(parse(&past), Some(std::time::Duration::from_secs(0)));

    for retryable in [
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        assert!(is_retryable_status(retryable));
    }
    for non_retryable in [
        StatusCode::BAD_REQUEST,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
        StatusCode::NOT_IMPLEMENTED,
        StatusCode::HTTP_VERSION_NOT_SUPPORTED,
    ] {
        assert!(!is_retryable_status(non_retryable));
    }
}

#[tokio::test]
async fn cli_upload_honors_retry_after_zero_and_continues_after_unreadable_file() {
    use axum::routing::post;

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_cl = attempts.clone();

    let mock_router = axum::Router::new().route(
        "/api/v1/ingest/coverage",
        post(move || {
            let attempts = attempts_cl.clone();
            async move {
                let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    let mut headers = HeaderMap::new();
                    headers.insert("retry-after", HeaderValue::from_static("0"));
                    (StatusCode::TOO_MANY_REQUESTS, headers, "rate limited".to_string())
                } else {
                    (
                        StatusCode::CREATED,
                        HeaderMap::new(),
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

    let dir = std::env::temp_dir().join(format!("omnivore-cli-w5-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let valid_file = dir.join("cov.info");
    std::fs::write(&valid_file, "SF:a.rs\nDA:1,1\nLF:1\nLH:1\nend_of_record\n").unwrap();
    let missing_file = dir.join("does-not-exist.info");

    // Passing [missing_file, directory, valid_file] must still attempt and upload valid_file
    // (honoring Retry-After: 0 quickly) before returning Err for the failed entries.
    let started = std::time::Instant::now();
    let err = run_upload(UploadArgs {
        server: format!("http://{addr}"),
        project_id: "p1".into(),
        format: Some("lcov".into()),
        files: vec![
            (missing_file, None),
            (dir.clone(), None),
            (valid_file, None),
        ],
        ..Default::default()
    })
    .await;
    assert!(
        err.is_err(),
        "overall upload must fail when earlier files failed"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "valid_file must still be uploaded and retried after 429"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_millis(800),
        "Retry-After: 0 must skip default 1s backoff (elapsed: {:?})",
        started.elapsed()
    );

    server_task.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn maintenance_sweep_prunes_inactive_series_and_stops_when_shutdown_sender_dropped() {
    let db = Database::new("sqlite::memory:").await.unwrap();
    let base = Utc::now() - Duration::hours(2);

    for i in 0..5 {
        let snap = CoverageSnapshot {
            id: format!("inactive-{i}"),
            project_id: "inactive-proj".to_string(),
            commit_sha: Some(format!("sha{i}")),
            branch: Some("main".to_string()),
            target: "JVM_UNIT".to_string(),
            source: "kover".to_string(),
            line_rate: 0.9,
            branch_rate: 0.8,
            lines_covered: 9,
            lines_total: 10,
            branches_covered: 8,
            branches_total: 10,
            file_count: 1,
            created_at: base + Duration::minutes(i * 10),
            files_json: Some("[]".to_string()),
        };
        db.ingest_snapshot(&snap, Some("Inactive")).await.unwrap();
    }

    // Lower global retention after uploads have stopped.
    db.update_global_settings(&GlobalSettings {
        retention_full: 1,
        retention_summary: 1,
        ..GlobalSettings::default()
    })
    .await
    .unwrap();

    // If shutdown sender is dropped, sweep_with_shutdown must bail before pruning.
    let (tx, rx) = tokio::sync::watch::channel(false);
    drop(tx);
    maintenance::sweep_with_shutdown(&db, Some(&rx)).await;
    let before = db
        .get_snapshots_for_project_by_series("inactive-proj", "JVM_UNIT", "kover", 20)
        .await
        .unwrap();
    assert_eq!(
        before.len(),
        5,
        "dropped shutdown sender must immediately abort sweep"
    );

    // Normal sweep enforces lowered global retention on inactive series.
    maintenance::sweep(&db).await;
    let after = db
        .get_snapshots_for_project_by_series("inactive-proj", "JVM_UNIT", "kover", 20)
        .await
        .unwrap();
    assert_eq!(after.len(), 2);
    assert!(after[0].files_json.is_some());
    assert!(after[1].files_json.is_none());
}
