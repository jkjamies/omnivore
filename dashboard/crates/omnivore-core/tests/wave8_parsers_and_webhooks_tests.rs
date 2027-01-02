use chrono::Utc;
use omnivore_core::github::{CommentThresholds, compute_patch_coverage, generate_comment_full};
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::webhook::Webhook;
use omnivore_core::parsers::{
    CoverageFormat, IngestMeta, go_coverprofile, llvm_cov, omnivore_json, python_coverage,
};
use omnivore_core::webhooks::{CoverageAlertEvent, send_webhook, sign_hmac_sha256};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn bom_prefixed_json_formats_detect_and_parse() {
    let meta = IngestMeta {
        project_id: Some("bom-proj".to_string()),
        project_name: Some("BOM Project".to_string()),
        commit_sha: Some("abcdef1234567".to_string()),
        branch: Some("main".to_string()),
        target: None,
    };

    // 1. Omnivore JSON with leading UTF-8 BOM
    let omnivore_payload = "\u{feff}{\
        \"version\":\"0.1.0\",\
        \"format\":\"omnivore\",\
        \"project\":{\"id\":\"bom-omni\",\"name\":\"BOM Omni\",\"target\":\"JVM_UNIT\"},\
        \"coverage\":{\"lineRate\":1.0,\"branchRate\":0.0,\"linesCovered\":2,\"linesTotal\":2,\"branchesCovered\":0,\"branchesTotal\":0,\"filesCount\":1},\
        \"files\":[{\"path\":\"src/Main.kt\",\"lineRate\":1.0,\"branchRate\":0.0,\"lines\":[{\"lineNumber\":1,\"hitCount\":1},{\"lineNumber\":2,\"hitCount\":3}]}]\
    }";
    assert_eq!(
        CoverageFormat::detect(omnivore_payload),
        Some(CoverageFormat::Omnivore)
    );
    let (omni_report, omni_snap) =
        omnivore_json::parse_with_target(omnivore_payload, None).expect("BOM omnivore JSON parses");
    assert_eq!(omni_report.project.id, "bom-omni");
    assert_eq!(omni_snap.lines_covered, 2);

    // 2. llvm-cov JSON with leading UTF-8 BOM
    let llvm_payload = "\u{feff}{\
        \"type\":\"llvm.coverage.json.export\",\
        \"version\":\"2.0.1\",\
        \"data\":[{\
            \"files\":[{\
                \"filename\":\"src/lib.rs\",\
                \"summary\":{\"lines\":{\"count\":2,\"covered\":1,\"percent\":50.0},\"branches\":{\"count\":0,\"covered\":0,\"percent\":0.0}},\
                \"segments\":[[1,1,1,true,true,false],[2,1,0,true,true,false]]\
            }]\
        }]\
    }";
    assert_eq!(
        CoverageFormat::detect(llvm_payload),
        Some(CoverageFormat::LlvmCov)
    );
    let (llvm_report, llvm_snap) =
        llvm_cov::parse(llvm_payload, &meta).expect("BOM llvm-cov JSON parses");
    assert_eq!(llvm_report.files.len(), 1);
    assert_eq!(llvm_snap.lines_covered, 1);
    assert_eq!(llvm_snap.lines_total, 2);

    // 3. Python coverage.py JSON with leading UTF-8 BOM
    let py_payload = "\u{feff}{\
        \"meta\":{\"format\":3},\
        \"files\":{\"app/calc.py\":{\"executed_lines\":[1,2],\"missing_lines\":[3],\"summary\":{\"covered_lines\":2,\"num_statements\":3,\"num_branches\":0,\"covered_branches\":0}}},\
        \"totals\":{\"covered_lines\":2,\"num_statements\":3,\"num_branches\":0,\"covered_branches\":0}\
    }";
    assert_eq!(
        CoverageFormat::detect(py_payload),
        Some(CoverageFormat::PythonCoverage)
    );
    let (py_report, py_snap) =
        python_coverage::parse(py_payload, &meta).expect("BOM python coverage JSON parses");
    assert_eq!(py_report.files.len(), 1);
    assert_eq!(py_snap.lines_covered, 2);
    assert_eq!(py_snap.lines_total, 3);
}

