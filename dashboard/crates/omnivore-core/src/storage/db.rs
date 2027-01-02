use crate::model::api_key::{ApiKey, ApiKeyCreated};
use crate::model::coverage::{CoverageSnapshot, SnapshotSummary};
use crate::model::project::{CreateProject, Project};
use crate::model::session::Session;
use crate::model::settings::GlobalSettings;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};
use std::str::FromStr;
use std::time::Duration;

/// Result of the ratchet check performed during ingest.
#[derive(Debug, Default)]
pub struct RatchetResult {
    pub line_floor_violated: bool,
    pub branch_floor_violated: bool,
    pub line_floor: Option<f64>,
    pub branch_floor: Option<f64>,
}

/// Stored ratchet floors for a single `(project_id, target, source)` series.
#[derive(Debug, Clone)]
pub struct SeriesRatchet {
    pub project_id: String,
    pub target: String,
    pub source: String,
    pub line_floor: Option<f64>,
    pub branch_floor: Option<f64>,
}

#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
    /// Resolved once at construction rather than read from the environment on
    /// every ingest.
    ///
    /// Reading it per call made the setting process-global *state*, which meant
    /// a test could not exercise the closed mode without changing behaviour for
    /// every other test running at the same moment — and that is exactly what
    /// happened: `project_autocreate_can_be_disabled` set the variable while
    /// ~40 concurrent `#[tokio::test]`s were ingesting, so an unrelated test
    /// occasionally got a refusal it never asked for. A suite that fails
    /// roughly one run in ten teaches people to press re-run, which is worse
    /// than no suite.
    allow_project_autocreate: bool,
    /// Which snapshots may raise a ratchet floor. Resolved once, for the same
    /// reason as `allow_project_autocreate`.
    ratchet: RatchetPolicy,
}

impl Database {
    pub async fn new(database_url: &str) -> Result<Self, sqlx::Error> {
        // Connection-level PRAGMAs must be set per connection, not once against
        // a pooled connection — `PRAGMA foreign_keys = ON` executed as a plain
        // query only applies to whichever of the pool's connections ran it, so
        // ON DELETE CASCADE silently did nothing on the other four.
        //
        // WAL + a busy timeout matter for the self-hosted case: with the
        // default rollback journal, a page render reading while an ingest
        // writes fails outright with SQLITE_BUSY instead of waiting.
        let is_memory = database_url.contains(":memory:");
        let mut options = SqliteConnectOptions::from_str(database_url)?
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .auto_vacuum(SqliteAutoVacuum::Incremental)
            .busy_timeout(Duration::from_secs(5))
            // 16 MiB page cache (negative = KiB) and in-memory temp tables avoid
            // disk spills on window-function sorts and hot summary queries.
            .pragma("cache_size", "-16000")
            .pragma("temp_store", "MEMORY");

        if !is_memory {
            // 64 MiB memory-mapped I/O accelerates read-heavy dashboard queries
            // on file-backed databases; silently ignored on platforms without mmap.
            // Cap retained WAL/journal size to 64 MiB so large batch ingests or
            // deletions do not leave a permanently bloated -wal file on disk.
            options = options
                .pragma("mmap_size", "67108864")
                .pragma("journal_size_limit", "67108864");
        }

        // In-memory SQLite databases are scoped to a single connection; opening
        // multiple pooled connections creates distinct empty databases.
        let max_connections = if is_memory {
            1
        } else {
            std::env::var("OMNIVORE_DB_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .map(|n| n.clamp(2, 32))
                .unwrap_or(8)
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await?;

        let db = Self {
            pool,
            allow_project_autocreate: auto_create_projects(),
            ratchet: RatchetPolicy::from_env(),
        };
        db.run_migrations().await?;
        Ok(db)
    }

    /// Override whether ingest may create unseen projects.
    ///
    /// The environment decides this for a real server; this exists so a test
    /// can pin the setting on one `Database` without mutating process state
    /// that every other concurrently-running test also reads.
    /// Whether ingest may create a project it has not seen before.
    pub fn allows_project_autocreate(&self) -> bool {
        self.allow_project_autocreate
    }

    pub fn with_project_autocreate(mut self, allowed: bool) -> Self {
        self.allow_project_autocreate = allowed;
        self
    }

    /// Override which snapshots may raise a ratchet floor; see
    /// [`with_project_autocreate`](Self::with_project_autocreate) for why.
    pub fn with_ratchet_policy(mut self, policy: RatchetPolicy) -> Self {
        self.ratchet = policy;
        self
    }

    /// Table creation DDL, shared with the build-time sqlx database.
    ///
    /// See `crates/omnivore-core/schema.sql` for why this lives in a file
    /// rather than inline here.
    pub const SCHEMA_SQL: &'static str = include_str!("../../schema.sql");

    async fn table_columns(
        &self,
        table: &'static str,
    ) -> Result<std::collections::HashSet<String>, sqlx::Error> {
        // `table` is always a compile-time constant from our own schema.
        let cols: Vec<String> = match table {
            "coverage_snapshots" => {
                sqlx::query_scalar("SELECT name FROM pragma_table_info('coverage_snapshots')")
                    .fetch_all(&self.pool)
                    .await?
            }
            "projects" => {
                sqlx::query_scalar("SELECT name FROM pragma_table_info('projects')")
                    .fetch_all(&self.pool)
                    .await?
            }
            "settings" => {
                sqlx::query_scalar("SELECT name FROM pragma_table_info('settings')")
                    .fetch_all(&self.pool)
                    .await?
            }
            _ => Vec::new(),
        };
        Ok(cols.into_iter().collect())
    }

    async fn run_migrations(&self) -> Result<(), sqlx::Error> {
        // Order matters, in three phases.
        //
        // On an *existing* database `CREATE TABLE IF NOT EXISTS` is a no-op, so
        // a table keeps whatever columns it already had. Any index over a
        // column that only the ALTER phase adds must therefore be created
        // *after* that phase — otherwise upgrading an older deployment fails
        // with "no such column" and the server refuses to start. Indexes are
        // split out by inspection rather than by convention so this cannot
        // regress when a new index is added to schema.sql.
        let (indexes, tables): (Vec<&str>, Vec<&str>) =
            Self::schema_statements().partition(|s| Self::is_create_index(s));

        // Phase 1: tables and seed rows. Creates everything on a fresh install;
        // no-ops on an existing one.
        for statement in tables {
            sqlx::query(statement).execute(&self.pool).await?;
        }

        // Phase 2: the individually guarded ALTER TABLEs below upgrade databases
        // created by earlier versions (or interrupted mid-upgrade). They are
        // no-ops on a fresh database.
        let snapshot_cols = self.table_columns("coverage_snapshots").await?;
        if !snapshot_cols.contains("source") {
            sqlx::query(
                "ALTER TABLE coverage_snapshots ADD COLUMN source TEXT NOT NULL DEFAULT 'omnivore-agent'",
            )
            .execute(&self.pool)
            .await?;
        }

        let project_cols = self.table_columns("projects").await?;
        for (col, ddl) in [
            (
                "github_repo",
                "ALTER TABLE projects ADD COLUMN github_repo TEXT",
            ),
            (
                "source_root",
                "ALTER TABLE projects ADD COLUMN source_root TEXT",
            ),
            (
                "line_threshold",
                "ALTER TABLE projects ADD COLUMN line_threshold REAL",
            ),
            (
                "branch_threshold",
                "ALTER TABLE projects ADD COLUMN branch_threshold REAL",
            ),
            (
                "line_warn_threshold",
                "ALTER TABLE projects ADD COLUMN line_warn_threshold REAL",
            ),
            (
                "branch_warn_threshold",
                "ALTER TABLE projects ADD COLUMN branch_warn_threshold REAL",
            ),
            ("tags", "ALTER TABLE projects ADD COLUMN tags TEXT"),
            (
                "ratchet_enabled",
                "ALTER TABLE projects ADD COLUMN ratchet_enabled INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "ratchet_line_floor",
                "ALTER TABLE projects ADD COLUMN ratchet_line_floor REAL",
            ),
            (
                "ratchet_branch_floor",
                "ALTER TABLE projects ADD COLUMN ratchet_branch_floor REAL",
            ),
            (
                "patch_threshold",
                "ALTER TABLE projects ADD COLUMN patch_threshold REAL",
            ),
        ] {
            if !project_cols.contains(col) {
                sqlx::query(ddl).execute(&self.pool).await?;
            }
        }

        let settings_cols = self.table_columns("settings").await?;
        for (col, ddl) in [
            (
                "default_line_warn_threshold",
                "ALTER TABLE settings ADD COLUMN default_line_warn_threshold REAL NOT NULL DEFAULT 0.5",
            ),
            (
                "default_branch_warn_threshold",
                "ALTER TABLE settings ADD COLUMN default_branch_warn_threshold REAL NOT NULL DEFAULT 0.5",
            ),
            (
                "retention_full",
                "ALTER TABLE settings ADD COLUMN retention_full INTEGER NOT NULL DEFAULT 30",
            ),
            (
                "retention_summary",
                "ALTER TABLE settings ADD COLUMN retention_summary INTEGER NOT NULL DEFAULT 60",
            ),
        ] {
            if !settings_cols.contains(col) {
                sqlx::query(ddl).execute(&self.pool).await?;
            }
        }

        // Phase 3: indexes, now that every column they reference exists.
        // Drop legacy redundant/superseded indexes before creating current ones.
        for obsolete_index in [
            "DROP INDEX IF EXISTS idx_api_keys_hash",
            "DROP INDEX IF EXISTS idx_snapshots_series_branch",
            "DROP INDEX IF EXISTS idx_webhooks_project",
        ] {
            sqlx::query(obsolete_index).execute(&self.pool).await?;
        }
        for statement in indexes {
            sqlx::query(statement).execute(&self.pool).await?;
        }

        Ok(())
    }

    /// Split [`Self::SCHEMA_SQL`] into executable statements.
    ///
    /// Statements are separated by a semicolon at end of line; comment lines are
    /// stripped first, so a statement preceded by a comment block is not
    /// mistaken for a comment and skipped whole.
    /// Whether a schema statement creates an index, in any of the forms SQLite
    /// accepts (`CREATE INDEX`, `CREATE UNIQUE INDEX`) and however the words
    /// are spaced or wrapped across lines.
    fn is_create_index(statement: &str) -> bool {
        let mut words = statement.split_whitespace().map(str::to_ascii_uppercase);
        match (words.next().as_deref(), words.next().as_deref()) {
            (Some("CREATE"), Some("INDEX")) => true,
            (Some("CREATE"), Some("UNIQUE")) => words.next().as_deref() == Some("INDEX"),
            _ => false,
        }
    }

    fn schema_statements() -> impl Iterator<Item = &'static str> {
        Self::SCHEMA_SQL.split(";\n").filter_map(|chunk| {
            let mut rest = chunk.trim_start();
            while let Some(stripped) = rest.strip_prefix("--") {
                rest = stripped
                    .find('\n')
                    .map(|i| &stripped[i + 1..])
                    .unwrap_or("")
                    .trim_start();
            }
            let rest = rest.trim();
            if rest.is_empty() { None } else { Some(rest) }
        })
    }

    // -- Projects --

    pub async fn create_project(&self, input: &CreateProject) -> Result<Project, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO projects (id, name, description, github_repo, source_root, line_threshold, branch_threshold, line_warn_threshold, branch_warn_threshold, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&input.id)
        .bind(&input.name)
        .bind(&input.description)
        .bind(&input.github_repo)
        .bind(&input.source_root)
        .bind(input.line_threshold)
        .bind(input.branch_threshold)
        .bind(input.line_warn_threshold)
        .bind(input.branch_warn_threshold)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        self.get_project(&input.id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn get_project(&self, id: &str) -> Result<Option<Project>, sqlx::Error> {
        sqlx::query_as!(
            Project,
            r#"SELECT id as "id!: String", name,
                      description as "description: String",
                      github_repo as "github_repo: String",
                      source_root as "source_root: String",
                      line_threshold as "line_threshold: f64",
                      branch_threshold as "branch_threshold: f64",
                      line_warn_threshold as "line_warn_threshold: f64",
                      branch_warn_threshold as "branch_warn_threshold: f64",
                      patch_threshold as "patch_threshold: f64",
                      tags as "tags: String",
                      ratchet_enabled as "ratchet_enabled!: bool",
                      ratchet_line_floor as "ratchet_line_floor: f64",
                      ratchet_branch_floor as "ratchet_branch_floor: f64",
                      created_at as "created_at!: DateTime<Utc>",
                      updated_at as "updated_at!: DateTime<Utc>"
               FROM projects WHERE id = ?"#,
            id
        )
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn list_projects(&self) -> Result<Vec<Project>, sqlx::Error> {
        sqlx::query_as!(
            Project,
            r#"SELECT id as "id!: String", name,
                      description as "description: String",
                      github_repo as "github_repo: String",
                      source_root as "source_root: String",
                      line_threshold as "line_threshold: f64",
                      branch_threshold as "branch_threshold: f64",
                      line_warn_threshold as "line_warn_threshold: f64",
                      branch_warn_threshold as "branch_warn_threshold: f64",
                      patch_threshold as "patch_threshold: f64",
                      tags as "tags: String",
                      ratchet_enabled as "ratchet_enabled!: bool",
                      ratchet_line_floor as "ratchet_line_floor: f64",
                      ratchet_branch_floor as "ratchet_branch_floor: f64",
                      created_at as "created_at!: DateTime<Utc>",
                      updated_at as "updated_at!: DateTime<Utc>"
               FROM projects ORDER BY name"#
        )
        .fetch_all(&self.pool)
        .await
    }

    pub async fn update_project_settings(
        &self,
        id: &str,
        github_repo: Option<&str>,
        source_root: Option<&str>,
    ) -> Result<Option<Project>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE projects SET github_repo = COALESCE(?, github_repo),
                                 source_root = COALESCE(?, source_root),
                                 updated_at = ? WHERE id = ?",
        )
        .bind(github_repo)
        .bind(source_root)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;

        self.get_project(id).await
    }

    /// Replace a project's GitHub repository and source root directly (used by
    /// the settings UI, where clearing an input sets the field back to NULL).
    pub async fn set_project_repository(
        &self,
        id: &str,
        github_repo: Option<&str>,
        source_root: Option<&str>,
    ) -> Result<Option<Project>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE projects SET github_repo = ?, source_root = ?, updated_at = ? WHERE id = ?",
        )
        .bind(github_repo)
        .bind(source_root)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;

