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
        if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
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
            if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
                return;
            }
            sweep(&db).await;
            tokio::select! {
                _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
                _ = wait_shutdown(&mut shutdown) => {
                    return;
                }
            }
        }
    })
}

pub async fn sweep(db: &Database) {
    match db.prune_expired_sessions().await {
        Ok(()) => tracing::debug!("Pruned expired sessions"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune expired sessions"),
    }

    match db.prune_permission_cache().await {
        Ok(()) => tracing::debug!("Pruned permission cache"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune permission cache"),
    }

    match db.prune_source_cache().await {
        Ok(0) => tracing::debug!("Source cache clean"),
        Ok(n) => tracing::info!(removed = n, "Pruned stale source cache entries"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune source cache"),
    }

    match db.prune_pr_patch_coverage(30).await {
        Ok(0) => tracing::debug!("PR patch coverage table clean"),
        Ok(n) => tracing::info!(removed = n, "Pruned stale PR patch coverage entries"),
        Err(e) => tracing::warn!(error = %e, "Failed to prune PR patch coverage"),
    }

    match db.reclaim_space().await {
        Ok(()) => tracing::debug!("Reclaimed SQLite free pages and checkpointed WAL"),
        Err(e) => tracing::warn!(error = %e, "Failed to reclaim SQLite space"),
    }
}