#[test]
fn llvm_cov_normalizes_paths_skips_empty_and_handles_partial_totals() {
    let meta = IngestMeta {
        project_id: Some("llvm-edge".to_string()),
        project_name: Some("LLVM Edge".to_string()),
        commit_sha: None,
        branch: Some("main".to_string()),
        target: None,
    };

    // Two data entries with `./src\main.rs` and `src/main.rs` plus an empty filename,
    // and partial `totals` containing only `lines` (no `branches`) so file-level
    // branch totals must be preserved rather than zeroed.
    let payload = r#"{
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [
            {
                "files": [
                    {
                        "filename": "./",
                        "summary": {"lines": {"count": 10, "covered": 10}},
                        "segments": [[1, 1, 1, true, true, false]]
                    },
                    {
                        "filename": "./src\\main.rs",
                        "summary": {
                            "lines": {"count": 2, "covered": 1},
                            "branches": {"count": 4, "covered": 3}
                        },
                        "segments": [[1, 1, 1, true, true, false], [2, 1, 0, true, true, false]]
                    }
                ],
                "totals": {
                    "lines": {"count": 2, "covered": 1}
                }
            },
            {
                "files": [
                    {
                        "filename": "src/main.rs",
                        "summary": {
                            "lines": {"count": 2, "covered": 2},
                            "branches": {"count": 4, "covered": 3}
                        },
                        "segments": [[1, 1, 1, true, true, false], [2, 1, 2, true, true, false]]
                    }
                ],
                "totals": {
                    "branches": {"count": 4, "covered": 3}
                }
            }
        ]
    }"#;

    let (report, snap) = llvm_cov::parse(payload, &meta).expect("llvm-cov parses");
    assert_eq!(
        report.files.len(),
        1,
        "empty filename skipped & normalized paths merged"
    );
    assert_eq!(report.files[0].path, "src/main.rs");
    // Merged segments cover both line 1 and line 2
    assert_eq!(report.files[0].lines.len(), 2);
    assert!(report.files[0].lines.iter().all(|l| l.hit_count > 0));
    // Partial totals preserved real counts for both lines and branches
    assert!(
        snap.lines_total > 0,
        "line totals must not be zeroed by partial totals"
    );
    assert_eq!(snap.branches_total, 4);
    assert_eq!(snap.branches_covered, 3);

    // Single-data export with `totals` containing ONLY `lines` (exercises `data.len() == 1` branch):
    // must use `totals.lines` while preserving file-level `branches` rather than zeroing branches.
    let single_lines_only = r#"{
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [{
            "files": [{
                "filename": "./src/a.rs",
                "summary": {
                    "lines": {"count": 10, "covered": 5},
                    "branches": {"count": 6, "covered": 4}
                },
                "segments": [[1, 1, 1, true, true, false]]
            }],
            "totals": {
                "lines": {"count": 10, "covered": 7}
            }
        }]
    }"#;
    let (_, snap_l) = llvm_cov::parse(single_lines_only, &meta).expect("single lines-only parses");
    assert_eq!(snap_l.lines_covered, 7);
    assert_eq!(snap_l.lines_total, 10);
    assert_eq!(snap_l.branches_covered, 4);
    assert_eq!(snap_l.branches_total, 6);

    // Single-data export with `totals` containing ONLY `branches`:
    // must use `totals.branches` while preserving segment-derived `lines` rather than zeroing lines.
    let single_branches_only = r#"{
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [{
            "files": [{
                "filename": "src/b.rs",
                "summary": {
                    "branches": {"count": 4, "covered": 1}
                },
                "segments": [
                    [1, 1, 1, true, true, false],
                    [2, 1, 0, true, true, false]
                ]
            }],
            "totals": {
                "branches": {"count": 4, "covered": 3}
            }
        }]
    }"#;
    let (_, snap_b) =
        llvm_cov::parse(single_branches_only, &meta).expect("single branches-only parses");
    assert_eq!(snap_b.lines_covered, 1);
    assert_eq!(snap_b.lines_total, 2);
    assert_eq!(snap_b.branches_covered, 3);
    assert_eq!(snap_b.branches_total, 4);
}

#[test]
fn go_coverprofile_normalizes_paths_and_rejects_malformed_lines() {
    let meta = IngestMeta {
        project_id: Some("go-edge".to_string()),
        project_name: Some("Go Edge".to_string()),
        commit_sha: None,
        branch: Some("main".to_string()),
        target: None,
    };

    let profile = "\
mode: atomic
./pkg\\math.go:10.1,11.2 2 1
pkg/math.go:12.1,12.10 1 0
pkg/bad.go:1.1,2.2 1
pkg/bad.go:1.1,2.2 notanumber 1
pkg/bad.go:1.1,2.2 -3 1
pkg/bad.go:1.1,2.2 1 1 extra_token
";

    let (report, snap) = go_coverprofile::parse(profile, &meta).expect("go coverprofile parses");
    assert_eq!(
        report.files.len(),
        1,
        "malformed lines ignored & ./ + \\ normalized"
    );
    assert_eq!(report.files[0].path, "pkg/math.go");
    assert_eq!(snap.lines_total, 3);
    assert_eq!(snap.lines_covered, 2);
}

#[test]
fn diff_patch_coverage_normalizes_leading_dot_slash_source_root() {
    let changed = vec![("services/api/src/handler.rs".to_string(), vec![10, 11, 12])];

    let files = vec![FileCoverage {
        path: "src/handler.rs".to_string(),
        line_rate: 2.0 / 3.0,
        branch_rate: 0.0,
        branches_covered: 0,
        branches_total: 0,
        lines: vec![
            LineCoverage {
                line_number: 10,
                hit_count: 1,
            },
            LineCoverage {
                line_number: 11,
                hit_count: 2,
            },
            LineCoverage {
                line_number: 12,
                hit_count: 0,
            },
        ],
        source_content: None,
    }];

    for root in ["./services/api", "/./services/api/", "./services/api/"] {
        let patch = compute_patch_coverage(&changed, &files, Some(root))
            .expect("source_root with leading ./ or / matches changed file");
        assert_eq!(patch.lines_total, 3);
        assert_eq!(patch.lines_covered, 2);
        assert_eq!(patch.uncovered_files.len(), 1);
        assert_eq!(patch.uncovered_files[0].uncovered_lines, vec![12]);
    }
}

