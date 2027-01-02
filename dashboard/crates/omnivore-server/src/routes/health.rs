use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use omnivore_core::storage::Database;
use serde::Serialize;

static START_TIME: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn init_uptime() {
    START_TIME.get_or_init(std::time::Instant::now);
}

pub fn start_time() -> Option<std::time::Instant> {
    START_TIME.get().copied()
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
    pub uptime_seconds: u64,
    pub project_count: i64,
    pub snapshot_count: i64,
    pub last_ingest: Option<String>,
    pub db_size: String,
}

pub async fn health(State(db): State<Database>) -> (StatusCode, Json<HealthResponse>) {
    let uptime = START_TIME.get().map(|t| t.elapsed().as_secs()).unwrap_or(0);

    match db.get_health_stats().await {
        Ok(s) => (
            StatusCode::OK,
            Json(HealthResponse {
                status: "ok",
                version: env!("CARGO_PKG_VERSION"),
                uptime_seconds: uptime,
                project_count: s.project_count,
                snapshot_count: s.snapshot_count,
                last_ingest: s.last_ingest,
                db_size: format_bytes(s.db_size_bytes),
            }),
        ),
        Err(e) => {
            tracing::error!(error = %e, "Health check database query failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(HealthResponse {
                    status: "error",
                    version: env!("CARGO_PKG_VERSION"),
                    uptime_seconds: uptime,
                    project_count: 0,
                    snapshot_count: 0,
                    last_ingest: None,
                    db_size: "unknown".into(),
                }),
            )
        }
    }
}

pub fn format_bytes(bytes: i64) -> String {
    let bytes = bytes.max(0);
    const KB: i64 = 1024;
    const MB: i64 = 1024 * 1024;
    const GB: i64 = 1024 * 1024 * 1024;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else if bytes < GB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    }
}
