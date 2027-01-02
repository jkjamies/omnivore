//! Periodic housekeeping.
//!
//! Several tables grow without bound and had prune functions that nothing ever
//! called: `prune_permission_cache` was dead code, expired sessions were only
//! cleared when someone happened to log in, and `source_cache` — which holds the
//! largest rows in the database — was never cleaned at all. On a long-lived
//! self-hosted instance that is a slow disk leak whose first symptom is the
//! machine filling up.
//!
//! Housekeeping is best-effort by design: a failure here must never take the
//! server down, so every error is logged and swallowed.

use omnivore_core::storage::Database;
use std::time::Duration;

/// How often to sweep. Everything pruned here has an hour-scale lifetime, so
/// sweeping more often would be busywork.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Spawn the background maintenance loop without a shutdown hook.
pub fn spawn(db: Database) -> tokio::task::JoinHandle<()> {
    spawn_inner(db, None)
}

/// Spawn the background maintenance loop that exits cleanly once `shutdown`
/// receives `true` (or its sender is dropped).
pub fn spawn_with_shutdown(
    db: Database,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    spawn_inner(db, Some(shutdown))
}

fn spawn_inner(
    db: Database,
    mut shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) -> tokio::task::JoinHandle<()> {
    async fn wait_shutdown(shutdown: &mut Option<tokio::sync::watch::Receiver<bool>>) {
        match shutdown {
            Some(rx) => loop {
                if *rx.borrow() {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            },
            None => std::future::pending::<()>().await,
        }
    }

    tokio::spawn(async move {
        if is_shutdown(shutdown.as_ref()) {
            return;
        }

        // Sweep once shortly after startup so a restart clears whatever
        // accumulated while the process was down, then settle into the
        // interval.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            _ = wait_shutdown(&mut shutdown) => {
                return;
            }
        }

        loop {
            if is_shutdown(shutdown.as_ref()) {
                return;
            }
            sweep_with_shutdown(&db, shutdown.as_ref()).await;
            tokio::select! {
                _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
                _ = wait_shutdown(&mut shutdown) => {
                    return;
                }
            }
        }
    })
}

fn is_shutdown(shutdown: Option<&tokio::sync::watch::Receiver<bool>>) -> bool {
    shutdown.is_some_and(|rx| *rx.borrow() || rx.has_changed().is_err())
}

pub async fn sweep(db: &Database) {
    sweep_with_shutdown(db, None).await;
}

pub async fn sweep_with_shutdown(
    db: &Database,
    shutdown: Option<&tokio::sync::watch::Receiver<bool>>,
) {
    if is_shutdown(shutdown) {
        return;
    }
    match db.prune_expired_sessions().await {
        Ok(()) => tracing::debug!("Pruned expired sessions"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune expired sessions"),
    }

    if is_shutdown(shutdown) {
        return;
    }
    match db.prune_permission_cache().await {
        Ok(()) => tracing::debug!("Pruned permission cache"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune permission cache"),
    }

    if is_shutdown(shutdown) {
        return;
    }
    match db.prune_source_cache().await {
        Ok(0) => tracing::debug!("Source cache clean"),
        Ok(n) => tracing::info!(removed = n, "Pruned stale source cache entries"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune source cache"),
    }

    if is_shutdown(shutdown) {
        return;
    }
    match db.prune_pr_patch_coverage(30).await {
        Ok(0) => tracing::debug!("PR patch coverage table clean"),
        Ok(n) => tracing::info!(removed = n, "Pruned stale PR patch coverage entries"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune PR patch coverage"),
    }

    if is_shutdown(shutdown) {
        return;
    }
    // Enforce global snapshot retention across all series, including inactive
    // ones that have not received a recent upload after retention was lowered.
    match db.get_global_settings().await {
        Ok(settings) => match db.list_all_snapshot_series().await {
            Ok(series) => {
                let mut total_stripped = 0u64;
                let mut total_deleted = 0u64;
                for (project_id, target, source) in series {
                    if is_shutdown(shutdown) {
                        return;
                    }
                    match db
                        .prune_snapshots_with_limits(
                            &project_id,
                            &target,
                            &source,
                            settings.retention_full,
                            settings.retention_summary,
                        )
                        .await
                    {
                        Ok((stripped, deleted)) => {
                            total_stripped += stripped;
                            total_deleted += deleted;
                        }
                        Err(e) => tracing::warn!(
                            project_id = %project_id,
                            target = %target,
                            source = %source,
                            error = %e,
                            "Failed to prune snapshots for series"
                        ),
                    }
                }
                if total_stripped > 0 || total_deleted > 0 {
                    tracing::info!(
                        stripped = total_stripped,
                        deleted = total_deleted,
                        "Enforced global snapshot retention across series"
                    );
                } else {
                    tracing::debug!("Snapshot retention clean across all series");
                }
            }
            Err(e) => tracing::warn!(error = %e, "Failed to list snapshot series for pruning"),
        },
        Err(e) => tracing::warn!(error = %e, "Failed to read global settings for snapshot pruning"),
    }

    if is_shutdown(shutdown) {
        return;
    }
    match db.reclaim_space().await {
        Ok(()) => tracing::debug!("Reclaimed SQLite free pages and checkpointed WAL"),
        Err(e) => tracing::warn!(error = %e, "Failed to reclaim SQLite space"),
    }
}
