pub mod cli;
pub mod maintenance;
pub mod routes;

pub use routes::auth::{AuthPolicy, OAuthConfig};
pub use routes::health::init_uptime;

use axum::http::{HeaderName, HeaderValue, Method, header};
use axum::{Router, routing};
use omnivore_core::storage::Database;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

/// Maximum accepted ingest body.
///
/// Axum's default extractor limit is 2 MiB, which real multi-module coverage
/// reports exceed — but the endpoint is reachable before authentication in open
/// mode, so it needs *a* ceiling rather than none. 32 MiB by default,
/// overridable with `OMNIVORE_MAX_UPLOAD_BYTES`.
const DEFAULT_MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn max_upload_bytes() -> usize {
    std::env::var("OMNIVORE_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MAX_UPLOAD_BYTES)
}

/// Small JSON/form API endpoints (MCP, webhooks, project metadata) never carry
/// multi-megabyte coverage payloads, so cap them well below Axum's 2 MiB default.
const API_CONTROL_BODY_LIMIT: usize = 64 * 1024;

/// Build the CORS layer.
///
/// The previous `CorsLayer::permissive()` allowed any origin, method and
/// header on every route including ingest. For a self-hosted dashboard the
/// right default is same-origin only; operators who genuinely embed badges or
/// call the API cross-origin list their origins in `OMNIVORE_CORS_ORIGINS`
/// (comma-separated, or `*` to restore the old wide-open behaviour).
fn cors_layer() -> CorsLayer {
    let configured = std::env::var("OMNIVORE_CORS_ORIGINS").unwrap_or_default();
    cors_layer_from_value(&configured)
}

/// Build a [`CorsLayer`] from a raw `OMNIVORE_CORS_ORIGINS`-style string.
pub fn cors_layer_from_value(configured: &str) -> CorsLayer {
    let configured = configured.trim();

    if configured.is_empty() {
        return CorsLayer::new();
    }

    if configured == "*" {
        tracing::warn!("OMNIVORE_CORS_ORIGINS=* — every origin may call this API");
        return CorsLayer::permissive();
    }

    let origins: Vec<HeaderValue> = configured
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| match HeaderValue::from_str(s) {
            Ok(v) => Some(v),
            Err(_) => {
                tracing::warn!(origin = %s, "Ignoring malformed CORS origin");
                None
            }
        })
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::PATCH, Method::DELETE])
        // The write API authenticates with X-API-Key and may forward a caller's
        // X-GitHub-Token; without them a cross-origin preflight is refused.
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            HeaderName::from_static("x-api-key"),
            HeaderName::from_static("x-github-token"),
        ])
}

/// Locate the static assets directory in priority order:
/// 1. `OMNIVORE_STATIC_DIR` env var (when set and non-empty),
/// 2. `<executable_dir>/static` (for extracted release tarballs),
/// 3. `./static` in the working directory,
/// 4. compile-time `CARGO_MANIFEST_DIR/static` (for `cargo run`).
fn resolve_static_dir() -> std::path::PathBuf {
    if let Ok(env_dir) = std::env::var("OMNIVORE_STATIC_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return std::path::PathBuf::from(trimmed);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("static");
        if sibling.is_dir() {
            return sibling;
        }
    }
    let cwd_static = std::path::PathBuf::from("static");
    if cwd_static.is_dir() {
        return cwd_static;
    }
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static")
}

/// Build the application router using environment-derived configuration.
pub fn build_router(db: Database) -> Router {
    build_router_with_policy(db, AuthPolicy::from_env())
}

