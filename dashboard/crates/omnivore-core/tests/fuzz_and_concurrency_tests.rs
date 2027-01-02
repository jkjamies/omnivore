use chrono::{Duration, Utc};
use omnivore_core::github::diff::{format_line_ranges, parse_added_lines_from_patch};
use omnivore_core::github::{PatchCoverage, compute_patch_coverage};
use omnivore_core::model::coverage::{CoverageSnapshot, FileCoverage, LineCoverage};
use omnivore_core::model::project::CreateProject;
use omnivore_core::model::settings::GlobalSettings;
use omnivore_core::parsers::{
    CoverageFormat, IngestMeta, cobertura_xml, go_coverprofile, jacoco_xml, lcov, llvm_cov,
    omnivore_json, python_coverage,
};
use omnivore_core::storage::Database;
use omnivore_core::validation::{
    percent_encode_path_segment, sanitize_markdown_cell, sanitize_markdown_text,
};
use std::collections::BTreeSet;

/// Deterministic xorshift64* PRNG so property/fuzz tests are 100% reproducible.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn gen_bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.gen_range(max_len + 1);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((self.next_u64() & 0xff) as u8);
        }
        out
    }

    fn gen_string(&mut self, max_len: usize) -> String {
        let alphabet: &[char] = &[
            'a',
            'Z',
            '0',
            '9',
            '-',
            '_',
            '.',
            '/',
            '\\',
            ':',
            ',',
            ';',
            ' ',
            '\t',
            '\n',
            '\r',
            '<',
            '>',
            '"',
            '\'',
            '&',
            '|',
            '`',
            '%',
            '?',
            '#',
            '{',
            '}',
            '[',
            ']',
            '(',
            ')',
            '@',
            '+',
            '=',
            '!',
            '$',
            '^',
            '*',
            '~',
            '\u{00e9}',
            '\u{2603}',
            '\u{1f980}',
        ];
        let len = self.gen_range(max_len + 1);
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let ch = alphabet[self.gen_range(alphabet.len())];
            s.push(ch);
        }
        s
    }
}

fn assert_snapshot_invariants(snap: &CoverageSnapshot) {
    assert!(
        snap.line_rate.is_finite() && (0.0..=1.0).contains(&snap.line_rate),
        "line_rate out of bounds: {}",
        snap.line_rate
    );
    assert!(
        snap.branch_rate.is_finite() && (0.0..=1.0).contains(&snap.branch_rate),
        "branch_rate out of bounds: {}",
        snap.branch_rate
    );
    assert!(snap.lines_covered >= 0 && snap.lines_total >= 0);
    assert!(snap.lines_covered <= snap.lines_total);
    assert!(snap.branches_covered >= 0 && snap.branches_total >= 0);
    assert!(snap.branches_covered <= snap.branches_total);
    assert!(snap.file_count >= 0);
}

