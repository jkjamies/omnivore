use chrono::{Duration, Utc};
use omnivore_core::model::coverage::CoverageSnapshot;
use omnivore_core::model::settings::GlobalSettings;
use omnivore_core::storage::Database;

fn make_snapshot(
    id: &str,
    project_id: &str,
    target: &str,
    source: &str,
    branch: &str,
    created_at: chrono::DateTime<Utc>,
) -> CoverageSnapshot {
    CoverageSnapshot {
        id: id.to_string(),
        project_id: project_id.to_string(),
        commit_sha: Some(format!("sha-{id}")),
        branch: Some(branch.to_string()),
        target: target.to_string(),
        source: source.to_string(),
        line_rate: 0.8,
        branch_rate: 0.7,
        lines_covered: 8,
        lines_total: 10,
        branches_covered: 7,
        branches_total: 10,
        file_count: 1,
        created_at,
        files_json: Some(r#"[{"path":"src/lib.rs","line_rate":0.8,"branch_rate":0.7,"lines_covered":8,"lines_total":10,"branches_covered":7,"branches_total":10,"lines":[]}]"#.to_string()),
    }
}

#[tokio::test]
async fn prune_all_snapshots_enforces_lowered_retention_without_double_counting() {
    let db = Database::new("sqlite::memory:").await.unwrap();
    let base = Utc::now() - Duration::hours(10);

    let series = [
        ("proj-a", "JVM_UNIT", "kover"),
        ("proj-a", "ANDROID_INSTRUMENTED", "kover"),
        ("proj-b", "UNIT", "lcov"),
    ];

    for (proj, target, source) in series {
        for i in 0..6 {
            let snap = make_snapshot(
                &format!("{proj}-{target}-{i}"),
                proj,
                target,
                source,
                "main",
                base + Duration::minutes(i * 10),
            );
            db.ingest_snapshot(&snap, Some(proj)).await.unwrap();
        }
    }

    // Lower retention to 2 full + 2 summary (total 4 per series).
    db.update_global_settings(&GlobalSettings {
        retention_full: 2,
        retention_summary: 2,
        ..GlobalSettings::default()
    })
    .await
    .unwrap();

    let (stripped, deleted) = db.prune_all_snapshots().await.unwrap();
    // Each of 3 series deletes 2 oldest rows first, then strips 2 summary rows.
    assert_eq!(deleted, 6, "expected 2 deleted per series across 3 series");
    assert_eq!(
        stripped, 6,
        "deleted rows must not be rewritten or double-counted as stripped"
    );

    for (proj, target, source) in series {
        let remaining = db
            .get_snapshots_for_project_by_series(proj, target, source, 20)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 4);
        assert!(remaining[0].files_json.is_some());
        assert!(remaining[1].files_json.is_some());
        assert!(remaining[2].files_json.is_none());
        assert!(remaining[3].files_json.is_none());
    }

    // Lower retention to 1 full + 0 summary: UPDATE must be skipped (stripped == 0).
    db.update_global_settings(&GlobalSettings {
        retention_full: 1,
        retention_summary: 0,
        ..GlobalSettings::default()
    })
    .await
    .unwrap();

    let (stripped2, deleted2) = db.prune_all_snapshots().await.unwrap();
    assert_eq!(deleted2, 9, "expected 3 deleted per series across 3 series");
    assert_eq!(
        stripped2, 0,
        "when retention_summary == 0, UPDATE must be skipped"
    );
}

