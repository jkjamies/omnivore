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
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:omnivore.db?mode=rwc".to_string());
    let db = Database::new(&db_url).await?;
    tracing::info!("Database initialized at {db_url}");

    // State plainly what this instance allows; both access controls default
    // to open and neither is visible from the UI.
    log_security_posture(&db).await;

    // Background housekeeping: expired sessions, permission cache, stale
    // source blobs. Without it these tables only ever grow.
    maintenance::spawn(db.clone());

    // Router
    let app = build_router(db.clone());

    // Serve
    let addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".to_string());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("Omnivore Dashboard listening on {addr}");
    // Connect info is what the ingest rate limiter uses to identify clients
    // when there is no reverse proxy in front supplying X-Forwarded-For.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    tracing::info!("Shutting down gracefully, closing SQLite pool...");
    db.close().await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