        self.get_project(id).await
    }

    /// Update only a project's `source_root` without touching `github_repo`,
    /// preventing a concurrent non-admin settings submit from reverting an
    /// admin's `github_repo` change.
    pub async fn update_project_source_root(
        &self,
        id: &str,
        source_root: Option<&str>,
    ) -> Result<Option<Project>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE projects SET source_root = ?, updated_at = ? WHERE id = ?")
            .bind(source_root)
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;

        self.get_project(id).await
    }

    /// Delete a project and everything that references it.
    ///
    /// Runs in one transaction so a failure part-way through can't leave
    /// orphaned snapshots or, worse, live API keys pointing at a project that
    /// no longer exists.
    pub async fn delete_project(&self, id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;

        sqlx::query("DELETE FROM coverage_snapshots WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM series_ratchets WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM pr_patch_coverage WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM webhooks WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Project-scoped keys authorise uploads to this project; they must not
        // outlive it. The schema declares ON DELETE CASCADE, but deleting
        // explicitly keeps this correct regardless of the foreign_keys pragma.
        sqlx::query("DELETE FROM api_keys WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM projects WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await
    }

    // -- Global settings --

    async fn get_global_settings_with<'e, E>(executor: E) -> Result<GlobalSettings, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
    {
        let row = sqlx::query_as::<_, (f64, f64, f64, f64, i64, i64)>(
            "SELECT default_line_threshold, default_branch_threshold, default_line_warn_threshold, default_branch_warn_threshold, retention_full, retention_summary FROM settings WHERE id = 1",
        )
        .fetch_optional(executor)
        .await?;

        Ok(row
            .map(|(lt, bt, lwt, bwt, rf, rs)| GlobalSettings {
                default_line_threshold: lt,
                default_branch_threshold: bt,
                default_line_warn_threshold: lwt,
                default_branch_warn_threshold: bwt,
                retention_full: rf,
                retention_summary: rs,
            })
            .unwrap_or_default())
    }

    pub async fn get_global_settings(&self) -> Result<GlobalSettings, sqlx::Error> {
        Self::get_global_settings_with(&self.pool).await
    }

    pub async fn update_global_settings(
        &self,
        settings: &GlobalSettings,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE settings SET default_line_threshold = ?, default_branch_threshold = ?, default_line_warn_threshold = ?, default_branch_warn_threshold = ?, retention_full = ?, retention_summary = ? WHERE id = 1",
        )
        .bind(settings.default_line_threshold)
        .bind(settings.default_branch_threshold)
        .bind(settings.default_line_warn_threshold)
        .bind(settings.default_branch_warn_threshold)
        .bind(settings.retention_full)
        .bind(settings.retention_summary)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- Project thresholds --

    pub async fn update_project_thresholds(
        &self,
        id: &str,
        line_threshold: Option<f64>,
        branch_threshold: Option<f64>,
        line_warn_threshold: Option<f64>,
        branch_warn_threshold: Option<f64>,
        patch_threshold: Option<f64>,
    ) -> Result<Option<Project>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE projects SET line_threshold = ?, branch_threshold = ?, line_warn_threshold = ?, branch_warn_threshold = ?, patch_threshold = ?, updated_at = ? WHERE id = ?",
        )
        .bind(line_threshold)
        .bind(branch_threshold)
        .bind(line_warn_threshold)
        .bind(branch_warn_threshold)
        .bind(patch_threshold)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;

        self.get_project(id).await
    }

    pub async fn update_project_tags(
        &self,
        id: &str,
        tags: Option<&str>,
    ) -> Result<Option<Project>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE projects SET tags = ?, updated_at = ? WHERE id = ?")
            .bind(tags)
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;

        self.get_project(id).await
    }

    // -- Ratchet --

    pub async fn update_project_ratchet(
        &self,
        id: &str,
        enabled: bool,
        line_floor: Option<f64>,
        branch_floor: Option<f64>,
    ) -> Result<Option<Project>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE projects SET ratchet_enabled = ?, ratchet_line_floor = ?, ratchet_branch_floor = ?, updated_at = ? WHERE id = ?",
        )
        .bind(enabled)
        .bind(line_floor)
        .bind(branch_floor)
        .bind(&now)
        .bind(id)
        .execute(&mut *tx)
        .await?;

        // Reset per-series ratchet floors so manually lowering or clearing floors
        // in project settings takes effect immediately.
        sqlx::query("DELETE FROM series_ratchets WHERE project_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;

        if line_floor.is_some() || branch_floor.is_some() {
            sqlx::query(
                "INSERT OR REPLACE INTO series_ratchets (project_id, target, source, line_floor, branch_floor, updated_at)
                 SELECT DISTINCT project_id, target, source, ?, ?, ?
                 FROM coverage_snapshots WHERE project_id = ?",
            )
            .bind(line_floor)
            .bind(branch_floor)
            .bind(&now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        self.get_project(id).await
    }

    pub async fn get_series_ratchet(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
    ) -> Result<Option<SeriesRatchet>, sqlx::Error> {
        let row = sqlx::query_as::<_, (String, String, String, Option<f64>, Option<f64>)>(
            "SELECT project_id, target, source, line_floor, branch_floor
             FROM series_ratchets
             WHERE project_id = ? AND target = ? AND source = ?",
        )
        .bind(project_id)
        .bind(target)
        .bind(source)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(
            |(project_id, target, source, line_floor, branch_floor)| SeriesRatchet {
                project_id,
                target,
                source,
                line_floor,
                branch_floor,
            },
        ))
    }

    pub async fn list_series_ratchets(
        &self,
        project_id: &str,
    ) -> Result<Vec<SeriesRatchet>, sqlx::Error> {
        let rows = sqlx::query_as::<_, (String, String, String, Option<f64>, Option<f64>)>(
            "SELECT project_id, target, source, line_floor, branch_floor
             FROM series_ratchets
             WHERE project_id = ?
             ORDER BY target, source",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(
                |(project_id, target, source, line_floor, branch_floor)| SeriesRatchet {
                    project_id,
                    target,
                    source,
                    line_floor,
                    branch_floor,
                },
            )
            .collect())
    }

    /// Advance ratchet floors for a single `(project_id, target, source)` series.
    #[allow(clippy::too_many_arguments)]
    async fn advance_series_ratchet_floor(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        project_id: &str,
        target: &str,
        source: &str,
        initial_line_floor: Option<f64>,
        initial_branch_floor: Option<f64>,
        new_line_rate: f64,
        new_branch_rate: f64,
    ) -> Result<(), sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        let line_val = initial_line_floor.unwrap_or(0.0).max(new_line_rate);
        let branch_val = initial_branch_floor.unwrap_or(0.0).max(new_branch_rate);
        sqlx::query(
            "INSERT INTO series_ratchets (project_id, target, source, line_floor, branch_floor, updated_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(project_id, target, source) DO UPDATE SET
               line_floor = MAX(COALESCE(series_ratchets.line_floor, 0), excluded.line_floor),
               branch_floor = MAX(COALESCE(series_ratchets.branch_floor, 0), excluded.branch_floor),
               updated_at = excluded.updated_at",
        )
        .bind(project_id)
        .bind(target)
        .bind(source)
        .bind(line_val)
        .bind(branch_val)
        .bind(&now)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Advance project-level ratchet floors if new rates are higher. Uses MAX in SQL for atomicity.
    async fn advance_ratchet_floor(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        project_id: &str,
        new_line_rate: f64,
        new_branch_rate: f64,
    ) -> Result<(), sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE projects SET
               ratchet_line_floor = MAX(COALESCE(ratchet_line_floor, 0), ?),
               ratchet_branch_floor = MAX(COALESCE(ratchet_branch_floor, 0), ?),
               updated_at = ?
             WHERE id = ? AND ratchet_enabled = 1",
        )
        .bind(new_line_rate)
        .bind(new_branch_rate)
        .bind(&now)
        .bind(project_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Get recent ingest activity across all projects.
    pub async fn get_recent_activity(&self, limit: i64) -> Result<Vec<ActivityEntry>, sqlx::Error> {
        sqlx::query_as!(
            ActivityEntry,
            r#"SELECT s.created_at as "created_at!: DateTime<Utc>",
                      s.project_id as "project_id!: String",
                      p.name as "project_name!: String",
                      s.target as "target!: String",
                      s.commit_sha as "commit_sha: String",
                      s.line_rate as "line_rate!: f64",
                      s.branch_rate as "branch_rate!: f64",
                      s.lines_covered as "lines_covered!: i64",
                      s.lines_total as "lines_total!: i64"
               FROM coverage_snapshots s
               JOIN projects p ON s.project_id = p.id
               ORDER BY s.created_at DESC
               LIMIT ?"#,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Get recent ingest activity for a specific project.
    pub async fn get_project_activity(
        &self,
        project_id: &str,
        limit: i64,
    ) -> Result<Vec<ActivityEntry>, sqlx::Error> {
        sqlx::query_as!(
            ActivityEntry,
            r#"SELECT s.created_at as "created_at!: DateTime<Utc>",
                      s.project_id as "project_id!: String",
                      p.name as "project_name!: String",
                      s.target as "target!: String",
                      s.commit_sha as "commit_sha: String",
                      s.line_rate as "line_rate!: f64",
                      s.branch_rate as "branch_rate!: f64",
                      s.lines_covered as "lines_covered!: i64",
                      s.lines_total as "lines_total!: i64"
               FROM coverage_snapshots s
               JOIN projects p ON s.project_id = p.id
               WHERE s.project_id = ?
               ORDER BY s.created_at DESC
               LIMIT ?"#,
            project_id,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Get recent ingest activity for a specific project on a specific branch.
    pub async fn get_project_activity_for_branch(
        &self,
        project_id: &str,
        branch: &str,
        limit: i64,
    ) -> Result<Vec<ActivityEntry>, sqlx::Error> {
        sqlx::query_as!(
            ActivityEntry,
            r#"SELECT s.created_at as "created_at!: DateTime<Utc>",
                      s.project_id as "project_id!: String",
                      p.name as "project_name!: String",
                      s.target as "target!: String",
                      s.commit_sha as "commit_sha: String",
                      s.line_rate as "line_rate!: f64",
                      s.branch_rate as "branch_rate!: f64",
                      s.lines_covered as "lines_covered!: i64",
                      s.lines_total as "lines_total!: i64"
               FROM coverage_snapshots s
               JOIN projects p ON s.project_id = p.id
               WHERE s.project_id = ? AND s.branch = ?
               ORDER BY s.created_at DESC
               LIMIT ?"#,
            project_id,
            branch,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    // -- API Keys --

    fn hash_key(raw_key: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(raw_key.as_bytes());
        hex::encode(hasher.finalize())
    }

    pub async fn create_api_key(
        &self,
        name: &str,
        project_id: Option<&str>,
    ) -> Result<ApiKeyCreated, sqlx::Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let raw_key = format!(
            "omni_{}{}",
            uuid::Uuid::new_v4().simple(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let key_prefix = raw_key[..12].to_string();
        let key_hash = Self::hash_key(&raw_key);
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            "INSERT INTO api_keys (id, name, key_hash, key_prefix, project_id, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(name)
        .bind(&key_hash)
        .bind(&key_prefix)
        .bind(project_id)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        Ok(ApiKeyCreated {
            id,
            name: name.to_string(),
            key: raw_key,
            key_prefix,
            project_id: project_id.map(String::from),
        })
    }

    pub async fn list_api_keys(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<ApiKey>, sqlx::Error> {
        match project_id {
            None => {
                sqlx::query_as!(
                    ApiKey,
                    r#"SELECT id as "id!: String",
                              name as "name!: String",
                              key_prefix as "key_prefix!: String",
                              key_hash as "key_hash!: String",
                              project_id as "project_id: String",
                              created_at as "created_at!: DateTime<Utc>",
                              last_used_at as "last_used_at: DateTime<Utc>"
                       FROM api_keys
                       WHERE project_id IS NULL
                       ORDER BY created_at DESC"#
                )
                .fetch_all(&self.pool)
                .await
            }
            Some(pid) => {
                sqlx::query_as!(
                    ApiKey,
                    r#"SELECT id as "id!: String",
                              name as "name!: String",
                              key_prefix as "key_prefix!: String",
                              key_hash as "key_hash!: String",
                              project_id as "project_id: String",
                              created_at as "created_at!: DateTime<Utc>",
                              last_used_at as "last_used_at: DateTime<Utc>"
                       FROM api_keys
                       WHERE project_id = ?
                       ORDER BY created_at DESC"#,
                    pid
                )
                .fetch_all(&self.pool)
                .await
            }
        }
    }

    pub async fn delete_api_key(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM api_keys WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Delete a global API key (`project_id IS NULL`), returning whether a row was removed.
    pub async fn delete_global_api_key(&self, id: &str) -> Result<bool, sqlx::Error> {
        let res = sqlx::query("DELETE FROM api_keys WHERE id = ? AND project_id IS NULL")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Delete a project-scoped API key only if it belongs to `project_id`.
    /// Prevents a writer on project A from deleting a global key or project B's key.
    pub async fn delete_project_api_key(
        &self,
        id: &str,
        project_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let res = sqlx::query("DELETE FROM api_keys WHERE id = ? AND project_id = ?")
            .bind(id)
            .bind(project_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn validate_api_key(&self, raw_key: &str) -> Result<Option<ApiKey>, sqlx::Error> {
        let key_hash = Self::hash_key(raw_key);
        let result = sqlx::query_as!(
            ApiKey,
            r#"SELECT id as "id!: String",
                      name as "name!: String",
                      key_prefix as "key_prefix!: String",
                      key_hash as "key_hash!: String",
                      project_id as "project_id: String",
                      created_at as "created_at!: DateTime<Utc>",
                      last_used_at as "last_used_at: DateTime<Utc>"
               FROM api_keys
               WHERE key_hash = ?"#,
            key_hash
        )
        .fetch_optional(&self.pool)
        .await?;

        if let Some(ref key) = result {
            let now = Utc::now();
            let should_touch = key
                .last_used_at
                .is_none_or(|prev| (now - prev).num_seconds() >= 60);
            if should_touch {
                let cutoff = (now - chrono::Duration::seconds(60)).to_rfc3339();
                // Conditional UPDATE prevents thundering-herd write contention when
                // concurrent requests cross the 60s boundary simultaneously.
                let _ = sqlx::query(
                    "UPDATE api_keys SET last_used_at = ?
                     WHERE id = ? AND (last_used_at IS NULL OR last_used_at < ?)",
                )
                .bind(now.to_rfc3339())
                .bind(&key.id)
                .bind(cutoff)
                .execute(&self.pool)
                .await;
            }
        }

        Ok(result)
    }

    pub async fn any_api_keys_exist(&self) -> Result<bool, sqlx::Error> {
        let exists: i32 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM api_keys)")
            .fetch_one(&self.pool)
            .await?;
        Ok(exists != 0)
    }

    // -- Coverage snapshots --

    pub async fn insert_snapshot(&self, snapshot: &CoverageSnapshot) -> Result<(), sqlx::Error> {
        let created_at = snapshot.created_at.to_rfc3339();
        sqlx::query(
            "INSERT INTO coverage_snapshots
             (id, project_id, commit_sha, branch, target, source, line_rate, branch_rate,
              lines_covered, lines_total, branches_covered, branches_total,
              file_count, created_at, files_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&snapshot.id)
        .bind(&snapshot.project_id)
        .bind(&snapshot.commit_sha)
        .bind(&snapshot.branch)
        .bind(&snapshot.target)
        .bind(&snapshot.source)
        .bind(snapshot.line_rate)
        .bind(snapshot.branch_rate)
        .bind(snapshot.lines_covered)
        .bind(snapshot.lines_total)
        .bind(snapshot.branches_covered)
        .bind(snapshot.branches_total)
        .bind(snapshot.file_count)
        .bind(&created_at)
        .bind(&snapshot.files_json)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_latest_snapshot(
        &self,
        project_id: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id
        )
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn get_snapshots_for_project(
        &self,
        project_id: &str,
        limit: i64,
    ) -> Result<Vec<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Get the latest snapshot for a project on a specific branch.
    pub async fn get_latest_snapshot_for_branch(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND branch = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id,
            branch
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Get the latest snapshot for a project on a specific branch and `(target, source)` series.
    pub async fn get_latest_snapshot_for_branch_and_series(
        &self,
        project_id: &str,
        branch: &str,
        target: &str,
        source: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND branch = ? AND target = ? AND source = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id,
            branch,
            target,
            source
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Get the latest snapshot for a specific target.
    pub async fn get_latest_snapshot_by_target(
        &self,
        project_id: &str,
        target: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id,
            target
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Get trend data for a specific target.
    pub async fn get_snapshots_for_project_by_target(
        &self,
        project_id: &str,
        target: &str,
        limit: i64,
    ) -> Result<Vec<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            target,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Get a single snapshot by its ID.
    pub async fn get_snapshot_by_id(
        &self,
        id: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE id = ?"#,
            id
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Get a single snapshot's summary columns by ID without reading `files_json`.
    pub async fn get_snapshot_summary_by_id(
        &self,
        id: &str,
    ) -> Result<Option<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE id = ?"#,
            id
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Parse a date query parameter (RFC3339, `YYYY-MM-DD`, or `YYYY-MM-DD HH:MM:SS`)
    /// into a UTC timestamp. Returns `None` for invalid inputs.
    fn parse_date_param(date: &str) -> Option<DateTime<Utc>> {
        if let Ok(dt) = DateTime::parse_from_rfc3339(date) {
            return Some(dt.with_timezone(&Utc));
        }
        if let Ok(d) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d") {
            return d.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc());
        }
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S") {
            return Some(ndt.and_utc());
        }
        None
    }

    fn pick_closer<T>(
        target: DateTime<Utc>,
        before: Option<T>,
        after: Option<T>,
        ts: impl Fn(&T) -> DateTime<Utc>,
    ) -> Option<T> {
        match (before, after) {
            (Some(b), Some(a)) => {
                let db = (target - ts(&b)).abs();
                let da = (ts(&a) - target).abs();
                if db <= da { Some(b) } else { Some(a) }
            }
            (Some(b), None) => Some(b),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Get the snapshot for a target closest to a given date using two indexed
    /// `LIMIT 1` seeks instead of scanning the series with `ABS(JULIANDAY(...))`.
    pub async fn get_snapshot_closest_to_date(
        &self,
        project_id: &str,
        target: &str,
        date: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        let Some(target_dt) = Self::parse_date_param(date) else {
            return Ok(None);
        };
        let target_iso = target_dt.to_rfc3339();
        let (before, after) = tokio::try_join!(
            sqlx::query_as!(
                CoverageSnapshot,
                r#"SELECT id as "id!: String", project_id,
                          commit_sha as "commit_sha: String",
                          branch as "branch: String",
                          target, source, line_rate, branch_rate,
                          lines_covered, lines_total,
                          branches_covered, branches_total, file_count,
                          created_at as "created_at!: DateTime<Utc>",
                          files_json as "files_json: String"
                   FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND created_at <= ?
                   ORDER BY created_at DESC
                   LIMIT 1"#,
                project_id,
                target,
                target_iso
            )
            .fetch_optional(&self.pool),
            sqlx::query_as!(
                CoverageSnapshot,
                r#"SELECT id as "id!: String", project_id,
                          commit_sha as "commit_sha: String",
                          branch as "branch: String",
                          target, source, line_rate, branch_rate,
                          lines_covered, lines_total,
                          branches_covered, branches_total, file_count,
                          created_at as "created_at!: DateTime<Utc>",
                          files_json as "files_json: String"
                   FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND created_at > ?
                   ORDER BY created_at ASC
                   LIMIT 1"#,
                project_id,
                target,
                target_iso
            )
            .fetch_optional(&self.pool),
        )?;
        Ok(Self::pick_closer(target_dt, before, after, |s| {
            s.created_at
        }))
    }

    /// Get the snapshot for a `(target, source)` series closest to a given date
    /// using two indexed O(log N) seeks on `idx_snapshots_series`.
    pub async fn get_snapshot_closest_to_date_by_series(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        date: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        let Some(target_dt) = Self::parse_date_param(date) else {
            return Ok(None);
        };
        let target_iso = target_dt.to_rfc3339();
        let (before, after) = tokio::try_join!(
            sqlx::query_as!(
                CoverageSnapshot,
                r#"SELECT id as "id!: String", project_id,
                          commit_sha as "commit_sha: String",
                          branch as "branch: String",
                          target, source, line_rate, branch_rate,
                          lines_covered, lines_total,
                          branches_covered, branches_total, file_count,
                          created_at as "created_at!: DateTime<Utc>",
                          files_json as "files_json: String"
                   FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND source = ? AND created_at <= ?
                   ORDER BY created_at DESC
                   LIMIT 1"#,
                project_id,
                target,
                source,
                target_iso
            )
            .fetch_optional(&self.pool),
            sqlx::query_as!(
                CoverageSnapshot,
                r#"SELECT id as "id!: String", project_id,
                          commit_sha as "commit_sha: String",
                          branch as "branch: String",
                          target, source, line_rate, branch_rate,
                          lines_covered, lines_total,
                          branches_covered, branches_total, file_count,
                          created_at as "created_at!: DateTime<Utc>",
                          files_json as "files_json: String"
                   FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND source = ? AND created_at > ?
                   ORDER BY created_at ASC
                   LIMIT 1"#,
                project_id,
                target,
                source,
                target_iso
            )
            .fetch_optional(&self.pool),
        )?;
        Ok(Self::pick_closer(target_dt, before, after, |s| {
            s.created_at
        }))
    }

    /// Summary-only variant of [`Self::get_snapshot_closest_to_date_by_series`]
    /// that skips reading `files_json` (used for export baseline deltas).
    pub async fn get_snapshot_summary_closest_to_date_by_series(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        date: &str,
    ) -> Result<Option<SnapshotSummary>, sqlx::Error> {
        let Some(target_dt) = Self::parse_date_param(date) else {
            return Ok(None);
        };
        let target_iso = target_dt.to_rfc3339();
        let (before, after) = tokio::try_join!(
            sqlx::query_as!(
                SnapshotSummary,
                r#"SELECT id as "id!: String", project_id,
                          commit_sha as "commit_sha: String",
                          branch as "branch: String",
                          target, source, line_rate, branch_rate,
                          lines_covered, lines_total,
                          branches_covered, branches_total, file_count,
                          created_at as "created_at!: DateTime<Utc>"
                   FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND source = ? AND created_at <= ?
                   ORDER BY created_at DESC
                   LIMIT 1"#,
                project_id,
                target,
                source,
                target_iso
            )
            .fetch_optional(&self.pool),
            sqlx::query_as!(
                SnapshotSummary,
                r#"SELECT id as "id!: String", project_id,
                          commit_sha as "commit_sha: String",
                          branch as "branch: String",
                          target, source, line_rate, branch_rate,
                          lines_covered, lines_total,
                          branches_covered, branches_total, file_count,
                          created_at as "created_at!: DateTime<Utc>"
                   FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND source = ? AND created_at > ?
                   ORDER BY created_at ASC
                   LIMIT 1"#,
                project_id,
                target,
                source,
                target_iso
            )
            .fetch_optional(&self.pool),
        )?;
        Ok(Self::pick_closer(target_dt, before, after, |s| {
            s.created_at
        }))
    }

    /// Get distinct targets that have snapshots for a project.
    ///
    /// Target-only view (aggregated across sources) — used by the badge, embed,
    /// and export endpoints whose contract is keyed on target alone.
    pub async fn get_targets_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<String>, sqlx::Error> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT target FROM coverage_snapshots WHERE project_id = ? ORDER BY target",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Get the distinct `(target, source)` series that have snapshots for a
    /// project. A "series" is the unit the dashboard trends and prunes on, so a
    /// project measured by two tools for the same target shows as two series.
    pub async fn get_series_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT DISTINCT target, source FROM coverage_snapshots
             WHERE project_id = ? ORDER BY target, source",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Return the single most recently uploaded `(target, source)` series
    /// matching optional case-insensitive `target` / `source` filters in one
    /// covering-index query over `idx_snapshots_series`.
    pub async fn get_newest_series_for_project(
        &self,
        project_id: &str,
        target: Option<&str>,
        source: Option<&str>,
    ) -> Result<Option<(String, String)>, sqlx::Error> {
        sqlx::query_as::<_, (String, String)>(
            "SELECT target, source
             FROM (
                 SELECT target, source, MAX(created_at) AS latest_at
                 FROM coverage_snapshots
                 WHERE project_id = ?
                   AND (? IS NULL OR LOWER(target) = LOWER(?))
                   AND (? IS NULL OR LOWER(source) = LOWER(?))
                 GROUP BY target, source
             )
             ORDER BY latest_at DESC
             LIMIT 1",
        )
        .bind(project_id)
        .bind(target)
        .bind(target)
        .bind(source)
        .bind(source)
        .fetch_optional(&self.pool)
        .await
    }

    /// Get the latest snapshot for a specific `(target, source)` series.
    pub async fn get_latest_snapshot_by_series(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
    ) -> Result<Option<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id,
            target,
            source
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Get trend data (most-recent first) for a specific `(target, source)` series.
    pub async fn get_snapshots_for_project_by_series(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        limit: i64,
    ) -> Result<Vec<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            target,
            source,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    // -- Lightweight summary-only snapshot queries (omit files_json) --

    /// Latest snapshot metadata for a project without loading JSON blobs.
    pub async fn get_latest_snapshot_summary(
        &self,
        project_id: &str,
    ) -> Result<Option<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE project_id = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Recent snapshot summaries for a project (most-recent first) without JSON blobs.
    pub async fn get_snapshot_summaries_for_project(
        &self,
        project_id: &str,
        limit: i64,
    ) -> Result<Vec<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE project_id = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Latest snapshot summary for a `(target, source)` series without JSON blobs.
    pub async fn get_latest_snapshot_summary_by_series(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
    ) -> Result<Option<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id,
            target,
            source
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Trend summaries (most-recent first) for a `(target, source)` series without JSON blobs.
    pub async fn get_snapshot_summaries_by_series(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        limit: i64,
    ) -> Result<Vec<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            target,
            source,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    // -- Branch-filtered queries --

    /// Distinct non-empty branch names recorded for a project.
    pub async fn get_branches_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT branch FROM coverage_snapshots
             WHERE project_id = ? AND branch IS NOT NULL AND branch != ''
             ORDER BY branch",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await
    }

    /// Distinct `(target, source)` series recorded on a specific branch.
    pub async fn get_series_for_project_on_branch(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        sqlx::query_as::<_, (String, String)>(
            "SELECT DISTINCT target, source FROM coverage_snapshots
             WHERE project_id = ? AND branch = ?
             ORDER BY target, source",
        )
        .bind(project_id)
        .bind(branch)
        .fetch_all(&self.pool)
        .await
    }

    /// Latest snapshot summary for a project on a specific branch.
    pub async fn get_latest_snapshot_summary_for_branch(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<Option<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE project_id = ? AND branch = ?
               ORDER BY created_at DESC
               LIMIT 1"#,
            project_id,
            branch
        )
        .fetch_optional(&self.pool)
        .await
    }

    /// Recent full snapshots for a `(target, source)` series filtered to a branch.
    pub async fn get_snapshots_for_project_by_series_and_branch(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        branch: &str,
        limit: i64,
    ) -> Result<Vec<CoverageSnapshot>, sqlx::Error> {
        sqlx::query_as!(
            CoverageSnapshot,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>",
                      files_json as "files_json: String"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ? AND branch = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            target,
            source,
            branch,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Trend summaries for a `(target, source)` series filtered to a branch.
    pub async fn get_snapshot_summaries_by_series_and_branch(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        branch: &str,
        limit: i64,
    ) -> Result<Vec<SnapshotSummary>, sqlx::Error> {
        sqlx::query_as!(
            SnapshotSummary,
            r#"SELECT id as "id!: String", project_id,
                      commit_sha as "commit_sha: String",
                      branch as "branch: String",
                      target, source, line_rate, branch_rate,
                      lines_covered, lines_total,
                      branches_covered, branches_total, file_count,
                      created_at as "created_at!: DateTime<Utc>"
               FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ? AND branch = ?
               ORDER BY created_at DESC
               LIMIT ?"#,
            project_id,
            target,
            source,
            branch,
            limit
        )
        .fetch_all(&self.pool)
        .await
    }

    // -- Source cache --

    /// How long cached source stays servable when it was fetched without a
    /// pinned commit.
    ///
    /// An entry keyed by a real commit SHA is immutable and never needs to
    /// expire. An entry keyed by the empty ref was fetched from a moving
    /// branch head, so it goes stale the moment anyone pushes — and, with no
    /// expiry at all, the file view showed whatever was fetched first for the
    /// life of the database.
    const FLOATING_SOURCE_TTL_SECONDS: i64 = 60 * 60;

    /// Maximum age for pinned-commit cached source blobs before housekeeping evicts them.
    const PINNED_SOURCE_TTL_DAYS: i64 = 30;

    /// Look up cached source content.
    ///
    /// Entries fetched against a floating ref are ignored once older than
    /// [`Self::FLOATING_SOURCE_TTL_SECONDS`], so the caller re-fetches instead
    /// of rendering stale source against current coverage line numbers — a
    /// mismatch that shows covered/uncovered marks against the wrong lines.
    pub async fn get_cached_source(
        &self,
        repo: &str,
        path: &str,
        commit_ref: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT content, fetched_at FROM source_cache
             WHERE repo = ? AND path = ? AND commit_ref = ?",
        )
        .bind(repo)
        .bind(path)
        .bind(commit_ref)
        .fetch_optional(&self.pool)
        .await?;

        let Some((content, fetched_at)) = row else {
            return Ok(None);
        };

        if !commit_ref.is_empty() {
            // Pinned to an immutable commit — always fresh.
            return Ok(Some(content));
        }

        let is_fresh = DateTime::parse_from_rfc3339(&fetched_at)
            .map(|t| {
                (Utc::now() - t.with_timezone(&Utc)).num_seconds()
                    < Self::FLOATING_SOURCE_TTL_SECONDS
            })
            // An unparseable timestamp predates this check; treat it as stale
            // and re-fetch rather than serving something of unknown age.
            .unwrap_or(false);

        Ok(if is_fresh { Some(content) } else { None })
    }

    /// Delete cached source that can no longer be served (expired floating refs
    /// and pinned blobs older than [`Self::PINNED_SOURCE_TTL_DAYS`]).
    ///
    /// Source blobs are by far the largest thing in the database, and nothing
    /// used to remove them — a dashboard accumulated every file anyone had ever
    /// viewed, forever.
    pub async fn prune_source_cache(&self) -> Result<u64, sqlx::Error> {
        let now = Utc::now();
        let floating_cutoff =
            (now - chrono::Duration::seconds(Self::FLOATING_SOURCE_TTL_SECONDS)).to_rfc3339();
        let pinned_cutoff =
            (now - chrono::Duration::days(Self::PINNED_SOURCE_TTL_DAYS)).to_rfc3339();

        let floating =
            sqlx::query("DELETE FROM source_cache WHERE commit_ref = '' AND fetched_at < ?")
                .bind(floating_cutoff)
                .execute(&self.pool)
                .await?;

        let pinned =
            sqlx::query("DELETE FROM source_cache WHERE commit_ref != '' AND fetched_at < ?")
                .bind(pinned_cutoff)
                .execute(&self.pool)
                .await?;

        Ok(floating.rows_affected() + pinned.rows_affected())
    }

    /// Store source content in cache.
    pub async fn cache_source(
        &self,
        repo: &str,
        path: &str,
        commit_ref: &str,
        content: &str,
    ) -> Result<(), sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT OR REPLACE INTO source_cache (repo, path, commit_ref, content, fetched_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(repo)
        .bind(path)
        .bind(commit_ref)
        .bind(content)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Auto-create project if it doesn't exist, then insert the snapshot,
    /// evaluate/advance ratchets, and apply retention pruning atomically in one
    /// SQLite transaction. Returns ratchet check results (empty if ratchet not enabled).
    pub async fn ingest_snapshot(
        &self,
        snapshot: &CoverageSnapshot,
        project_name: Option<&str>,
    ) -> Result<RatchetResult, sqlx::Error> {
        // When autocreate is disabled, fail fast before starting a write transaction.
        if !self.allow_project_autocreate && self.get_project(&snapshot.project_id).await?.is_none()
        {
            // Closed mode: a project must be created deliberately before
            // it can receive coverage. Otherwise any caller who reaches
            // ingest can mint rows for arbitrary project IDs — a typo in a
            // CI config silently creates a second project rather than
            // failing, and an open instance accumulates junk indefinitely.
            return Err(sqlx::Error::Protocol(format!(
                "Project '{}' does not exist and OMNIVORE_ALLOW_PROJECT_AUTOCREATE is disabled",
                snapshot.project_id
            )));
        }

        // Open a single transaction whose very first statement is a write so
        // SQLite acquires the RESERVED lock immediately and honors busy_timeout
        // under concurrent WAL ingests.
        let mut tx = self.pool.begin().await?;

        if self.allow_project_autocreate {
            let now = Utc::now().to_rfc3339();
            let name = project_name.unwrap_or(&snapshot.project_id);
            sqlx::query(
                "INSERT OR IGNORE INTO projects (id, name, created_at, updated_at)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(&snapshot.project_id)
            .bind(name)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }

        let created_at = snapshot.created_at.to_rfc3339();
        sqlx::query(
            "INSERT INTO coverage_snapshots
             (id, project_id, commit_sha, branch, target, source, line_rate, branch_rate,
              lines_covered, lines_total, branches_covered, branches_total,
              file_count, created_at, files_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&snapshot.id)
        .bind(&snapshot.project_id)
        .bind(&snapshot.commit_sha)
        .bind(&snapshot.branch)
        .bind(&snapshot.target)
        .bind(&snapshot.source)
        .bind(snapshot.line_rate)
        .bind(snapshot.branch_rate)
        .bind(snapshot.lines_covered)
        .bind(snapshot.lines_total)
        .bind(snapshot.branches_covered)
        .bind(snapshot.branches_total)
        .bind(snapshot.file_count)
        .bind(&created_at)
        .bind(&snapshot.files_json)
        .execute(&mut *tx)
        .await?;

        // Read retention settings inside the transaction and propagate DB errors
        // rather than silently substituting defaults (which could permanently
        // delete snapshots on transient SQLITE_BUSY/PoolTimedOut).
        let settings = Self::get_global_settings_with(&mut *tx).await?;
        let retention_full = settings.retention_full.max(1);
        let retention_summary = settings.retention_summary.max(0);
        let retention_total = retention_full.saturating_add(retention_summary);

        // Ratchet: check floors and advance if improved, scoped per
        // (project, target, source) series so an 85% unit suite never causes
        // false regressions on a 35% instrumented suite in the same project.
        let ratchet_cfg: Option<(bool, Option<f64>, Option<f64>)> = sqlx::query_as(
            "SELECT ratchet_enabled, ratchet_line_floor, ratchet_branch_floor
             FROM projects WHERE id = ?",
        )
        .bind(&snapshot.project_id)
        .fetch_optional(&mut *tx)
        .await?;

        let ratchet = if let Some((true, proj_line_floor, proj_branch_floor)) = ratchet_cfg {
            let series_row: Option<(Option<f64>, Option<f64>)> = sqlx::query_as(
                "SELECT line_floor, branch_floor
                 FROM series_ratchets
                 WHERE project_id = ? AND target = ? AND source = ?",
            )
            .bind(&snapshot.project_id)
            .bind(&snapshot.target)
            .bind(&snapshot.source)
            .fetch_optional(&mut *tx)
            .await?;

            let existing_series_count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM series_ratchets WHERE project_id = ?")
                    .bind(&snapshot.project_id)
                    .fetch_one(&mut *tx)
                    .await?;

            let (effective_line_floor, effective_branch_floor) = match series_row {
                Some((lf, bf)) => (lf, bf),
                // Inherit manual project-level floor only when no series
                // has established its own floor yet (single-series or fresh
                // manual override). A second distinct series starts from its
                // own baseline rather than inheriting another target's high water mark.
                None if existing_series_count == 0 => (proj_line_floor, proj_branch_floor),
                None => (None, None),
            };

            let line_violated = effective_line_floor
                .map(|floor| snapshot.line_rate < floor)
                .unwrap_or(false);
            let branch_violated = effective_branch_floor
                .map(|floor| snapshot.branch_rate < floor)
                .unwrap_or(false);

            // Only a release-line build may raise the floor. Advancing on
            // every ingest let a one-off feature branch permanently raise
            // the bar for the whole project — and, because the branch was
            // never merged, raise it to a number no build on the main line
            // could reach again.
            if self.ratchet.allows(snapshot.branch.as_deref()) {
                Self::advance_series_ratchet_floor(
                    &mut tx,
                    &snapshot.project_id,
                    &snapshot.target,
                    &snapshot.source,
                    effective_line_floor,
                    effective_branch_floor,
                    snapshot.line_rate,
                    snapshot.branch_rate,
                )
                .await?;

                // Keep the project-level floor columns in sync for single-series
                // projects and legacy callers.
                let new_series_count = if series_row.is_some() {
                    existing_series_count
                } else {
                    existing_series_count + 1
                };
                if new_series_count <= 1 {
                    Self::advance_ratchet_floor(
                        &mut tx,
                        &snapshot.project_id,
                        snapshot.line_rate,
                        snapshot.branch_rate,
                    )
                    .await?;
                }
            }

            RatchetResult {
                line_floor_violated: line_violated,
                branch_floor_violated: branch_violated,
                line_floor: effective_line_floor,
                branch_floor: effective_branch_floor,
            }
        } else {
            RatchetResult::default()
        };

        // Prune old snapshots for this project+target+source series inside the same transaction.
        Self::prune_snapshots_tx(
            &mut tx,
            &snapshot.project_id,
            &snapshot.target,
            &snapshot.source,
            retention_full,
            retention_total,
        )
        .await?;

        tx.commit().await?;
        Ok(ratchet)
    }

    async fn prune_snapshots_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        project_id: &str,
        target: &str,
        source: &str,
        retention_full: i64,
        retention_total: i64,
    ) -> Result<(u64, u64), sqlx::Error> {
        // Delete snapshots beyond the total retention limit FIRST so rows
        // about to be removed are not rewritten by the UPDATE below (avoiding
        // write amplification and double-counting `stripped` vs `deleted`).
        // Selecting `rowid` uses `idx_snapshots_series` as a covering index and
        // targets rows directly via `INTEGER PRIMARY KEY (rowid=?)`.
        let deleted = sqlx::query(
            "DELETE FROM coverage_snapshots
             WHERE rowid IN (
               SELECT rowid FROM coverage_snapshots
               WHERE project_id = ? AND target = ? AND source = ?
               ORDER BY created_at DESC
               LIMIT -1 OFFSET ?
             )",
        )
        .bind(project_id)
        .bind(target)
        .bind(source)
        .bind(retention_total)
        .execute(&mut **tx)
        .await?;

        // Strip files_json from remaining snapshots in the summary-only tier.
        // Skip altogether when retention_summary == 0 (retention_total == retention_full).
        let stripped_count = if retention_total > retention_full {
            sqlx::query(
                "UPDATE coverage_snapshots SET files_json = NULL
                 WHERE rowid IN (
                   SELECT rowid FROM coverage_snapshots
                   WHERE project_id = ? AND target = ? AND source = ?
                   ORDER BY created_at DESC
                   LIMIT -1 OFFSET ?
                 ) AND files_json IS NOT NULL",
            )
            .bind(project_id)
            .bind(target)
            .bind(source)
            .bind(retention_full)
            .execute(&mut **tx)
            .await?
            .rows_affected()
        } else {
            0
        };

        Ok((stripped_count, deleted.rows_affected()))
    }

    /// Prune old snapshots for a single series using explicit retention limits.
    /// Returns `(stripped_files_json, deleted_snapshots)`.
    pub async fn prune_snapshots_with_limits(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
        retention_full: i64,
        retention_summary: i64,
    ) -> Result<(u64, u64), sqlx::Error> {
        let retention_full = retention_full.max(1);
        let retention_summary = retention_summary.max(0);
        let retention_total = retention_full.saturating_add(retention_summary);

        let mut tx = self.pool.begin().await?;
        let counts = Self::prune_snapshots_tx(
            &mut tx,
            project_id,
            target,
            source,
            retention_full,
            retention_total,
        )
        .await?;
        tx.commit().await?;
        Ok(counts)
    }

    /// Prune old snapshots based on global retention limits.
    ///
    /// Retention applies per `(project, target, source)` series so coverage from
    /// different tools (e.g. the native agent vs. Kover) keeps independent
    /// history and one never evicts the other.
    /// - Keep the newest `retention_full` snapshots with full file data.
    /// - Keep the next `retention_summary` snapshots as summary-only (files_json = NULL).
    /// - Delete everything older.
    pub async fn prune_snapshots(
        &self,
        project_id: &str,
        target: &str,
        source: &str,
    ) -> Result<(), sqlx::Error> {
        let settings = self.get_global_settings().await?;
        self.prune_snapshots_with_limits(
            project_id,
            target,
            source,
            settings.retention_full,
            settings.retention_summary,
        )
        .await?;
        Ok(())
    }

    /// List every distinct `(project_id, target, source)` series across all
    /// projects using the covering index `idx_snapshots_series`.
    pub async fn list_all_snapshot_series(
        &self,
    ) -> Result<Vec<(String, String, String)>, sqlx::Error> {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT DISTINCT project_id, target, source
             FROM coverage_snapshots
             ORDER BY project_id, target, source",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Enforce current global retention settings across every `(project, target, source)`
    /// series (including inactive series that no longer receive uploads).
    /// Returns total `(stripped_files_json, deleted_snapshots)`.
    pub async fn prune_all_snapshots(&self) -> Result<(u64, u64), sqlx::Error> {
        let settings = self.get_global_settings().await?;
        let series = self.list_all_snapshot_series().await?;
        let mut total_stripped = 0u64;
        let mut total_deleted = 0u64;
        for (project_id, target, source) in series {
            let (stripped, deleted) = self
                .prune_snapshots_with_limits(
                    &project_id,
                    &target,
                    &source,
                    settings.retention_full,
                    settings.retention_summary,
                )
                .await?;
            total_stripped += stripped;
            total_deleted += deleted;
        }
        Ok((total_stripped, total_deleted))
    }

    /// Get system health stats: project count, snapshot count, DB size, last ingest time.
    pub async fn get_health_stats(&self) -> Result<HealthStats, sqlx::Error> {
        let (project_count, snapshot_count, last_ingest): (i64, i64, Option<String>) =
            sqlx::query_as(
                "SELECT
                   (SELECT COUNT(*) FROM projects),
                   (SELECT COUNT(*) FROM coverage_snapshots),
                   (SELECT created_at FROM coverage_snapshots ORDER BY created_at DESC LIMIT 1)",
            )
            .fetch_one(&self.pool)
            .await?;

        // Get DB file size via PRAGMA
        let db_page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&self.pool)
            .await?;
        let db_page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(&self.pool)
            .await?;
        let db_size_bytes = db_page_count.saturating_mul(db_page_size);

        Ok(HealthStats {
            project_count,
            snapshot_count,
            last_ingest,
            db_size_bytes,
        })
    }

    // -- Sessions --

    pub async fn create_session(
        &self,
        github_username: &str,
        github_token: &str,
        avatar_url: Option<&str>,
    ) -> Result<Session, sqlx::Error> {
        let id = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let now = Utc::now();
        let expires_at = now + chrono::Duration::days(7);

        // Encrypted when OMNIVORE_SECRET_KEY is configured; stored as-is
        // otherwise, so upgrading does not require the operator to act first.
        let stored_token = crate::crypto::encrypt(github_token)
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;

        sqlx::query(
            "INSERT INTO sessions (id, github_username, github_token, avatar_url, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(github_username)
        .bind(&stored_token)
        .bind(avatar_url)
        .bind(now.to_rfc3339())
        .bind(expires_at.to_rfc3339())
        .execute(&self.pool)
        .await?;

        Ok(Session {
            id,
            github_username: github_username.to_string(),
            github_token: github_token.to_string(),
            avatar_url: avatar_url.map(String::from),
            created_at: now,
            expires_at,
        })
    }

    /// Look up a live session, decrypting its stored GitHub token.
    ///
    /// A session whose token cannot be decrypted is treated as absent rather
    /// than surfaced with a broken token: that happens when
    /// `OMNIVORE_SECRET_KEY` is missing or has changed, and the right outcome is
    /// to send the user back through login rather than to make GitHub calls
    /// with garbage.
    pub async fn get_session(&self, session_id: &str) -> Result<Option<Session>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        let session = sqlx::query_as!(
            Session,
            r#"SELECT id as "id!: String",
                      github_username as "github_username!: String",
                      github_token as "github_token!: String",
                      avatar_url as "avatar_url: String",
                      created_at as "created_at!: DateTime<Utc>",
                      expires_at as "expires_at!: DateTime<Utc>"
               FROM sessions
               WHERE id = ? AND expires_at > ?"#,
            session_id,
            now
        )
        .fetch_optional(&self.pool)
        .await?;

        let Some(mut session) = session else {
            return Ok(None);
        };

        match crate::crypto::decrypt(&session.github_token) {
            Ok(token) => {
                session.github_token = token;
                Ok(Some(session))
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    username = %session.github_username,
                    "Discarding session with unreadable token"
                );
                Ok(None)
            }
        }
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn prune_expired_sessions(&self) -> Result<(), sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -- Permission cache --

    pub async fn get_cached_permission(
        &self,
        user_id: &str,
        repo: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        let perm: Option<String> = sqlx::query_scalar(
            "SELECT permission FROM permission_cache
             WHERE user_id = ? AND repo = ? AND expires_at > ?",
        )
        .bind(user_id)
        .bind(repo)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;

        Ok(perm)
    }

    pub async fn cache_permission(
        &self,
        user_id: &str,
        repo: &str,
        permission: &str,
    ) -> Result<(), sqlx::Error> {
        let expires_at = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
        sqlx::query(
            "INSERT OR REPLACE INTO permission_cache (user_id, repo, permission, expires_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(repo)
        .bind(permission)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn prune_permission_cache(&self) -> Result<(), sqlx::Error> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("DELETE FROM permission_cache WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -- PR Patch Coverage (for MCP & API inspection) --

    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_pr_patch_coverage(
        &self,
        project_id: &str,
        pr_number: u64,
        target: &str,
        source: &str,
        commit_sha: Option<&str>,
        branch: Option<&str>,
        patch: &crate::github::PatchCoverage,
    ) -> Result<(), sqlx::Error> {
        let pr_i64 = i64::try_from(pr_number).map_err(|_| {
            sqlx::Error::Protocol(format!("pr_number out of i64 range: {pr_number}"))
        })?;
        let lines_covered_i64 = i64::try_from(patch.lines_covered).unwrap_or(i64::MAX);
        let lines_total_i64 = i64::try_from(patch.lines_total).unwrap_or(i64::MAX);
        let now = Utc::now().to_rfc3339();
        let uncovered_files_json =
            serde_json::to_string(&patch.uncovered_files).unwrap_or_else(|_| "[]".to_string());
        sqlx::query(
            "INSERT INTO pr_patch_coverage
                (project_id, pr_number, target, source, commit_sha, branch, lines_covered, lines_total, line_rate, uncovered_files_json, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(project_id, pr_number, target, source) DO UPDATE SET
                commit_sha = excluded.commit_sha,
                branch = excluded.branch,
                lines_covered = excluded.lines_covered,
                lines_total = excluded.lines_total,
                line_rate = excluded.line_rate,
                uncovered_files_json = excluded.uncovered_files_json,
                updated_at = excluded.updated_at",
        )
        .bind(project_id)
        .bind(pr_i64)
        .bind(target)
        .bind(source)
        .bind(commit_sha)
        .bind(branch)
        .bind(lines_covered_i64)
        .bind(lines_total_i64)
        .bind(patch.line_rate)
        .bind(uncovered_files_json)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Clear stale PR patch coverage when a subsequent push touches no instrumented lines.
    pub async fn delete_pr_patch_coverage(
        &self,
        project_id: &str,
        pr_number: u64,
        target: &str,
        source: &str,
    ) -> Result<(), sqlx::Error> {
        let Ok(pr_i64) = i64::try_from(pr_number) else {
            return Ok(());
        };
        sqlx::query(
            "DELETE FROM pr_patch_coverage
             WHERE project_id = ? AND pr_number = ? AND target = ? AND source = ?",
        )
        .bind(project_id)
        .bind(pr_i64)
        .bind(target)
        .bind(source)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Prune stale PR patch coverage rows older than `max_age_days`.
    pub async fn prune_pr_patch_coverage(&self, max_age_days: i64) -> Result<u64, sqlx::Error> {
        let cutoff = (Utc::now() - chrono::Duration::days(max_age_days)).to_rfc3339();
        let res = sqlx::query("DELETE FROM pr_patch_coverage WHERE updated_at < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    /// Fetch persisted PR patch coverage records for a project.
    ///
    /// Filters `target` and `source` in SQL before applying `limit`. When
    /// `pr_number` is `None`, resolves the single most recently updated PR
    /// matching the filters and returns series records for that PR only.
    pub async fn get_pr_patch_coverage(
        &self,
        project_id: &str,
        pr_number: Option<i64>,
        target: Option<&str>,
        source: Option<&str>,
        limit: i64,
    ) -> Result<Vec<crate::model::pr_patch::PrPatchRecord>, sqlx::Error> {
        let resolved_pr = match pr_number {
            Some(pr) => pr,
            None => {
                let latest: Option<i64> = sqlx::query_scalar(
                    "SELECT pr_number FROM pr_patch_coverage
                     WHERE project_id = ?
                       AND (? IS NULL OR LOWER(target) = LOWER(?))
                       AND (? IS NULL OR LOWER(source) = LOWER(?))
                     ORDER BY updated_at DESC
                     LIMIT 1",
                )
                .bind(project_id)
                .bind(target)
                .bind(target)
                .bind(source)
                .bind(source)
                .fetch_optional(&self.pool)
                .await?;
                match latest {
                    Some(pr) => pr,
                    None => return Ok(Vec::new()),
                }
            }
        };

        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            i64,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            i64,
            f64,
            String,
            String,
        )> = sqlx::query_as(
            "SELECT project_id, pr_number, target, source, commit_sha, branch,
                    lines_covered, lines_total, line_rate, uncovered_files_json, updated_at
             FROM pr_patch_coverage
             WHERE project_id = ?
               AND pr_number = ?
               AND (? IS NULL OR LOWER(target) = LOWER(?))
               AND (? IS NULL OR LOWER(source) = LOWER(?))
             ORDER BY updated_at DESC
             LIMIT ?",
        )
        .bind(project_id)
        .bind(resolved_pr)
        .bind(target)
        .bind(target)
        .bind(source)
        .bind(source)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        let mut records = Vec::with_capacity(rows.len());
        for (
            project_id,
            pr_number,
            row_target,
            row_source,
            commit_sha,
            branch,
            lines_covered,
            lines_total,
            line_rate,
            uncovered_files_json,
            updated_at,
        ) in rows
        {
            let uncovered_files = serde_json::from_str(&uncovered_files_json).unwrap_or_default();
            let updated_at = DateTime::parse_from_rfc3339(&updated_at)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            records.push(crate::model::pr_patch::PrPatchRecord {
                project_id,
                pr_number,
                target: row_target,
                source: row_source,
                commit_sha,
                branch,
                lines_covered,
                lines_total,
                line_rate,
                uncovered_files,
                updated_at,
            });
        }
        Ok(records)
    }

    /// Return the single most recent `SnapshotSummary` per project in one query
    /// (eliminating N+1 queries when listing projects).
    ///
    /// Ranks rows by `rowid` inside a covering-index CTE over `idx_snapshots_project`
    /// and joins back to `coverage_snapshots` only for the winning rows, avoiding
    /// table B-tree reads over historical snapshots' inline `files_json` pages.
    pub async fn get_latest_snapshot_summaries_by_project(
        &self,
    ) -> Result<std::collections::HashMap<String, SnapshotSummary>, sqlx::Error> {
        let rows = sqlx::query_as!(
            SnapshotSummary,
            r#"WITH ranked AS (
                   SELECT rowid AS rid,
                          ROW_NUMBER() OVER (PARTITION BY project_id ORDER BY created_at DESC) AS rn
                   FROM coverage_snapshots
               )
               SELECT s.id as "id!: String",
                      s.project_id as "project_id!: String",
                      s.commit_sha as "commit_sha: String",
                      s.branch as "branch: String",
                      s.target as "target!: String",
                      s.source as "source!: String",
                      s.line_rate as "line_rate!: f64",
                      s.branch_rate as "branch_rate!: f64",
                      s.lines_covered as "lines_covered!: i64",
                      s.lines_total as "lines_total!: i64",
                      s.branches_covered as "branches_covered!: i64",
                      s.branches_total as "branches_total!: i64",
                      s.file_count as "file_count!: i64",
                      s.created_at as "created_at!: DateTime<Utc>"
               FROM ranked
               CROSS JOIN coverage_snapshots s ON s.rowid = ranked.rid
               WHERE ranked.rn = 1"#
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|s| (s.project_id.clone(), s))
            .collect())
    }

    /// Return up to `per_series_limit` most recent `SnapshotSummary` rows per
    /// `(project_id, target, source)` series across all projects in one indexed
    /// query, ordered by `(project_id, target, source, created_at DESC)`.
    ///
    /// Uses a covering-index `rowid` CTE over `idx_snapshots_series` with
    /// `CROSS JOIN` so SQLite drives from the filtered `ranked` CTE (already in
    /// index order) without a temp B-tree sort, and only touches table B-tree
    /// pages for the winning `rn <= per_series_limit` rows.
    pub async fn get_recent_snapshot_summaries_by_project_series(
        &self,
        per_series_limit: i64,
    ) -> Result<Vec<SnapshotSummary>, sqlx::Error> {
        let limit = per_series_limit.max(1);
        let mut rows = sqlx::query_as!(
            SnapshotSummary,
            r#"WITH ranked AS (
                   SELECT rowid AS rid,
                          ROW_NUMBER() OVER (
                              PARTITION BY project_id, target, source
                              ORDER BY created_at DESC
                          ) AS rn
                   FROM coverage_snapshots
               )
               SELECT s.id as "id!: String",
                      s.project_id as "project_id!: String",
                      s.commit_sha as "commit_sha: String",
                      s.branch as "branch: String",
                      s.target as "target!: String",
                      s.source as "source!: String",
                      s.line_rate as "line_rate!: f64",
                      s.branch_rate as "branch_rate!: f64",
                      s.lines_covered as "lines_covered!: i64",
                      s.lines_total as "lines_total!: i64",
                      s.branches_covered as "branches_covered!: i64",
                      s.branches_total as "branches_total!: i64",
                      s.file_count as "file_count!: i64",
                      s.created_at as "created_at!: DateTime<Utc>"
               FROM ranked
               CROSS JOIN coverage_snapshots s ON s.rowid = ranked.rid
               WHERE ranked.rn <= ?"#,
            limit
        )
        .fetch_all(&self.pool)
        .await?;

        // Guarantee the documented order independent of SQLite's planner
        // (driftsort runs in O(N) on the already-ordered covering-index stream).
        rows.sort_by(|a, b| {
            a.project_id
                .cmp(&b.project_id)
                .then_with(|| a.target.cmp(&b.target))
                .then_with(|| a.source.cmp(&b.source))
                .then_with(|| b.created_at.cmp(&a.created_at))
        });

        Ok(rows)
    }

    // -- Webhooks --

    pub async fn create_webhook(
        &self,
        project_id: Option<&str>,
        name: &str,
        url: &str,
        format: &str,
        secret: Option<&str>,
        events: &str,
    ) -> Result<crate::model::webhook::Webhook, sqlx::Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now();
        // Preserve raw secret bytes verbatim (only treat empty string as unset).
        let raw_secret = secret.filter(|s| !s.is_empty());
        let stored_secret = raw_secret
            .map(crate::crypto::encrypt)
            .transpose()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let has_secret = stored_secret.is_some();

        sqlx::query(
            "INSERT INTO webhooks (id, project_id, name, url, format, secret, events, enabled, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?)",
        )
        .bind(&id)
        .bind(project_id)
        .bind(name)
        .bind(url)
        .bind(format)
        .bind(&stored_secret)
        .bind(events)
        .bind(now.to_rfc3339())
        .execute(&self.pool)
        .await?;

        Ok(crate::model::webhook::Webhook {
            id,
            project_id: project_id.map(String::from),
            name: name.to_string(),
            url: url.to_string(),
            format: format.to_string(),
            secret: raw_secret.map(String::from),
            has_secret,
            events: events.to_string(),
            enabled: true,
            created_at: now,
        })
    }

    /// Atomically insert a webhook only if the scope (global when `project_id`
    /// is `None`, or that specific project) currently has fewer than
    /// `max_per_scope` webhooks. Returns `Ok(None)` when at capacity.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_webhook_capped(
        &self,
        project_id: Option<&str>,
        name: &str,
        url: &str,
        format: &str,
        secret: Option<&str>,
        events: &str,
        max_per_scope: usize,
    ) -> Result<Option<crate::model::webhook::Webhook>, sqlx::Error> {
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now();
        let raw_secret = secret.filter(|s| !s.is_empty());
        let stored_secret = raw_secret
            .map(crate::crypto::encrypt)
            .transpose()
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let has_secret = stored_secret.is_some();
        let limit = i64::try_from(max_per_scope).unwrap_or(i64::MAX);

        let res = sqlx::query(
            "INSERT INTO webhooks (id, project_id, name, url, format, secret, events, enabled, created_at)
             SELECT ?, ?, ?, ?, ?, ?, ?, 1, ?
             WHERE (
                 SELECT COUNT(*) FROM webhooks
                 WHERE (? IS NULL AND project_id IS NULL) OR project_id = ?
             ) < ?",
        )
        .bind(&id)
        .bind(project_id)
        .bind(name)
        .bind(url)
        .bind(format)
        .bind(&stored_secret)
        .bind(events)
        .bind(now.to_rfc3339())
        .bind(project_id)
        .bind(project_id)
        .bind(limit)
        .execute(&self.pool)
        .await?;

        if res.rows_affected() == 0 {
            return Ok(None);
        }

        Ok(Some(crate::model::webhook::Webhook {
            id,
            project_id: project_id.map(String::from),
            name: name.to_string(),
            url: url.to_string(),
            format: format.to_string(),
            secret: raw_secret.map(String::from),
            has_secret,
            events: events.to_string(),
            enabled: true,
            created_at: now,
        }))
    }

    pub async fn list_webhooks(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<crate::model::webhook::Webhook>, sqlx::Error> {
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            Option<String>,
            String,
            String,
            String,
            Option<String>,
            String,
            i64,
            String,
        )> =
            match project_id {
                Some(pid) => sqlx::query_as(
                    "SELECT id, project_id, name, url, format, secret, events, enabled, created_at
                     FROM webhooks
                     WHERE project_id = ?
                     ORDER BY created_at DESC",
                )
                .bind(pid)
                .fetch_all(&self.pool)
                .await?,
                None => sqlx::query_as(
                    "SELECT id, project_id, name, url, format, secret, events, enabled, created_at
                     FROM webhooks
                     WHERE project_id IS NULL
                     ORDER BY created_at DESC",
                )
                .fetch_all(&self.pool)
                .await?,
            };

        Ok(rows.into_iter().map(Self::row_to_webhook).collect())
    }

    pub async fn list_active_webhooks_for_project(
        &self,
        project_id: &str,
    ) -> Result<Vec<crate::model::webhook::Webhook>, sqlx::Error> {
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            Option<String>,
            String,
            String,
            String,
            Option<String>,
            String,
            i64,
            String,
        )> = sqlx::query_as(
            "SELECT id, project_id, name, url, format, secret, events, enabled, created_at
             FROM webhooks
             WHERE enabled = 1 AND project_id IS NULL
             UNION ALL
             SELECT id, project_id, name, url, format, secret, events, enabled, created_at
             FROM webhooks
             WHERE enabled = 1 AND project_id = ?
             ORDER BY created_at ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().map(Self::row_to_webhook).collect())
    }

    pub async fn get_webhook(
        &self,
        id: &str,
    ) -> Result<Option<crate::model::webhook::Webhook>, sqlx::Error> {
        #[allow(clippy::type_complexity)]
        let row: Option<(
            String,
            Option<String>,
            String,
            String,
            String,
            Option<String>,
            String,
            i64,
            String,
        )> = sqlx::query_as(
            "SELECT id, project_id, name, url, format, secret, events, enabled, created_at
             FROM webhooks
             WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(Self::row_to_webhook))
    }

    pub async fn delete_webhook(
        &self,
        id: &str,
        project_id: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let res = match project_id {
            Some(pid) => {
                sqlx::query("DELETE FROM webhooks WHERE id = ? AND project_id = ?")
                    .bind(id)
                    .bind(pid)
                    .execute(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("DELETE FROM webhooks WHERE id = ? AND project_id IS NULL")
                    .bind(id)
                    .execute(&self.pool)
                    .await?
            }
        };
        Ok(res.rows_affected() > 0)
    }

    #[allow(clippy::type_complexity)]
    fn row_to_webhook(
        row: (
            String,
            Option<String>,
            String,
            String,
            String,
            Option<String>,
            String,
            i64,
            String,
        ),
    ) -> crate::model::webhook::Webhook {
        let (id, project_id, name, url, format, stored_secret, events, enabled, created_at) = row;
        let has_secret = stored_secret.as_deref().is_some_and(|s| !s.is_empty());
        let secret = stored_secret.and_then(|s| match crate::crypto::decrypt(&s) {
            Ok(plain) => Some(plain),
            Err(e) => {
                tracing::warn!(webhook_id = %id, error = %e, "Could not decrypt webhook secret");
                None
            }
        });
        let created_at = DateTime::parse_from_rfc3339(&created_at)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        crate::model::webhook::Webhook {
            id,
            project_id,
            name,
            url,
            format,
            secret,
            has_secret,
            events,
            enabled: enabled != 0,
            created_at,
        }
    }

    /// Reclaim freed pages, refresh SQLite query planner statistics, and
    /// checkpoint the WAL without blocking concurrent readers or writers
    /// (`journal_size_limit` bounds retained WAL size on file-backed DBs).
    pub async fn reclaim_space(&self) -> Result<(), sqlx::Error> {
        sqlx::query("PRAGMA incremental_vacuum(2000)")
            .execute(&self.pool)
            .await?;
        sqlx::query("PRAGMA optimize").execute(&self.pool).await?;
        sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Gracefully close the SQLite connection pool so WAL frames checkpoint
    /// and truncate cleanly once traffic and maintenance have stopped.
    pub async fn close(&self) {
        let _ = sqlx::query("PRAGMA optimize").execute(&self.pool).await;
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await;
        self.pool.close().await;
    }
}

/// Whether ingest may create a project it has not seen before.
///
/// Defaults to on, which is what makes first-run setup a single `curl`. Set
/// `OMNIVORE_ALLOW_PROJECT_AUTOCREATE=false` on a shared or exposed instance so
/// coverage can only be uploaded to projects someone created deliberately.
fn auto_create_projects() -> bool {
    match std::env::var("OMNIVORE_ALLOW_PROJECT_AUTOCREATE") {
        Ok(v) if !v.trim().is_empty() => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        _ => true,
    }
}

/// Which snapshots are allowed to raise a project's ratchet floor.
///
/// Branches default to the usual release lines; override with a
/// comma-separated `OMNIVORE_RATCHET_BRANCHES`. A snapshot with no branch
/// recorded still counts, since single-branch setups often omit it — unless
/// `OMNIVORE_RATCHET_REQUIRE_BRANCH=true`, for deployments where an upload that
/// leaves the branch off could come from a feature branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatchetPolicy {
    pub branches: Vec<String>,
    pub require_branch: bool,
}

impl Default for RatchetPolicy {
    fn default() -> Self {
        Self {
            branches: vec!["main".into(), "master".into()],
            require_branch: false,
        }
    }
}

impl RatchetPolicy {
    pub fn from_env() -> Self {
        let mut policy = Self::default();
        if let Ok(list) = std::env::var("OMNIVORE_RATCHET_BRANCHES") {
            let branches: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .map(String::from)
                .collect();
            if !branches.is_empty() {
                policy.branches = branches;
            }
        }
        policy.require_branch = std::env::var("OMNIVORE_RATCHET_REQUIRE_BRANCH")
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"));
        policy
    }

    pub fn allows(&self, branch: Option<&str>) -> bool {
        match branch.map(str::trim).filter(|b| !b.is_empty()) {
            None => !self.require_branch,
            Some(branch) => self.branches.iter().any(|b| b.eq_ignore_ascii_case(branch)),
        }
    }
}

pub struct ActivityEntry {
    pub created_at: DateTime<Utc>,
    pub project_id: String,
    pub project_name: String,
    pub target: String,
    pub commit_sha: Option<String>,
    pub line_rate: f64,
    pub branch_rate: f64,
    pub lines_covered: i64,
    pub lines_total: i64,
}

pub struct HealthStats {
    pub project_count: i64,
    pub snapshot_count: i64,
    pub last_ingest: Option<String>,
    pub db_size_bytes: i64,
}

#[cfg(test)]
mod tests {
    use super::{Database, RatchetPolicy};

    #[test]
    fn ratchet_policy_defaults_to_release_branches_and_counts_missing_branch() {
        let policy = RatchetPolicy::default();
        assert!(policy.allows(Some("main")));
        assert!(policy.allows(Some("Master")));
        assert!(!policy.allows(Some("feature/x")));
        assert!(policy.allows(None));
        assert!(policy.allows(Some("  ")));
    }

    #[test]
    fn ratchet_policy_can_require_a_branch_and_name_its_own() {
        let policy = RatchetPolicy {
            branches: vec!["release".into()],
            require_branch: true,
        };
        assert!(policy.allows(Some("release")));
        assert!(!policy.allows(Some("main")));
        assert!(!policy.allows(None));
    }

    #[test]
    fn index_detection_covers_every_create_index_form() {
        assert!(Database::is_create_index(
            "CREATE INDEX IF NOT EXISTS i ON t(c)"
        ));
        assert!(Database::is_create_index("create unique index i ON t(c)"));
        assert!(Database::is_create_index("CREATE\n    INDEX i ON t(c)"));
        assert!(Database::is_create_index("CREATE  UNIQUE\tINDEX i ON t(c)"));
        assert!(!Database::is_create_index(
            "CREATE TABLE IF NOT EXISTS t (c TEXT)"
        ));
        assert!(!Database::is_create_index("CREATE UNIQUE"));
        assert!(!Database::is_create_index("INSERT INTO t VALUES (1)"));
    }

    #[tokio::test]
    async fn explain_query_plan_uses_covering_indexes_for_hot_queries() {
        use sqlx::Row;

        let db = Database::new("sqlite::memory:").await.unwrap();

        let explain = |sql: &'static str| {
            let pool = db.pool.clone();
            async move {
                let rows = sqlx::query(sql).fetch_all(&pool).await.unwrap();
                rows.into_iter()
                    .map(|r| r.get::<String, _>("detail"))
                    .collect::<Vec<_>>()
                    .join(" | ")
            }
        };

        let global_activity = explain(
            "EXPLAIN QUERY PLAN \
             SELECT created_at, project_id, target, commit_sha, line_rate \
             FROM coverage_snapshots ORDER BY created_at DESC LIMIT 10",
        )
        .await;
        assert!(
            global_activity.contains("idx_snapshots_created"),
            "global activity should use idx_snapshots_created, got: {global_activity}"
        );
        assert!(
            !global_activity.contains("TEMP B-TREE"),
            "global activity must avoid temp B-tree sort: {global_activity}"
        );

        let proj_branch = explain(
            "EXPLAIN QUERY PLAN \
             SELECT id FROM coverage_snapshots \
             WHERE project_id = 'p1' AND branch = 'main' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .await;
        assert!(
            proj_branch.contains("idx_snapshots_project_branch"),
            "project+branch query should use idx_snapshots_project_branch, got: {proj_branch}"
        );
        assert!(
            !proj_branch.contains("TEMP B-TREE"),
            "project+branch must avoid temp B-tree sort: {proj_branch}"
        );

        let series_branch = explain(
            "EXPLAIN QUERY PLAN \
             SELECT id FROM coverage_snapshots \
             WHERE project_id = 'p1' AND target = 'JVM_UNIT' AND source = 'kover' AND branch = 'main' \
             ORDER BY created_at DESC LIMIT 5",
        )
        .await;
        assert!(
            series_branch.contains("idx_snapshots_branch_series"),
            "series+branch query should use idx_snapshots_branch_series, got: {series_branch}"
        );
        assert!(
            !series_branch.contains("TEMP B-TREE"),
            "series+branch must avoid temp B-tree sort: {series_branch}"
        );

        let branch_series_distinct = explain(
            "EXPLAIN QUERY PLAN \
             SELECT DISTINCT target, source FROM coverage_snapshots \
             WHERE project_id = 'p1' AND branch = 'main' ORDER BY target, source",
        )
        .await;
        assert!(
            branch_series_distinct.contains("COVERING INDEX idx_snapshots_branch_series"),
            "branch series distinct should use covering idx_snapshots_branch_series, got: {branch_series_distinct}"
        );
        assert!(
            !branch_series_distinct.contains("TEMP B-TREE"),
            "branch series distinct must avoid temp B-tree sort: {branch_series_distinct}"
        );

        let source_prune = explain(
            "EXPLAIN QUERY PLAN \
             SELECT repo FROM source_cache \
             WHERE commit_ref = '' AND fetched_at < datetime('now', '-1 day')",
        )
        .await;
        assert!(
            source_prune.contains("idx_source_cache_prune"),
            "floating source cache prune should use idx_source_cache_prune, got: {source_prune}"
        );

        let source_pinned_prune = explain(
            "EXPLAIN QUERY PLAN \
             DELETE FROM source_cache \
             WHERE commit_ref != '' AND fetched_at < datetime('now', '-30 days')",
        )
        .await;
        assert!(
            source_pinned_prune.contains("idx_source_cache_pinned"),
            "pinned source cache prune should use partial idx_source_cache_pinned, got: {source_pinned_prune}"
        );

        let pr_patch_prune = explain(
            "EXPLAIN QUERY PLAN \
             SELECT project_id FROM pr_patch_coverage \
             WHERE updated_at < datetime('now', '-30 days')",
        )
        .await;
        assert!(
            pr_patch_prune.contains("idx_pr_patch_updated"),
            "pr_patch_coverage prune should use idx_pr_patch_updated, got: {pr_patch_prune}"
        );

        let pr_patch_lookup = explain(
            "EXPLAIN QUERY PLAN \
             SELECT project_id FROM pr_patch_coverage \
             WHERE project_id = 'p1' AND pr_number = 42 ORDER BY updated_at DESC LIMIT 10",
        )
        .await;
        assert!(
            pr_patch_lookup.contains("idx_pr_patch_project_pr_updated"),
            "pr_patch lookup should use idx_pr_patch_project_pr_updated, got: {pr_patch_lookup}"
        );
        assert!(
            !pr_patch_lookup.contains("TEMP B-TREE"),
            "pr_patch lookup must avoid temp B-tree sort: {pr_patch_lookup}"
        );

        let active_webhooks = explain(
            "EXPLAIN QUERY PLAN \
             SELECT id, created_at FROM webhooks WHERE enabled = 1 AND project_id IS NULL \
             UNION ALL \
             SELECT id, created_at FROM webhooks WHERE enabled = 1 AND project_id = 'p1' \
             ORDER BY created_at ASC",
        )
        .await;
        assert!(
            active_webhooks.contains("idx_webhooks_active"),
            "active webhooks UNION ALL should use idx_webhooks_active, got: {active_webhooks}"
        );
        assert!(
            !active_webhooks.contains("TEMP B-TREE"),
            "active webhooks UNION ALL must avoid temp B-tree sort: {active_webhooks}"
        );

        let webhooks_by_project = explain(
            "EXPLAIN QUERY PLAN \
             SELECT id FROM webhooks WHERE project_id = 'p1' ORDER BY created_at DESC",
        )
        .await;
        assert!(
            webhooks_by_project.contains("idx_webhooks_project_created"),
            "project webhooks should use idx_webhooks_project_created, got: {webhooks_by_project}"
        );
        assert!(
            !webhooks_by_project.contains("TEMP B-TREE"),
            "project webhooks must avoid temp B-tree sort: {webhooks_by_project}"
        );

        let prune_rowid = explain(
            "EXPLAIN QUERY PLAN \
             DELETE FROM coverage_snapshots WHERE rowid IN ( \
               SELECT rowid FROM coverage_snapshots \
               WHERE project_id = 'p1' AND target = 'JVM_UNIT' AND source = 'kover' \
               ORDER BY created_at DESC LIMIT -1 OFFSET 30 \
             )",
        )
        .await;
        assert!(
            prune_rowid.contains("COVERING INDEX idx_snapshots_series"),
            "prune subquery should scan covering idx_snapshots_series, got: {prune_rowid}"
        );
        assert!(
            prune_rowid.contains("INTEGER PRIMARY KEY (rowid=?)"),
            "prune delete should seek by rowid directly, got: {prune_rowid}"
        );

        let api_keys_by_project = explain(
            "EXPLAIN QUERY PLAN \
             SELECT id FROM api_keys WHERE project_id = 'p1' ORDER BY created_at DESC",
        )
        .await;
        assert!(
            api_keys_by_project.contains("idx_api_keys_project"),
            "project API keys lookup should use idx_api_keys_project, got: {api_keys_by_project}"
        );
        assert!(
            !api_keys_by_project.contains("TEMP B-TREE"),
            "project API keys lookup must avoid temp B-tree sort: {api_keys_by_project}"
        );

        let perm_prune = explain(
            "EXPLAIN QUERY PLAN \
             SELECT user_id FROM permission_cache WHERE expires_at <= '2026-01-01T00:00:00+00:00'",
        )
        .await;
        assert!(
            perm_prune.contains("idx_permission_cache_expiry"),
            "permission_cache prune should use idx_permission_cache_expiry, got: {perm_prune}"
        );

        let closest_seek = explain(
            "EXPLAIN QUERY PLAN \
             SELECT id FROM coverage_snapshots \
             WHERE project_id = 'p1' AND target = 'JVM_UNIT' AND source = 'kover' \
               AND created_at <= '2026-01-01T00:00:00+00:00' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .await;
        assert!(
            closest_seek.contains("idx_snapshots_series"),
            "closest-date seek should use idx_snapshots_series, got: {closest_seek}"
        );
        assert!(
            !closest_seek.contains("TEMP B-TREE"),
            "closest-date seek must avoid temp B-tree sort: {closest_seek}"
        );

        let window_cte = explain(
            "EXPLAIN QUERY PLAN \
             WITH ranked AS ( \
               SELECT rowid AS rid, \
                      ROW_NUMBER() OVER (PARTITION BY project_id, target, source ORDER BY created_at DESC) AS rn \
               FROM coverage_snapshots \
             ) \
             SELECT s.id FROM ranked \
             CROSS JOIN coverage_snapshots s ON s.rowid = ranked.rid \
             WHERE ranked.rn <= 10",
        )
        .await;
        assert!(
            window_cte.contains("COVERING INDEX idx_snapshots_series"),
            "window CTE should scan covering index idx_snapshots_series, got: {window_cte}"
        );
        assert!(
            window_cte.contains("INTEGER PRIMARY KEY (rowid=?)"),
            "window CTE join should seek coverage_snapshots by rowid, got: {window_cte}"
        );
        assert!(
            !window_cte.contains("TEMP B-TREE"),
            "window CTE must avoid outer temp B-tree sort: {window_cte}"
        );
    }

    #[tokio::test]
    async fn file_backed_db_configures_journal_size_limit() {
        use sqlx::Row;

        let dir = std::env::temp_dir().join(format!("omnivore-jsl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("jsl.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

        let db = Database::new(&db_url).await.unwrap();
        let limit: i64 = sqlx::query("PRAGMA journal_size_limit")
            .fetch_one(&db.pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(limit, 67_108_864);
        db.close().await;

        let _ = std::fs::remove_dir_all(&dir);
    }
}