#[tokio::test]
async fn run_migrations_recovers_partially_migrated_tables_and_drops_obsolete_indexes() {
    let dir = std::env::temp_dir().join(format!("omnivore-mig-w5-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("partial.db");
    let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

    // Build a partially upgraded legacy schema (e.g., interrupted mid-migration)
    // plus obsolete indexes that Wave 5 must drop.
    {
        let pool = sqlx::SqlitePool::connect(&db_url).await.unwrap();
        sqlx::query(
            "CREATE TABLE projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT,
                line_threshold REAL,
                ratchet_enabled INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE settings (
                id INTEGER PRIMARY KEY CHECK(id = 1),
                default_line_threshold REAL NOT NULL DEFAULT 0.8,
                default_branch_threshold REAL NOT NULL DEFAULT 0.8,
                default_line_warn_threshold REAL NOT NULL DEFAULT 0.5,
                retention_full INTEGER NOT NULL DEFAULT 30
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE coverage_snapshots (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                commit_sha TEXT,
                branch TEXT,
                target TEXT NOT NULL,
                line_rate REAL NOT NULL,
                branch_rate REAL NOT NULL,
                lines_covered INTEGER NOT NULL,
                lines_total INTEGER NOT NULL,
                branches_covered INTEGER NOT NULL,
                branches_total INTEGER NOT NULL,
                file_count INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                files_json TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE api_keys (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                key_hash TEXT NOT NULL UNIQUE,
                key_prefix TEXT NOT NULL,
                project_id TEXT,
                created_at TEXT NOT NULL,
                last_used_at TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE webhooks (
                id TEXT PRIMARY KEY,
                project_id TEXT,
                name TEXT NOT NULL,
                url TEXT NOT NULL,
                format TEXT NOT NULL DEFAULT 'generic',
                secret TEXT,
                events TEXT NOT NULL DEFAULT 'gate_failed',
                enabled INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("CREATE INDEX idx_api_keys_hash ON api_keys(key_hash)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE INDEX idx_snapshots_series_branch ON coverage_snapshots(project_id, target, branch, created_at DESC)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("CREATE INDEX idx_webhooks_project ON webhooks(project_id)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    // Opening via Database::new must repair every missing column and swap indexes cleanly.
    let db = Database::new(&db_url).await.unwrap();
    let settings = db.get_global_settings().await.unwrap();
    assert_eq!(settings.retention_summary, 60);
    db.close().await;

    let pool = sqlx::SqlitePool::connect(&db_url).await.unwrap();
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!indexes.contains(&"idx_api_keys_hash".to_string()));
    assert!(!indexes.contains(&"idx_snapshots_series_branch".to_string()));
    assert!(!indexes.contains(&"idx_webhooks_project".to_string()));
    assert!(indexes.contains(&"idx_snapshots_branch_series".to_string()));
    assert!(indexes.contains(&"idx_source_cache_pinned".to_string()));
    assert!(indexes.contains(&"idx_pr_patch_project_pr_updated".to_string()));
    assert!(indexes.contains(&"idx_webhooks_project_created".to_string()));
    pool.close().await;

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn file_backed_db_cleanly_reclaims_and_closes() {
    let dir = std::env::temp_dir().join(format!("omnivore-wal-w5-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("wal.db");
    let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

    let db = Database::new(&db_url).await.unwrap();
    let snap = make_snapshot("w1", "p-wal", "UNIT", "lcov", "main", Utc::now());
    db.ingest_snapshot(&snap, Some("WAL Project"))
        .await
        .unwrap();
    db.reclaim_space().await.unwrap();
    db.close().await;

    // Reopen and verify data survived checkpoint/close intact.
    let db2 = Database::new(&db_url).await.unwrap();
    let fetched = db2.get_snapshot_by_id("w1").await.unwrap();
    assert!(fetched.is_some());
    db2.close().await;

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn batched_summaries_ordering_newest_series_and_active_webhooks_union_all() {
    let dir = std::env::temp_dir().join(format!("omnivore-ord-w5-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ord.db");
    let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
    let db = Database::new(&db_url).await.unwrap();
    let t0 = Utc::now() - Duration::hours(5);

    // Insert snapshots out of chronological order across 2 projects & 2 series.
    let fixtures = [
        ("s-b2", "proj-b", "UNIT", "lcov", t0 + Duration::minutes(20)),
        (
            "s-a1",
            "proj-a",
            "JVM_UNIT",
            "kover",
            t0 + Duration::minutes(10),
        ),
        (
            "s-a3",
            "proj-a",
            "JVM_UNIT",
            "kover",
            t0 + Duration::minutes(30),
        ),
        (
            "s-a2",
            "proj-a",
            "JVM_UNIT",
            "kover",
            t0 + Duration::minutes(20),
        ),
        ("s-b1", "proj-b", "UNIT", "lcov", t0 + Duration::minutes(5)),
        (
            "s-a-inst",
            "proj-a",
            "ANDROID_INSTRUMENTED",
            "kover",
            t0 + Duration::minutes(40),
        ),
    ];
    for (id, proj, target, source, ts) in fixtures {
        let snap = make_snapshot(id, proj, target, source, "main", ts);
        db.ingest_snapshot(&snap, Some(proj)).await.unwrap();
    }

    let batched = db
        .get_recent_snapshot_summaries_by_project_series(2)
        .await
        .unwrap();
    // Expect strictly sorted by (project_id ASC, target ASC, source ASC, created_at DESC).
    let ids: Vec<&str> = batched.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec!["s-a-inst", "s-a3", "s-a2", "s-b2", "s-b1"]);

    // Covering-index get_newest_series_for_project tests.
    assert_eq!(
        db.get_newest_series_for_project("proj-a", None, None)
            .await
            .unwrap(),
        Some(("ANDROID_INSTRUMENTED".to_string(), "kover".to_string()))
    );
    assert_eq!(
        db.get_newest_series_for_project("proj-a", Some("jvm_unit"), None)
            .await
            .unwrap(),
        Some(("JVM_UNIT".to_string(), "kover".to_string()))
    );
    assert_eq!(
        db.get_newest_series_for_project("proj-nonexistent", None, None)
            .await
            .unwrap(),
        None
    );

    // Active webhooks UNION ALL interleaves global + project webhooks chronologically with zero duplicates.
    let g1 = db
        .create_webhook(
            None,
            "global-1",
            "https://hooks.example.com/g1",
            "generic",
            None,
            "gate_failed",
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let p1 = db
        .create_webhook(
            Some("proj-a"),
            "proj-a-1",
            "https://hooks.example.com/p1",
            "generic",
            None,
            "gate_failed",
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let _other = db
        .create_webhook(
            Some("proj-b"),
            "proj-b-1",
            "https://hooks.example.com/pb",
            "generic",
            None,
            "gate_failed",
        )
        .await
        .unwrap();
    let g2 = db
        .create_webhook(
            None,
            "global-2",
            "https://hooks.example.com/g2",
            "generic",
            None,
            "gate_failed",
        )
        .await
        .unwrap();

    // Disable global-2 directly and verify it is excluded.
    let raw = sqlx::SqlitePool::connect(&db_url).await.unwrap();
    sqlx::query("UPDATE webhooks SET enabled = 0 WHERE id = ?")
        .bind(&g2.id)
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;

    let active = db.list_active_webhooks_for_project("proj-a").await.unwrap();
    let active_ids: Vec<&str> = active.iter().map(|w| w.id.as_str()).collect();
    assert_eq!(active_ids, vec![g1.id.as_str(), p1.id.as_str()]);

    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn prune_source_cache_evicts_expired_pinned_and_floating_entries_only() {
    let dir = std::env::temp_dir().join(format!("omnivore-src-w5-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("src.db");
    let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
    let db = Database::new(&db_url).await.unwrap();

    let fresh = Utc::now().to_rfc3339();
    let old_floating = (Utc::now() - Duration::hours(2)).to_rfc3339();
    let old_pinned = (Utc::now() - Duration::days(45)).to_rfc3339();

    let raw = sqlx::SqlitePool::connect(&db_url).await.unwrap();
    for (path, commit_ref, fetched_at) in [
        ("src/float_old.rs", "", &old_floating),
        ("src/float_fresh.rs", "", &fresh),
        ("src/pin_old.rs", "abc123", &old_pinned),
        ("src/pin_fresh.rs", "def456", &fresh),
    ] {
        sqlx::query(
            "INSERT INTO source_cache (repo, path, commit_ref, content, fetched_at)
             VALUES ('org/repo', ?, ?, 'fn main() {}', ?)",
        )
        .bind(path)
        .bind(commit_ref)
        .bind(fetched_at)
        .execute(&raw)
        .await
        .unwrap();
    }

    let removed = db.prune_source_cache().await.unwrap();
    assert_eq!(removed, 2);

    let remaining: Vec<String> = sqlx::query_scalar("SELECT path FROM source_cache ORDER BY path")
        .fetch_all(&raw)
        .await
        .unwrap();
    assert_eq!(remaining, vec!["src/float_fresh.rs", "src/pin_fresh.rs"]);

    raw.close().await;
    db.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