#[test]
fn fuzz_all_parsers_and_format_detector_never_panic_and_preserve_invariants() {
    let mut rng = Rng::new(0x5eed_cafe_1234_5678);
    let meta = IngestMeta {
        project_id: Some("fuzz-proj".into()),
        project_name: Some("Fuzz Proj".into()),
        commit_sha: Some("deadbeef".into()),
        branch: Some("main".into()),
        target: None,
    };

    // Curated adversarial corpus + 250 mutated/random inputs.
    let mut corpus: Vec<String> = vec![
        String::new(),
        "\u{feff}".into(),
        "\0\0\0".into(),
        "SF:a.rs\nDA:-1,1\nDA:999999999,99999999999999999999\nDA:1,-5\nBRDA:1,0,0,-\nend_of_record\n"
            .into(),
        "mode: atomic\nfoo.go:1.1,9999999.1 10 1\nbar.go:bad,range 1 1\n".into(),
        r#"{"data":[{"files":[{"filename":"a.rs","segments":[[1,0,1,true,true,false],[5000000,0,0,false,false,false]]}]}]}"#
            .into(),
        r#"{"files":{"a.py":{"executed_lines":[1,1,2,-5,0],"missing_lines":[2,3,3],"excluded_lines":[]}}}"#
            .into(),
        r#"<!DOCTYPE report PUBLIC "-//JACOCO//DTD Report 1.1//EN" "report.dtd" [<!ENTITY xxe "boom"><!-- ]> -->]><report name="x"><package name="p"><sourcefile name="A.kt"><line nr="1" mi="0" ci="1" mb="0" cb="0"/></sourcefile></package></report>"#
            .into(),
        r#"<?xml version="1.0"?><coverage><packages><package name="p"><classes><class filename="a.py"><lines><line number="1" hits="1" branch="true" condition-coverage="50% (1/2)"/></lines></class></classes></package></packages></coverage>"#
            .into(),
        r#"{"project":{"id":"p","name":"P","target":"JVM_UNIT"},"summary":{"lineRate":1e308,"branchRate":-5.0,"linesCovered":999,"linesTotal":10,"branchesCovered":-1,"branchesTotal":0,"fileCount":1},"files":[]}"#
            .into(),
    ];

    for i in 0..250 {
        let mut s = if i % 4 == 0 {
            let base = &corpus[rng.gen_range(corpus.len())];
            let mut mutated = base.clone();
            let inject = rng.gen_string(48);
            let pos = rng.gen_range(mutated.len() + 1);
            let safe_pos = mutated
                .char_indices()
                .map(|(idx, _)| idx)
                .take_while(|&idx| idx <= pos)
                .last()
                .unwrap_or(0);
            mutated.insert_str(safe_pos, &inject);
            mutated
        } else if i % 4 == 1 {
            String::from_utf8_lossy(&rng.gen_bytes(256)).into_owned()
        } else {
            rng.gen_string(256)
        };
        if i % 7 == 0 {
            s.insert(0, '\u{feff}');
        }
        corpus.push(s);
    }

    for input in &corpus {
        let _ = CoverageFormat::detect(input);
        if let Ok((_r, snap)) = omnivore_json::parse(input) {
            assert_snapshot_invariants(&snap);
        }
        if let Ok((_r, snap)) = lcov::parse(input, &meta) {
            assert_snapshot_invariants(&snap);
        }
        if let Ok((_r, snap)) = llvm_cov::parse(input, &meta) {
            assert_snapshot_invariants(&snap);
        }
        if let Ok((_r, snap)) = go_coverprofile::parse(input, &meta) {
            assert_snapshot_invariants(&snap);
        }
        if let Ok((_r, snap)) = python_coverage::parse(input, &meta) {
            assert_snapshot_invariants(&snap);
        }
        if let Ok((_r, snap)) = jacoco_xml::parse(input, &meta, "JVM_UNIT", "jacoco") {
            assert_snapshot_invariants(&snap);
        }
        if let Ok((_r, snap)) = cobertura_xml::parse(input, &meta) {
            assert_snapshot_invariants(&snap);
        }
    }
}

#[test]
fn property_format_line_ranges_and_diff_patch_parser_hold_invariants() {
    let mut rng = Rng::new(0x1337_babe_9999);

    // 1. compact_line_ranges (unsorted/duplicates) and format_line_ranges (sorted unique, L-prefixed).
    for _ in 0..200 {
        let count = rng.gen_range(40);
        let mut lines = Vec::with_capacity(count);
        for _ in 0..count {
            lines.push((rng.gen_range(50) as i32) + 1);
        }
        let expected: BTreeSet<i32> = lines.iter().copied().collect();
        let sorted_unique: Vec<i32> = expected.iter().copied().collect();

        // compact_line_ranges accepts unsorted/duplicate inputs and returns ["1-3", "7"].
        let compact = omnivore_core::model::pr_patch::compact_line_ranges(&lines);
        let mut expanded_compact = BTreeSet::new();
        for token in &compact {
            if let Some((a, b)) = token.split_once('-') {
                let start: i32 = a.parse().unwrap();
                let end: i32 = b.parse().unwrap();
                assert!(start < end);
                for n in start..=end {
                    expanded_compact.insert(n);
                }
            } else {
                expanded_compact.insert(token.parse().unwrap());
            }
        }
        assert_eq!(expanded_compact, expected);

        // format_line_ranges accepts sorted unique lines and prefixes each range with 'L'.
        let formatted = format_line_ranges(&sorted_unique);
        if expected.is_empty() {
            assert!(formatted.is_empty());
            continue;
        }
        let mut expanded = BTreeSet::new();
        for token in formatted.split(", ") {
            let bare = token
                .strip_prefix('L')
                .expect("format_line_ranges prefixes with L");
            if let Some((a, b)) = bare.split_once('-') {
                let start: i32 = a.parse().unwrap();
                let end: i32 = b.parse().unwrap();
                assert!(start < end);
                for n in start..=end {
                    expanded.insert(n);
                }
            } else {
                expanded.insert(bare.parse().unwrap());
            }
        }
        assert_eq!(expanded, expected, "mismatch for formatted='{formatted}'");
    }

    // Extreme i32 boundaries must never overflow or panic.
    let _ = omnivore_core::model::pr_patch::compact_line_ranges(&[
        i32::MAX,
        i32::MIN,
        i32::MIN + 1,
        -1,
        0,
        1,
        i32::MAX - 1,
    ]);
    let _ = format_line_ranges(&[i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX - 1, i32::MAX]);

    // 2. Unified diff parser and patch coverage calculator never panic and keep rate in [0, 1].
    let cov_files = vec![FileCoverage {
        path: "src/lib.rs".into(),
        line_rate: 0.5,
        branch_rate: 0.0,
        branches_covered: 0,
        branches_total: 0,
        lines: (1..=30)
            .map(|n| LineCoverage {
                line_number: n,
                hit_count: i64::from(n % 2 == 0),
            })
            .collect(),
        source_content: None,
    }];

    for _ in 0..200 {
        let patch = format!(
            "@@ -1,3 +{},{} @@\n+{}\n-{}\n {}",
            rng.gen_range(100),
            rng.gen_range(50),
            rng.gen_string(40),
            rng.gen_string(40),
            rng.gen_string(40)
        );
        let added = parse_added_lines_from_patch(&patch);
        if let Some(pc) =
            compute_patch_coverage(&[("src/lib.rs".to_string(), added)], &cov_files, None)
        {
            assert!(pc.lines_covered <= pc.lines_total);
            assert!(pc.line_rate.is_finite() && (0.0..=1.0).contains(&pc.line_rate));
        }
    }

    // Also fuzz completely arbitrary patch strings.
    for _ in 0..100 {
        let raw = rng.gen_string(128);
        let _ = parse_added_lines_from_patch(&raw);
    }
}