/// Build the application router with an explicit [`AuthPolicy`].
///
/// Extracted so integration tests can exercise OAuth routes, login-to-view
/// enforcement, admin/repo permissions, API-key enforcement, and CSRF checks
/// concurrently without mutating process-wide environment variables.
pub fn build_router_with_policy(db: Database, policy: AuthPolicy) -> Router {
    let static_dir = resolve_static_dir();
    let no_store = || {
        SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, private"),
        )
    };

    // -- Global settings (admin-only when OAuth is enabled) --
    let admin_routes = Router::new()
        .route("/settings", routing::get(routes::settings::settings_page))
        .route("/settings", routing::post(routes::settings::save_settings))
        .route(
            "/settings/api-keys",
            routing::post(routes::settings::create_global_api_key),
        )
        .route(
            "/settings/api-keys/{key_id}/delete",
            routing::post(routes::settings::delete_global_api_key),
        )
        .route(
            "/settings/webhooks",
            routing::post(routes::webhooks::create_global_webhook),
        )
        .route(
            "/settings/webhooks/{webhook_id}/delete",
            routing::post(routes::webhooks::delete_global_webhook),
        )
        .route(
            "/settings/webhooks/{webhook_id}/test",
            routing::post(routes::webhooks::test_global_webhook),
        )
        .layer(axum::extract::DefaultBodyLimit::max(API_CONTROL_BODY_LIMIT))
        .layer(no_store())
        .layer(axum::middleware::from_fn_with_state(
            (db.clone(), policy.clone()),
            routes::auth::require_admin_middleware,
        ));

    // -- Project settings --
    //
    // These all mutate (or expose the API keys of) a specific project, so they
    // require write access to *that* project — not merely a logged-in
    // account, which is what `require_login_middleware` used to check here.
    let project_settings_routes = Router::new()
        .route(
            "/projects/{project_id}/settings",
            routing::get(routes::settings::project_settings_page),
        )
        .route(
            "/projects/{project_id}/thresholds",
            routing::post(routes::settings::save_project_thresholds),
        )
        .route(
            "/projects/{project_id}/tags",
            routing::post(routes::settings::save_project_tags),
        )
        .route(
            "/projects/{project_id}/ratchet",
            routing::post(routes::settings::save_project_ratchet),
        )
        .route(
            "/projects/{project_id}/repository",
            routing::post(routes::settings::save_project_repository),
        )
        .route(
            "/projects/{project_id}/delete",
            routing::post(routes::settings::delete_project),
        )
        .route(
            "/projects/{project_id}/api-keys",
            routing::post(routes::settings::create_project_api_key),
        )
        .route(
            "/projects/{project_id}/api-keys/{key_id}/delete",
            routing::post(routes::settings::delete_project_api_key),
        )
        .route(
            "/projects/{project_id}/webhooks",
            routing::post(routes::webhooks::create_project_webhook),
        )
        .route(
            "/projects/{project_id}/webhooks/{webhook_id}/delete",
            routing::post(routes::webhooks::delete_project_webhook),
        )
        .route(
            "/projects/{project_id}/webhooks/{webhook_id}/test",
            routing::post(routes::webhooks::test_project_webhook),
        )
        .layer(axum::extract::DefaultBodyLimit::max(API_CONTROL_BODY_LIMIT))
        .layer(no_store())
        .layer(axum::middleware::from_fn_with_state(
            (db.clone(), policy.clone()),
            routes::auth::require_project_write_middleware,
        ));

    // -- Read routes --
    //
    // Open by default. `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` puts them behind
    // a session, for instances where the file paths and hotspot lists are
    // themselves sensitive.
    let view_routes = Router::new()
        // Pages (open for viewing)
        .route("/", routing::get(routes::pages::projects_page))
        .route(
            "/projects/{project_id}",
            routing::get(routes::pages::project_detail_page),
        )
        .route(
            "/projects/{project_id}/export/report",
            routing::get(routes::export::export_report).layer(no_store()),
        )
        .route(
            "/projects/{project_id}/files/{*file_path}",
            routing::get(routes::pages::file_coverage_page),
        )
        // Source fragment (HTMX, uses user token if logged in — never cache in shared proxies)
        .route(
            "/api/v1/source/{project_id}/files/{*file_path}",
            routing::get(routes::pages::file_source_fragment).layer(no_store()),
        )
        .route(
            "/api/v1/projects",
            routing::get(routes::projects::list_projects),
        )
        // API: Coverage queries
        .route(
            "/api/v1/coverage/{project_id}/latest",
            routing::get(routes::coverage::get_latest),
        )
        .route(
            "/api/v1/coverage/{project_id}/trend",
            routing::get(routes::coverage::get_trend),
        )
        .route(
            "/api/v1/coverage/{project_id}/series",
            routing::get(routes::coverage::list_series),
        )
        // Embeds
        .route(
            "/embed/{project_id}/trend",
            routing::get(routes::embed::trend_embed),
        )
        // Badge
        .route("/badge/{project_id}", routing::get(routes::badge::badge))
        .layer(axum::middleware::from_fn_with_state(
            (db.clone(), policy.clone()),
            routes::auth::require_login_to_view_middleware,
        ));

    // -- Static assets with conservative caching --
    let static_service = tower::ServiceBuilder::new()
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        ))
        .service(ServeDir::new(static_dir));

    // -- Always-reachable routes --
    //
    // Health checks must answer for a load balancer regardless of auth, the
    // auth endpoints are how a user gets a session in the first place, and the
    // machine endpoints (/mcp, hotspots.md, ingest, webhooks API) authenticate
    // with an API key (or browser session for hotspots.md).
    let mut app = Router::new()
        .merge(admin_routes)
        .merge(project_settings_routes)
        .merge(view_routes)
        .route(
            "/auth/logout",
            routing::post(routes::auth::logout).layer(
                tower::ServiceBuilder::new()
                    .layer(no_store())
                    .layer(axum::extract::DefaultBodyLimit::max(API_CONTROL_BODY_LIMIT)),
            ),
        )
        .route("/auth/me", routing::get(routes::auth::me).layer(no_store()))
        .route("/api/v1/health", routing::get(routes::health::health))
        // The HTML health page shows the same counts /api/v1/health already
        // returns openly, so gating it would protect nothing and could break a
        // health check pointed at it.
        .route("/health", routing::get(routes::pages::health_page))
        // Body size is enforced inside `mcp_post` via `axum::body::to_bytes`
        // AFTER Origin validation, rate-limiting, and auth so oversized
        // payloads return a spec-compliant JSON-RPC 2.0 413 error and
        // unauthenticated callers cannot buffer bodies before auth.
        .route(
            "/mcp",
            routing::post(routes::mcp::mcp_post).get(routes::mcp::mcp_get),
        )
        .route(
            "/api/v1/projects/{project_id}/hotspots.md",
            routing::get(routes::mcp::hotspots_markdown),
        )
        .route(
            "/api/v1/webhooks",
            routing::get(routes::webhooks::api_list_webhooks)
                .post(routes::webhooks::api_create_webhook)
                .layer(axum::extract::DefaultBodyLimit::max(API_CONTROL_BODY_LIMIT)),
        )
        .route(
            "/api/v1/webhooks/{webhook_id}",
            routing::delete(routes::webhooks::api_delete_webhook),
        )
        .route(
            "/api/v1/projects",
            routing::post(routes::projects::create_project)
                .layer(axum::extract::DefaultBodyLimit::max(API_CONTROL_BODY_LIMIT)),
        )
        .route(
            "/api/v1/projects/{project_id}",
            routing::patch(routes::projects::update_project)
                .layer(axum::extract::DefaultBodyLimit::max(API_CONTROL_BODY_LIMIT)),
        )
        .route(
            "/api/v1/ingest/coverage",
            routing::post(routes::coverage::ingest_coverage)
                .layer(axum::extract::DefaultBodyLimit::max(max_upload_bytes())),
        )
        // Static files
        .nest_service("/static", static_service)
        .with_state(db.clone());

    // Auth routes that need OAuthConfig (only registered if OAuth is configured).
    // Merged *before* the shared HTTP middleware stack so /auth/login and
    // /auth/callback receive CSP, Referrer-Policy, X-Content-Type-Options,
    // CORS, and TraceLayer just like every other route.
    if let Some(oauth_config) = policy.oauth.clone() {
        let auth_routes = Router::new()
            .route("/auth/login", routing::get(routes::auth::login))
            .with_state(oauth_config.clone())
            // `state` is verified against a signed cookie set by /auth/login
            .route("/auth/callback", routing::get(routes::auth::callback))
            .with_state((db, oauth_config))
            .layer(no_store());

        app = app.merge(auth_routes);

        tracing::info!("GitHub OAuth enabled");
    } else {
        tracing::info!(
            "GitHub OAuth not configured (GITHUB_CLIENT_ID / GITHUB_CLIENT_SECRET not set)"
        );
    }

    // Shared HTTP middleware applied to every route (including /auth/login and /auth/callback).
    app = app
        .layer(axum::Extension(policy))
        .layer(cors_layer())
        .layer(tower_http::compression::CompressionLayer::new())
        // Strict `script-src 'self'` CSP backstop for HTML views: all dashboard
        // JavaScript is served from external `/static/*.js` files with zero
        // inline `<script>` blocks or `on*=` event attributes, blocking inline
        // script execution even if an escaping bug were ever introduced.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; \
                 script-src 'self'; \
                 style-src 'self' 'unsafe-inline'; \
                 img-src 'self' data: https://avatars.githubusercontent.com; \
                 connect-src 'self'; \
                 frame-ancestors 'none'; \
                 base-uri 'none'; \
                 form-action 'self'; \
                 object-src 'none'",
            ),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        // Default every response to X-Frame-Options: DENY except responses
        // that explicitly opt into framing (e.g. /embed/{project_id}/trend
        // setting `frame-ancestors *`).
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_FRAME_OPTIONS,
            |res: &axum::http::Response<_>| {
                let allows_framing = res
                    .headers()
                    .get(header::CONTENT_SECURITY_POLICY)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|csp| csp.contains("frame-ancestors *"));
                if allows_framing {
                    None
                } else {
                    Some(HeaderValue::from_static("DENY"))
                }
            },
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("permissions-policy"),
            HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("cross-origin-opener-policy"),
            HeaderValue::from_static("same-origin"),
        ))
        .layer(TraceLayer::new_for_http());

    if routes::auth::cookie_secure() {
        app = app.layer(SetResponseHeaderLayer::if_not_present(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        ));
    }

    app
}