#[test]
fn pr_comment_deserializes_lightweight_file_summaries_ignoring_source_content() {
    let now = Utc::now();
    let baseline = CoverageSnapshot {
        id: "snap-base".to_string(),
        project_id: "proj".to_string(),
        commit_sha: Some("1111111".to_string()),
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
        files_json: Some(
            r#"[{"path":"src/Foo.kt","lineRate":0.9,"sourceContent":"huge embedded source that should be skipped"}]"#
                .to_string(),
        ),
        created_at: now,
    };
    let current = CoverageSnapshot {
        id: "snap-cur".to_string(),
        project_id: "proj".to_string(),
        commit_sha: Some("2222222".to_string()),
        branch: Some("feat/x".to_string()),
        target: "JVM_UNIT".to_string(),
        source: "kover".to_string(),
        line_rate: 0.5,
        branch_rate: 0.4,
        lines_covered: 5,
        lines_total: 10,
        branches_covered: 4,
        branches_total: 10,
        file_count: 1,
        files_json: Some(
            r#"[{"path":"src/Foo.kt","lineRate":0.5,"sourceContent":"SECRET_SOURCE_DO_NOT_ECHO"}]"#
                .to_string(),
        ),
        created_at: now,
    };

    let md = generate_comment_full(
        &current,
        Some(&baseline),
        None,
        Some("https://omnivore.example.com"),
        CommentThresholds::default(),
    );
    assert!(md.contains("src/Foo.kt"));
    assert!(md.contains("50.0%"));
    assert!(!md.contains("SECRET_SOURCE_DO_NOT_ECHO"));
}

#[tokio::test]
async fn webhook_pooled_client_blocks_ssrf_and_delivers_when_private_allowed() {
    type CapturedDelivery = (Option<String>, Vec<u8>);
    let received: Arc<Mutex<Vec<CapturedDelivery>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let store = received.clone();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    header_end = Some(end);
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    let headers = String::from_utf8_lossy(&buf[..end - 4]);
                    let sig = headers.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("x-omnivore-signature-256")
                            .then(|| v.trim().to_string())
                    });
                    let body = buf[end..end + content_len].to_vec();
                    store.lock().unwrap().push((sig, body));
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    break;
                }
            }
        }
    });

    let event = CoverageAlertEvent {
        event: "gate_failed".to_string(),
        project_id: "proj-wh".to_string(),
        project_name: "Proj WH".to_string(),
        target: "JVM_UNIT".to_string(),
        source: "kover".to_string(),
        branch: Some("main".to_string()),
        commit_sha: Some("abcdef1".to_string()),
        line_rate: 0.42,
        branch_rate: 0.30,
        previous_line_rate: Some(0.80),
        patch_line_rate: None,
        gate_passed: false,
        warnings: vec!["Line coverage dropped".to_string()],
        dashboard_url: Some("https://omnivore.example.com".to_string()),
    };

    let secret = "super-secret-signing-key";
    let hook = Webhook {
        id: "wh-1".to_string(),
        project_id: Some("proj-wh".to_string()),
        name: "Local Test".to_string(),
        url: format!("http://{addr}/hook"),
        format: "generic".to_string(),
        secret: Some(secret.to_string()),
        has_secret: true,
        events: "all".to_string(),
        enabled: true,
        created_at: Utc::now(),
    };

    // Blocked when allow_private = false
    let err = send_webhook(&hook, &event, false).await.unwrap_err();
    assert!(
        err.contains("https://") || err.contains("private"),
        "expected SSRF/scheme rejection, got: {err}"
    );

    // Even HTTPS to loopback IP literal is blocked when allow_private = false
    let https_loopback = Webhook {
        url: format!("https://{addr}/hook"),
        ..hook.clone()
    };
    let err = send_webhook(&https_loopback, &event, false)
        .await
        .unwrap_err();
    assert!(
        err.contains("private") || err.contains("loopback"),
        "expected loopback IP rejection, got: {err}"
    );

    // Allowed when allow_private = true — send twice to exercise static client pool reuse
    assert_eq!(send_webhook(&hook, &event, true).await.unwrap(), 200);
    assert_eq!(send_webhook(&hook, &event, true).await.unwrap(), 200);

    let captured = received.lock().unwrap();
    assert_eq!(captured.len(), 2);
    for (sig, body) in captured.iter() {
        assert_eq!(
            sig.as_deref(),
            Some(sign_hmac_sha256(secret, body).as_str())
        );
    }

    server.abort();
}