#[test]
fn property_markdown_and_url_sanitizers_enforce_escaping_invariants() {
    let mut rng = Rng::new(0xdead_beef_4242);

    for _ in 0..300 {
        let s = rng.gen_string(96);

        let cell = sanitize_markdown_cell(&s);
        assert!(
            !cell.contains('\n'),
            "markdown cell leaked newline: {cell:?}"
        );
        assert!(!cell.contains('\r'), "markdown cell leaked CR: {cell:?}");
        assert!(
            !cell.contains('`'),
            "markdown cell leaked backtick: {cell:?}"
        );
        // Every remaining '|' must be backslash-escaped (`\|`).
        let bytes = cell.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'|' {
                assert!(i > 0 && bytes[i - 1] == b'\\', "unescaped pipe in {cell:?}");
            }
        }

        let text = sanitize_markdown_text(&s);
        assert!(!text.contains('\n'));
        assert!(!text.contains('\r'));

        let seg = percent_encode_path_segment(&s);
        assert!(
            seg.bytes().all(|b| b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.' | b'~' | b'%')),
            "invalid char in percent-encoded segment: {seg:?}"
        );
    }
}

#[tokio::test]
async fn db_cascade_pruning_activity_pr_patch_and_key_throttle_edge_cases() {
    let db = Database::new("sqlite::memory:").await.unwrap();
    db.create_project(&CreateProject {
        id: "p-edge".into(),
        name: "Edge Project".into(),
        description: None,
        github_repo: Some("acme/edge".into()),
        source_root: None,
        line_threshold: None,
        branch_threshold: None,
        line_warn_threshold: None,
        branch_warn_threshold: None,
    })
    .await
    .unwrap();

    // 1. Multi-series retention pruning with retention_full = 1, retention_summary = 0.
    let now = Utc::now();
    for i in 0..4 {
        for (target, source) in [("JVM_UNIT", "kover"), ("RUST_UNIT", "llvm-cov")] {
            let snap = CoverageSnapshot {
                id: format!("{target}-{i}"),
                project_id: "p-edge".into(),
                commit_sha: Some(format!("sha{i}")),
                branch: Some(if i % 2 == 0 { "main" } else { "feat" }.into()),
                target: target.into(),
                source: source.into(),
                line_rate: 0.7,
                branch_rate: 0.6,
                lines_covered: 7,
                lines_total: 10,
                branches_covered: 6,
                branches_total: 10,
                file_count: 1,
                created_at: now - Duration::minutes((4 - i) * 10),
                files_json: Some("[]".into()),
            };
            db.insert_snapshot(&snap).await.unwrap();
        }
    }
    db.update_global_settings(&GlobalSettings {
        retention_full: 1,
        retention_summary: 0,
        ..GlobalSettings::default()
    })
    .await
    .unwrap();
    db.prune_snapshots("p-edge", "JVM_UNIT", "kover")
        .await
        .unwrap();
    let jvm_left = db
        .get_snapshots_for_project_by_series("p-edge", "JVM_UNIT", "kover", 20)
        .await
        .unwrap();
    assert_eq!(jvm_left.len(), 1, "retention_full=1, summary=0 keeps 1 row");
    assert!(jvm_left[0].files_json.is_some());
    // Other series must be completely untouched.
    let rust_left = db
        .get_snapshots_for_project_by_series("p-edge", "RUST_UNIT", "llvm-cov", 20)
        .await
        .unwrap();
    assert_eq!(rust_left.len(), 4);

    // 2. Activity queries (global, per-project, and branch-filtered).
    assert!(!db.get_recent_activity(10).await.unwrap().is_empty());
    assert_eq!(
        db.get_project_activity("p-edge", 10).await.unwrap().len(),
        5
    );
    assert_eq!(
        db.get_project_activity_for_branch("p-edge", "main", 10)
            .await
            .unwrap()
            .len(),
        2
    );

    // 3. PR patch coverage upsert conflict update + u64::MAX bounds.
    let patch1 = PatchCoverage {
        lines_covered: 5,
        lines_total: 10,
        line_rate: 0.5,
        uncovered_files: vec![],
    };
    let patch2 = PatchCoverage {
        lines_covered: 8,
        lines_total: 10,
        line_rate: 0.8,
        uncovered_files: vec![],
    };
    db.upsert_pr_patch_coverage(
        "p-edge",
        42,
        "JVM_UNIT",
        "kover",
        Some("sha1"),
        Some("feat"),
        &patch1,
    )
    .await
    .unwrap();
    db.upsert_pr_patch_coverage(
        "p-edge",
        42,
        "JVM_UNIT",
        "kover",
        Some("sha2"),
        Some("feat"),
        &patch2,
    )
    .await
    .unwrap();
    let recs = db
        .get_pr_patch_coverage("p-edge", Some(42), None, None, 10)
        .await
        .unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].lines_covered, 8);
    assert_eq!(recs[0].commit_sha.as_deref(), Some("sha2"));
    assert!(
        db.upsert_pr_patch_coverage("p-edge", u64::MAX, "JVM_UNIT", "kover", None, None, &patch1)
            .await
            .is_err(),
        "u64::MAX pr_number must error instead of wrapping to -1"
    );
    db.delete_pr_patch_coverage("p-edge", u64::MAX, "JVM_UNIT", "kover")
        .await
        .unwrap();

    // 4. Active webhooks ordering & API key last_used_at 60s throttle.
    let _gw = db
        .create_webhook(
            None,
            "Global",
            "https://hooks.example.com/g",
            "generic",
            None,
            "gate_failed",
        )
        .await
        .unwrap();
    let _pw = db
        .create_webhook(
            Some("p-edge"),
            "Proj",
            "https://hooks.example.com/p",
            "generic",
            None,
            "gate_failed",
        )
        .await
        .unwrap();
    let active = db.list_active_webhooks_for_project("p-edge").await.unwrap();
    assert_eq!(active.len(), 2);

    let key = db.create_api_key("ci", Some("p-edge")).await.unwrap();
    let first = db.validate_api_key(&key.key).await.unwrap().unwrap();
    assert!(first.last_used_at.is_none());
    let second = db.validate_api_key(&key.key).await.unwrap().unwrap();
    let ts_after_first = second
        .last_used_at
        .expect("first validate sets last_used_at");
    let third = db.validate_api_key(&key.key).await.unwrap().unwrap();
    assert_eq!(
        third.last_used_at,
        Some(ts_after_first),
        "second validate within 60s must not rewrite last_used_at"
    );

    // 5. Session & permission cache pruning keeps live rows.
    let live_sess = db.create_session("alice", "tok", None).await.unwrap();
    db.cache_permission("alice", "acme/edge", "write")
        .await
        .unwrap();
    db.prune_expired_sessions().await.unwrap();
    db.prune_permission_cache().await.unwrap();
    assert!(db.get_session(&live_sess.id).await.unwrap().is_some());
    assert_eq!(
        db.get_cached_permission("alice", "acme/edge")
            .await
            .unwrap()
            .as_deref(),
        Some("write")
    );

    // 6. Populate series_ratchets via ingest_snapshot, then verify delete_project
    //    cascades cleanly across all 5 child tables.
    db.update_project_ratchet("p-edge", true, Some(0.5), Some(0.5))
        .await
        .unwrap();
    let ratchet_snap = CoverageSnapshot {
        id: "ratchet-seed".into(),
        project_id: "p-edge".into(),
        commit_sha: Some("sha99".into()),
        branch: Some("main".into()),
        target: "JVM_UNIT".into(),
        source: "kover".into(),
        line_rate: 0.9,
        branch_rate: 0.8,
        lines_covered: 9,
        lines_total: 10,
        branches_covered: 8,
        branches_total: 10,
        file_count: 1,
        created_at: Utc::now(),
        files_json: Some("[]".into()),
    };
    db.ingest_snapshot(&ratchet_snap, Some("Edge Project"))
        .await
        .unwrap();
    assert!(
        db.get_series_ratchet("p-edge", "JVM_UNIT", "kover")
            .await
            .unwrap()
            .is_some()
    );
    db.delete_project("p-edge").await.unwrap();
    assert!(db.get_project("p-edge").await.unwrap().is_none());
    assert!(db.list_api_keys(Some("p-edge")).await.unwrap().is_empty());
    assert!(db.list_webhooks(Some("p-edge")).await.unwrap().is_empty());
    assert!(
        db.get_pr_patch_coverage("p-edge", None, None, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        db.get_series_ratchet("p-edge", "JVM_UNIT", "kover")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.get_project_activity("p-edge", 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sqlite_wal_high_concurrency_mixed_readers_writers_and_maintenance() {
    let dir = std::env::temp_dir().join(format!("omnivore-wal-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("wal_stress.db");
    let url = format!("sqlite:{}?mode=rwc", db_path.display());

    let db = Database::new(&url).await.unwrap();
    let key = db.create_api_key("wal-key", None).await.unwrap();

    for p in 0..4 {
        db.create_project(&CreateProject {
            id: format!("wal-p{p}"),
            name: format!("WAL Project {p}"),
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

    let mut handles = Vec::new();

    // 8 concurrent writer tasks ingesting 15 snapshots each (120 total writes).
    for w in 0..8usize {
        let db = db.clone();
        handles.push(tokio::spawn(async move {
            let pid = format!("wal-p{}", w % 4);
            let target = if w % 2 == 0 { "JVM_UNIT" } else { "RUST_UNIT" };
            for i in 0..15usize {
                let snap = CoverageSnapshot {
                    id: format!("w{w}-s{i}"),
                    project_id: pid.clone(),
                    commit_sha: Some(format!("commit{w:02}{i:02}")),
                    branch: Some("main".into()),
                    target: target.into(),
                    source: "kover".into(),
                    line_rate: 0.5 + (i as f64) * 0.02,
                    branch_rate: 0.4,
                    lines_covered: 50 + i as i64,
                    lines_total: 100,
                    branches_covered: 40,
                    branches_total: 100,
                    file_count: 1,
                    created_at: Utc::now(),
                    files_json: Some("[]".into()),
                };
                db.insert_snapshot(&snap)
                    .await
                    .expect("WAL write must succeed without SQLITE_BUSY");
            }
        }));
    }

    // 8 concurrent reader tasks exercising window CTEs, health stats, and API key checks.
    for _ in 0..8usize {
        let db = db.clone();
        let raw_key = key.key.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..20 {
                let _ = db
                    .get_recent_snapshot_summaries_by_project_series(5)
                    .await
                    .expect("window CTE read under WAL contention");
                let _ = db
                    .get_latest_snapshot_summaries_by_project()
                    .await
                    .expect("latest summary read under WAL contention");
                let _ = db
                    .get_health_stats()
                    .await
                    .expect("health stats under WAL contention");
                assert!(
                    db.validate_api_key(&raw_key)
                        .await
                        .expect("api key validation under WAL contention")
                        .is_some()
                );
            }
        }));
    }

    // 1 concurrent maintenance task running reclaim_space alongside traffic.
    {
        let db = db.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..3 {
                db.reclaim_space()
                    .await
                    .expect("reclaim_space must not conflict with concurrent WAL traffic");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    let stats = db.get_health_stats().await.unwrap();
    assert_eq!(stats.project_count, 4);
    assert_eq!(stats.snapshot_count, 120);

    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