/// Log the instance's effective security posture at startup.
///
/// The dashboard has two access controls — OAuth for reading, API keys for
/// writing — and both default to open. Neither is visible from the UI, so an
/// operator can easily believe an instance is protected when it is not. Stating
/// it plainly on every boot is the cheapest way to prevent that.
pub async fn log_security_posture(db: &Database) {
    let oauth = routes::auth::oauth_enabled();
    let require_login = routes::auth::require_login_to_view();
    let key_count = db.any_api_keys_exist().await.unwrap_or(false);
    let require_key = routes::api_auth::api_key_required();
    let has_csv = |name: &str| {
        std::env::var(name)
            .ok()
            .is_some_and(|v| v.split(',').any(|part| !part.trim().is_empty()))
    };
    let has_non_empty = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());

    if oauth {
        if require_login {
            tracing::info!("Read access: login required (OAuth enabled)");
        } else {
            tracing::info!(
                "Read access: OPEN — anyone who can reach this port can browse all coverage. \
                 Set OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true to require a login."
            );
        }
        if !has_non_empty("OMNIVORE_GITHUB_ORG") && !has_csv("OMNIVORE_ALLOWED_USERS") {
            tracing::warn!(
                "GitHub OAuth has no viewer scope (OMNIVORE_GITHUB_ORG / OMNIVORE_ALLOWED_USERS \
                 unset): any GitHub account can sign in. Set OMNIVORE_GITHUB_ORG or \
                 OMNIVORE_ALLOWED_USERS to restrict login."
            );
        }
    } else if require_login {
        tracing::error!(
            "MISCONFIGURED: OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true but GitHub OAuth is not \
             configured (GITHUB_CLIENT_ID / GITHUB_CLIENT_SECRET missing). All read views \
             will fail closed with HTTP 503 until OAuth is configured."
        );
    } else {
        tracing::warn!(
            "Read access: OPEN — GitHub OAuth is not configured, so nobody can log in and \
             everything is world-readable. Set GITHUB_CLIENT_ID / GITHUB_CLIENT_SECRET to enable."
        );
    }

    match (require_key, oauth || require_login, key_count) {
        (true, _, _) => {
            tracing::info!("Write access: API key required (OMNIVORE_REQUIRE_API_KEY=true)")
        }
        (false, _, true) => tracing::info!("Write access: API key required (keys exist)"),
        (false, true, false) => tracing::info!(
            "Write access: API key required (OAuth / OMNIVORE_REQUIRE_LOGIN_TO_VIEW enabled; \
             create a key under /settings to ingest coverage)"
        ),
        (false, false, false) => tracing::warn!(
            "Write access: OPEN — no API keys exist, so anyone can upload coverage and create \
             projects. Create a key under /settings, or set OMNIVORE_REQUIRE_API_KEY=true."
        ),
    }

    // With OAuth on, admin access must be granted explicitly. Without either
    // setting nobody can reach global settings or API keys, which otherwise
    // only shows up as a 403 the first time someone tries.
    if oauth && !has_csv("OMNIVORE_ADMIN_USERS") && !has_non_empty("OMNIVORE_GITHUB_ORG") {
        tracing::warn!(
            "GitHub OAuth is enabled but no dashboard admin is configured: set \
             OMNIVORE_ADMIN_USERS (comma-separated GitHub usernames) or \
             OMNIVORE_GITHUB_ORG, or nobody can manage global settings or API keys"
        );
    }

    if oauth && !omnivore_core::crypto::is_enabled() {
        tracing::warn!(
            "Session GitHub tokens are stored unencrypted. Set OMNIVORE_SECRET_KEY to encrypt \
             them at rest."
        );
    }
}
