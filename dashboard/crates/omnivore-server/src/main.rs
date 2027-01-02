use omnivore_core::storage::Database;
use omnivore_server::cli::{self, Command};
use omnivore_server::{build_router, init_uptime, log_security_posture, maintenance};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load .env file if present (not required)
    let _ = dotenvy::dotenv();

    match cli::parse_args(std::env::args().skip(1))? {
        Command::Help => {
            print!("{}", cli::HELP_TEXT);
            return Ok(());
        }
        Command::Version => {
            println!("omnivore {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Command::Healthcheck { url } => {
            return cli::run_healthcheck(url).await;
        }
        Command::Upload(args) => {
            return cli::run_upload(*args).await;
        }
        Command::Serve => {}
    }

    // Track server start time
    init_uptime();

    // Logging
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Database
    let db_url =
        env_non_empty("DATABASE_URL").unwrap_or_else(|| "sqlite:omnivore.db?mode=rwc".to_string());
    let db = Database::new(&db_url).await?;
    tracing::info!("Database initialized at {db_url}");

    // State plainly what this instance allows; both access controls default
    // to open and neither is visible from the UI.
    log_security_posture(&db).await;

    // Bind the listening socket before spawning background tasks so a bad
    // BIND_ADDR or in-use port fails cleanly with an explicit error context.
    let addr = env_non_empty("BIND_ADDR").unwrap_or_else(|| "0.0.0.0:3000".to_string());
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            db.close().await;
            return Err(anyhow::Error::new(e).context(format!("Failed to bind to {addr}")));
        }
    };

    // Background housekeeping: expired sessions, permission cache, stale
    // source blobs, and snapshot retention. Without it these tables only grow.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut maintenance_handle = maintenance::spawn_with_shutdown(db.clone(), shutdown_rx);

    // Router
    let app = build_router(db.clone());

    tracing::info!("Omnivore Dashboard listening on {addr}");
    // Connect info is what the ingest rate limiter uses to identify clients
    // when there is no reverse proxy in front supplying X-Forwarded-For.
    let serve_result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;

    tracing::info!("Shutting down gracefully, stopping background maintenance...");
    let _ = shutdown_tx.send(true);
    match tokio::time::timeout(std::time::Duration::from_secs(5), &mut maintenance_handle).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "Maintenance task terminated with error"),
        Err(_) => {
            tracing::warn!("Timed out waiting for maintenance task to stop; aborting");
            maintenance_handle.abort();
            let _ = maintenance_handle.await;
        }
    }

    tracing::info!("Closing SQLite pool...");
    db.close().await;
    serve_result?;
    Ok(())
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "Failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
