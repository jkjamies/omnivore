use axum::extract::{Path, Query, Request, State};
use axum::http::{Extensions, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json, Redirect, Response};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use omnivore_core::model::session::AuthUser;
use omnivore_core::storage::Database;
use serde::{Deserialize, Serialize};

pub(crate) const SESSION_COOKIE: &str = "omnivore_session";
const OAUTH_STATE_COOKIE: &str = "omnivore_oauth_state";
const OAUTH_STATE_TTL_SECS: i64 = 10 * 60;
const GITHUB_AUTH_JSON_MAX_BYTES: usize = 64 * 1024;

/// Scopes requested at login.
///
/// The default is deliberately read-only and does **not** include `repo`.
/// `repo` grants full read *and write* access to every private repository the
/// user can reach, and the resulting token is stored server-side for the life
/// of the session — far more authority than a coverage dashboard needs to show
/// a trend line. Operators who want the on-demand source view to work for
/// private repositories opt in explicitly:
///
/// ```text
/// OMNIVORE_GITHUB_SCOPES=read:user,read:org,repo
/// ```
const DEFAULT_OAUTH_SCOPES: &str = "read:user,read:org";

fn oauth_scopes() -> String {
    // Normalise "read:user, repo" or "read:user repo" to "read:user,repo" so a
    // stray space doesn't become part of a scope name.
    std::env::var("OMNIVORE_GITHUB_SCOPES")
        .ok()
        .map(|s| {
            s.split(|c: char| c == ',' || c.is_whitespace())
                .filter(|scope| !scope.is_empty())
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_OAUTH_SCOPES.to_string())
}

/// Whether to mark auth cookies `Secure`.
///
/// Defaults to on when the dashboard is advertised over HTTPS, off otherwise —
/// a `Secure` cookie is simply never sent over plain HTTP, which would break
/// login for someone running this on `http://localhost:3000`. Override with
/// `OMNIVORE_COOKIE_SECURE=true|false`.
pub(crate) fn cookie_secure() -> bool {
    match std::env::var("OMNIVORE_COOKIE_SECURE") {
        Ok(v) if !v.trim().is_empty() => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => std::env::var("OMNIVORE_DASHBOARD_URL")
            .map(|url| url.trim_start().starts_with("https://"))
            .unwrap_or(false),
    }
}

/// Constant-time string comparison for the OAuth state token.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn oauth_state_cookie_name() -> &'static str {
    if cookie_secure() {
        "__Host-omnivore_oauth_state"
    } else {
        OAUTH_STATE_COOKIE
    }
}

fn sign_oauth_state_mac_with_key(key: &str, payload: &str) -> String {
    let msg = format!("omnivore-oauth-state-v1:{payload}");
    let mac = omnivore_core::webhooks::sign_hmac_sha256(key, msg.as_bytes());
    let hex_digest = mac.strip_prefix("sha256=").unwrap_or(&mac);
    hex_digest[..32.min(hex_digest.len())].to_string()
}

/// Mint a signed, timestamped OAuth `state` token (`<64-hex-rand>.<unix-ts>.<32-hex-mac>`).
///
/// Signing stops unauthenticated callers from forging matching state pairs to
/// hammer GitHub's token exchange endpoint on `/auth/callback`, and over HTTPS
/// the `__Host-` cookie prefix prevents sibling-subdomain cookie tossing.
pub(crate) fn mint_oauth_state_at(now_ts: i64) -> String {
    let random = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let payload = format!("{random}.{now_ts}");
    let key = crate::routes::csrf::signing_key();
    let sig = sign_oauth_state_mac_with_key(&key, &payload);
    format!("{payload}.{sig}")
}

/// Verify an OAuth `state` token's HMAC signature (across active and rotated
/// previous secret keys) and 10-minute server-side TTL.
pub(crate) fn verify_oauth_state_at(state: &str, now_ts: i64) -> bool {
    let mut parts = state.split('.');
    let (Some(random), Some(ts_str), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if random.len() != 64 || !random.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(ts) = ts_str.parse::<i64>() else {
        return false;
    };
    let age = now_ts.saturating_sub(ts);
    if !(-60..=OAUTH_STATE_TTL_SECS).contains(&age) {
        return false;
    }
    let payload = format!("{random}.{ts_str}");
    crate::routes::csrf::verification_keys()
        .iter()
        .any(|key| constant_time_eq(&sign_oauth_state_mac_with_key(key, &payload), sig))
}

fn state_removal_cookie() -> Cookie<'static> {
    Cookie::build((oauth_state_cookie_name(), ""))
        .path("/")
        .http_only(true)
        .secure(cookie_secure())
        .same_site(SameSite::Lax)
        .build()
}

/// Decide whether an unauthenticated request should receive a browser redirect
/// to `/auth/login` or a machine-readable `401 Unauthorized`.
fn should_redirect_to_login(request: &Request) -> bool {
    if request.method() != Method::GET {
        return false;
    }
    // HTMX partial requests expect an HTTP status code rather than an HTML login
    // page swapped into a fragment container.
    if request.headers().contains_key("hx-request") {
        return false;
    }
    request
        .headers()
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"))
}

/// OAuth configuration, loaded from environment.
#[derive(Clone, Debug)]
pub struct OAuthConfig {
    pub client_id: String,
    pub client_secret: String,
}

impl OAuthConfig {
    /// Returns None if OAuth is not configured (dashboard stays open).
    pub fn from_env() -> Option<Self> {
        let client_id = std::env::var("GITHUB_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        let client_secret = std::env::var("GITHUB_CLIENT_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        Some(Self {
            client_id,
            client_secret,
        })
    }
}

/// Runtime authentication and authorization policy.
///
/// Built from environment variables in production via [`Self::from_env`], and
/// constructible directly in tests so auth modes can be verified concurrently
/// without mutating process-wide environment variables.
#[derive(Clone, Debug, Default)]
pub struct AuthPolicy {
    pub oauth: Option<OAuthConfig>,
    pub require_login_to_view: bool,
    pub require_api_key: bool,
    pub admin_users: Vec<String>,
    pub github_org: Option<String>,
    /// Optional explicit allowlist of GitHub usernames permitted to sign in and
    /// view the dashboard (`OMNIVORE_ALLOWED_USERS`).
    pub allowed_users: Vec<String>,
}

fn parse_csv_env(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

impl AuthPolicy {
    pub fn from_env() -> Self {
        let admin_users = parse_csv_env("OMNIVORE_ADMIN_USERS");
        let allowed_users = parse_csv_env("OMNIVORE_ALLOWED_USERS");
        let github_org = std::env::var("OMNIVORE_GITHUB_ORG")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            oauth: OAuthConfig::from_env(),
            require_login_to_view: require_login_to_view(),
            require_api_key: crate::routes::api_auth::api_key_required(),
            admin_users,
            github_org,
            allowed_users,
        }
    }

    pub fn oauth_enabled(&self) -> bool {
        self.oauth.is_some()
    }
}

/// Redirect to GitHub OAuth authorization page.
///
/// Mints a signed, single-use `state` token with a server-enforced 10-minute
/// TTL, stashes it in an `HttpOnly` cookie, and echoes it to GitHub. `callback`
/// refuses any response whose `state` is unsigned, expired, or mismatched,
/// blocking login-CSRF and unauthenticated OAuth token-exchange amplification.
pub async fn login(
    State(config): State<OAuthConfig>,
    extensions: Extensions,
    headers: HeaderMap,
    jar: CookieJar,
) -> Response {
    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    if let Err(err) = crate::routes::rate_limit::check_bucket(
        crate::routes::rate_limit::RateLimitBucket::Auth,
        &crate::routes::rate_limit::client_key(&headers, peer_ip),
        1,
    ) {
        return err.into_response();
    }

    let state = mint_oauth_state_at(chrono::Utc::now().timestamp());

    // Short-lived (10 minute) cookie; consumed and removed by /auth/callback.
    let state_cookie = Cookie::build((oauth_state_cookie_name(), state.clone()))
        .path("/")
        .http_only(true)
        .secure(cookie_secure())
        .same_site(SameSite::Lax)
        .max_age(
            std::time::Duration::from_secs(OAUTH_STATE_TTL_SECS as u64)
                .try_into()
                .expect("10 minutes fits in cookie::time::Duration"),
        )
        .build();

    // client_id and the scope list are operator-configured, so encode them
    // rather than trusting them to be query-safe.
    let scopes = oauth_scopes();
    let url = reqwest::Url::parse_with_params(
        "https://github.com/login/oauth/authorize",
        [
            ("client_id", config.client_id.as_str()),
            ("scope", scopes.as_str()),
            ("state", state.as_str()),
        ],
    )
    .expect("static authorize URL parses");

    (jar.add(state_cookie), Redirect::temporary(url.as_str())).into_response()
}

#[derive(Deserialize)]
pub struct CallbackParams {
    code: String,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct GitHubUser {
    login: String,
    avatar_url: Option<String>,
}

/// Handle the OAuth callback from GitHub.
pub async fn callback(
    State((db, config)): State<(Database, OAuthConfig)>,
    extensions: Extensions,
    headers: HeaderMap,
    jar: CookieJar,
    Query(params): Query<CallbackParams>,
) -> Response {
    let peer_ip = extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(addr)| addr.ip());
    if let Err(err) = crate::routes::rate_limit::check_bucket(
        crate::routes::rate_limit::RateLimitBucket::Auth,
        &crate::routes::rate_limit::client_key(&headers, peer_ip),
        1,
    ) {
        return err.into_response();
    }

    // Verify the CSRF state before spending the code. Both halves must be
    // present, equal, validly server-signed, and within the 10-minute TTL.
    let Some(expected_state) = jar
        .get(oauth_state_cookie_name())
        .map(|c| c.value().to_string())
        .filter(|s| !s.is_empty())
    else {
        return (
            StatusCode::BAD_REQUEST,
            "Missing OAuth state cookie — restart login from /auth/login",
        )
            .into_response();
    };

    // Single-use cookie: always clear it on callback (including on mismatch).
    let jar = jar.remove(state_removal_cookie());

    let provided_state = params.state.as_deref().unwrap_or_default();
    let now_ts = chrono::Utc::now().timestamp();
    if !constant_time_eq(&expected_state, provided_state)
        || !verify_oauth_state_at(&expected_state, now_ts)
    {
        return (
            jar,
            (
                StatusCode::BAD_REQUEST,
                "Invalid or expired OAuth state — possible login CSRF; restart login",
            ),
        )
            .into_response();
    }

    // Exchange code for access token
    let client = omnivore_core::http_client();
    let token_resp = match client
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "client_id": config.client_id,
            "client_secret": config.client_secret,
            "code": params.code,
        }))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "GitHub OAuth token exchange request failed");
            return (
                jar,
                (
                    StatusCode::BAD_GATEWAY,
                    "GitHub authentication failed — please try again",
                ),
            )
                .into_response();
        }
    };

    if !token_resp.status().is_success() {
        tracing::warn!(
            status = token_resp.status().as_u16(),
            "GitHub OAuth token exchange returned non-success status"
        );
        return (
            jar,
            (
                StatusCode::BAD_GATEWAY,
                "GitHub authentication failed — please try again",
            ),
        )
            .into_response();
    }

    let token_data: TokenResponse =
        match omnivore_core::read_json_capped(token_resp, GITHUB_AUTH_JSON_MAX_BYTES).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "Invalid GitHub OAuth token response payload");
                return (
                    jar,
                    (
                        StatusCode::BAD_GATEWAY,
                        "GitHub authentication failed — please try again",
                    ),
                )
                    .into_response();
            }
        };

    // Fetch user profile
    let user_resp = match client
        .get("https://api.github.com/user")
        .header(
            "Authorization",
            format!("Bearer {}", token_data.access_token),
        )
        .header("User-Agent", "omnivore-dashboard")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "GitHub user profile request failed");
            return (
                jar,
                (
                    StatusCode::BAD_GATEWAY,
                    "GitHub profile lookup failed — please try again",
                ),
            )
                .into_response();
        }
    };

    if !user_resp.status().is_success() {
        tracing::warn!(
            status = user_resp.status().as_u16(),
            "GitHub user profile returned non-success status"
        );
        return (
            jar,
            (
                StatusCode::BAD_GATEWAY,
                "GitHub profile lookup failed — please try again",
            ),
        )
            .into_response();
    }

    let github_user: GitHubUser =
        match omnivore_core::read_json_capped(user_resp, GITHUB_AUTH_JSON_MAX_BYTES).await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(error = %e, "Invalid GitHub user profile payload");
                return (
                    jar,
                    (
                        StatusCode::BAD_GATEWAY,
                        "GitHub profile lookup failed — please try again",
                    ),
                )
                    .into_response();
            }
        };

    // Enforce configured org / allowlist scoping BEFORE minting a 7-day session
    // so arbitrary GitHub.com accounts cannot sign in to a private dashboard.
    let policy = extensions
        .get::<AuthPolicy>()
        .cloned()
        .unwrap_or_else(AuthPolicy::from_env);
    let candidate = AuthUser {
        username: github_user.login.clone(),
        github_token: token_data.access_token.clone(),
        avatar_url: github_user.avatar_url.clone(),
    };
    if !is_authorized_viewer_with_policy(&db, &policy, &candidate).await {
        tracing::warn!(
            username = %github_user.login,
            "Refusing OAuth login: user is not in OMNIVORE_GITHUB_ORG, OMNIVORE_ALLOWED_USERS, or OMNIVORE_ADMIN_USERS"
        );
        return (
            jar,
            (
                StatusCode::FORBIDDEN,
                "Access denied — your GitHub account is not authorized for this Omnivore instance",
            ),
        )
            .into_response();
    }

    // Create session
    let session = match db
        .create_session(
            &github_user.login,
            &token_data.access_token,
            github_user.avatar_url.as_deref(),
        )
        .await
    {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "Failed to persist OAuth session");
            return (
                jar,
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to create session",
                ),
            )
                .into_response();
        }
    };

    // Prune old sessions occasionally
    let _ = db.prune_expired_sessions().await;

    // Clear any pre-login CSRF cookie so the new authenticated session gets a
    // freshly minted token on next page load.
    let jar = crate::routes::csrf::clear(jar);

    // Set session cookie with Max-Age matching the 7-day DB session TTL
    let cookie = Cookie::build((SESSION_COOKIE, session.id))
        .path("/")
        .http_only(true)
        .secure(cookie_secure())
        .same_site(SameSite::Lax)
        .max_age(
            std::time::Duration::from_secs(7 * 86_400)
                .try_into()
                .expect("7 days fits in cookie::time::Duration"),
        )
        .build();

    (jar.add(cookie), Redirect::to("/")).into_response()
}

#[derive(Deserialize)]
pub struct LogoutForm {
    #[serde(default)]
    csrf_token: Option<String>,
}

/// Destroy session and clear cookie.
pub async fn logout(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    jar: CookieJar,
    axum::Form(form): axum::Form<LogoutForm>,
) -> Result<(CookieJar, Redirect), (StatusCode, String)> {
    let enforced = policy
        .map(|axum::Extension(p)| p.oauth_enabled())
        .unwrap_or_else(oauth_enabled);
    crate::routes::csrf::verify_with_enforced(&jar, form.csrf_token.as_deref(), enforced)?;

    if let Some(cookie) = jar.get(SESSION_COOKIE) {
        let _ = db.delete_session(cookie.value()).await;
    }

    let removal = Cookie::build((SESSION_COOKIE, ""))
        .path("/")
        .http_only(true)
        .secure(cookie_secure())
        .same_site(SameSite::Lax)
        .build();

    let jar = crate::routes::csrf::clear(jar.remove(removal));
    Ok((jar, Redirect::to("/")))
}

#[derive(Serialize)]
pub struct AuthStatusResponse {
    pub oauth_enabled: bool,
    pub logged_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csrf_token: Option<String>,
}

/// Is OAuth configured? When it is not, the dashboard runs fully open by
/// design and every guard below short-circuits.
pub fn oauth_enabled() -> bool {
    OAuthConfig::from_env().is_some()
}

/// Get auth status: whether OAuth is configured and current user info.
pub async fn me(
    State(db): State<Database>,
    policy: Option<axum::Extension<AuthPolicy>>,
    jar: CookieJar,
) -> (CookieJar, Json<AuthStatusResponse>) {
    let oauth_enabled = policy
        .map(|axum::Extension(p)| p.oauth_enabled())
        .unwrap_or_else(oauth_enabled);
    let user = extract_user(&db, &jar).await;
    let (jar, csrf_token) = if oauth_enabled && user.is_some() {
        let (jar, tok) = crate::routes::csrf::issue(jar);
        (jar, Some(tok))
    } else {
        (jar, None)
    };
    (
        jar,
        Json(AuthStatusResponse {
            oauth_enabled,
            logged_in: user.is_some(),
            username: user.as_ref().map(|u| u.username.clone()),
            avatar_url: user.as_ref().and_then(|u| u.avatar_url.clone()),
            csrf_token,
        }),
    )
}

/// Extract the authenticated user from the session cookie.
/// Returns None if not authenticated or session expired.
pub async fn extract_user(db: &Database, jar: &CookieJar) -> Option<AuthUser> {
    let cookie = jar.get(SESSION_COOKIE)?;
    let session = db.get_session(cookie.value()).await.ok()??;
    Some(AuthUser {
        username: session.github_username,
        github_token: session.github_token,
        avatar_url: session.avatar_url,
    })
}

/// Check whether `user` is permitted to read `repo` (either a dashboard admin
/// or holding at least read permission on that GitHub repository).
pub async fn can_read_repo(db: &Database, user: &AuthUser, repo: &str) -> bool {
    let policy = AuthPolicy::from_env();
    can_read_repo_with_policy(db, &policy, user, repo).await
}

pub async fn can_read_repo_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    user: &AuthUser,
    repo: &str,
) -> bool {
    if !is_authorized_viewer_with_policy(db, policy, user).await {
        return false;
    }
    if is_dashboard_admin_with_policy(db, policy, user).await {
        return true;
    }
    let perm = check_repo_permission(db, user, repo).await;
    matches!(
        perm.as_str(),
        "admin" | "maintain" | "write" | "triage" | "read"
    )
}

/// Check the user's permission on a GitHub repo.
/// Returns the permission string: "admin", "maintain", "write", "read", or "none".
///
/// Only definitive responses from GitHub (200/403/404) are cached; transient
/// network or 5xx errors return `"none"` without poisoning the 5-minute cache.
pub async fn check_repo_permission(db: &Database, user: &AuthUser, repo: &str) -> String {
    if let Ok(Some(cached)) = db.get_cached_permission(&user.username, repo).await {
        return cached;
    }

    match fetch_repo_permission(&user.github_token, &user.username, repo).await {
        Ok(permission) => {
            let _ = db.cache_permission(&user.username, repo, &permission).await;
            permission
        }
        Err(()) => {
            tracing::warn!(
                username = %user.username,
                repo = %repo,
                "Transient error fetching GitHub repo permission; denying without caching"
            );
            "none".to_string()
        }
    }
}

fn is_valid_github_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && s != "."
        && s != ".."
}

/// Returns `Ok(permission)` for definitive GitHub outcomes (200, 403, 404, or
/// invalid identifier), and `Err(())` for transient transport/5xx/429 errors.
async fn fetch_repo_permission(token: &str, username: &str, repo: &str) -> Result<String, ()> {
    if !omnivore_core::validation::is_valid_repo_slug(repo) || !is_valid_github_ident(username) {
        return Ok("none".to_string());
    }
    let client = omnivore_core::http_client();
    let url = format!(
        "https://api.github.com/repos/{}/collaborators/{}/permission",
        repo, username
    );

    let resp = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", "omnivore-dashboard")
        .send()
        .await
        .map_err(|_| ())?;

    let status = resp.status();
    if status.is_success() {
        #[derive(Deserialize)]
        struct PermResp {
            permission: String,
        }
        let data: PermResp = omnivore_core::read_json_capped(resp, GITHUB_AUTH_JSON_MAX_BYTES)
            .await
            .map_err(|_| ())?;
        return Ok(data.permission);
    }

    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND {
        return Ok("none".to_string());
    }

    Err(())
}

/// Active membership level for a GitHub organization.
///
/// Pending org invitations (`state != "active"`) map to [`OrgMembership::None`]
/// so an unaccepted invite never grants admin or viewer privileges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrgMembership {
    Admin,
    Member,
    None,
}

impl OrgMembership {
    fn as_cache_str(self) -> &'static str {
        match self {
            OrgMembership::Admin => "admin",
            OrgMembership::Member => "member",
            OrgMembership::None => "none",
        }
    }

    fn from_cache_str(s: &str) -> Self {
        match s {
            "admin" => OrgMembership::Admin,
            "member" => OrgMembership::Member,
            _ => OrgMembership::None,
        }
    }
}

/// Look up (and 5-minute cache) a user's active membership in `org`.
///
/// Returns `None` on transient GitHub errors without poisoning the cache.
async fn check_org_membership_cached(
    db: &Database,
    user: &AuthUser,
    org: &str,
) -> Option<OrgMembership> {
    // Versioned cache key so legacy `org:{org}` rows (which previously stored
    // `"member"` for non-admin 403/404 outsiders) never grant viewer access
    // across an in-place upgrade.
    let cache_key = format!("org-v2:{org}");
    if let Ok(Some(cached)) = db.get_cached_permission(&user.username, &cache_key).await {
        return Some(OrgMembership::from_cache_str(&cached));
    }
    match fetch_org_membership(&user.github_token, &user.username, org).await {
        Some(membership) => {
            let _ = db
                .cache_permission(&user.username, &cache_key, membership.as_cache_str())
                .await;
            Some(membership)
        }
        None => {
            tracing::warn!(
                username = %user.username,
                org = %org,
                "Transient error checking GitHub org membership; denying without caching"
            );
            None
        }
    }
}

/// Check whether an authenticated GitHub user is authorized to sign in and
/// view the dashboard under `policy`.
///
/// - When neither `OMNIVORE_GITHUB_ORG` nor `OMNIVORE_ALLOWED_USERS` is
///   configured, any authenticated GitHub user is permitted (and startup
///   posture logging warns operators if `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true`).
/// - When either `OMNIVORE_GITHUB_ORG` or `OMNIVORE_ALLOWED_USERS` is set, the
///   user must match `OMNIVORE_ADMIN_USERS`, match `OMNIVORE_ALLOWED_USERS`, or
///   hold an **active** membership (`admin` or `member`) in `OMNIVORE_GITHUB_ORG`.
pub async fn is_authorized_viewer_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    user: &AuthUser,
) -> bool {
    if policy.github_org.is_none() && policy.allowed_users.is_empty() {
        return true;
    }
    if policy
        .admin_users
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&user.username))
    {
        return true;
    }
    if policy
        .allowed_users
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&user.username))
    {
        return true;
    }
    if let Some(ref org) = policy.github_org {
        return matches!(
            check_org_membership_cached(db, user, org).await,
            Some(OrgMembership::Admin | OrgMembership::Member)
        );
    }
    false
}

/// Check if the user is a *dashboard* admin — able to change global settings
/// and mint global API keys.
///
/// Resolution order:
/// 1. `OMNIVORE_ADMIN_USERS` — an explicit comma-separated allowlist of GitHub
///    usernames. Unambiguous, and the recommended setting for a self-hosted
///    instance.
/// 2. `OMNIVORE_GITHUB_ORG` — active owners of that org are admins (cached 5 min).
/// 3. Otherwise: nobody. There is deliberately no "admin on any linked repo"
///    fallback. Projects are auto-created by ingest, and anyone who can reach
///    an open ingest endpoint can create one pointing at a repo they own — so
///    that rule let an outsider promote themselves to dashboard admin by
///    uploading a report and linking their own repository.
pub async fn is_dashboard_admin(db: &Database, user: &AuthUser) -> bool {
    let policy = AuthPolicy::from_env();
    is_dashboard_admin_with_policy(db, &policy, user).await
}

pub async fn is_dashboard_admin_with_policy(
    db: &Database,
    policy: &AuthPolicy,
    user: &AuthUser,
) -> bool {
    if !policy.admin_users.is_empty() {
        return policy
            .admin_users
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&user.username));
    }

    if let Some(ref org) = policy.github_org {
        return matches!(
            check_org_membership_cached(db, user, org).await,
            Some(OrgMembership::Admin)
        );
    }

    tracing::warn!(
        username = %user.username,
        "Admin access denied: set OMNIVORE_ADMIN_USERS or OMNIVORE_GITHUB_ORG to grant it"
    );
    false
}

// -- Auth middleware --
// When OAuth is not configured, all requests pass through (open access), EXCEPT
// when OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true which fails closed with 503 rather
// than silently exposing a dashboard the operator intended to lock down.
// When OAuth IS configured, these enforce login and permission checks.

/// Middleware: require login to *view* anything, when the operator asks for it.
///
/// Coverage numbers, file paths, and hotspots are world-readable by default —
/// only mutations are gated. That is a reasonable default for an internal tool,
/// but file paths alone reveal a good deal about a private codebase, so
/// `OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true` extends the login requirement over the
/// read-only pages and API too.
///
/// Health and auth endpoints stay open regardless: they are how a load balancer
/// checks liveness and how a user gets logged in.
pub async fn require_login_to_view_middleware(
    State((db, policy)): State<(Database, AuthPolicy)>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Response {
    if !policy.require_login_to_view {
        return next.run(request).await;
    }
    if !policy.oauth_enabled() {
        tracing::error!(
            "Refusing read request: OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true but GitHub OAuth is not configured"
        );
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Login is required to view this dashboard, but GitHub OAuth is not configured",
        )
            .into_response();
    }
    if let Some(user) = extract_user(&db, &jar).await {
        if !is_authorized_viewer_with_policy(&db, &policy, &user).await {
            return StatusCode::FORBIDDEN.into_response();
        }
        return next.run(request).await;
    }

    if should_redirect_to_login(&request) {
        Redirect::to("/auth/login").into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

/// Is view access gated behind login?
pub fn require_login_to_view() -> bool {
    matches!(
        std::env::var("OMNIVORE_REQUIRE_LOGIN_TO_VIEW")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Middleware: require write access to the project named in the path.
///
/// Applied to every mutating project route. Write access means dashboard admin,
/// or admin/maintain/write on the repo the project is linked to.
///
/// A project with no linked repository has nothing to check permissions
/// against, so it is admin-only.
pub async fn require_project_write_middleware(
    State((db, policy)): State<(Database, AuthPolicy)>,
    Path(params): Path<std::collections::HashMap<String, String>>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Response {
    if !policy.oauth_enabled() {
        if policy.require_login_to_view {
            tracing::error!(
                "Refusing project settings request: OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true but GitHub OAuth is not configured"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Login is required to access this dashboard, but GitHub OAuth is not configured",
            )
                .into_response();
        }
        return next.run(request).await;
    }

    let Some(project_id) = params.get("project_id") else {
        // Fail closed: this middleware is only mounted on routes that have a
        // {project_id}, so a missing one means a routing mistake.
        tracing::error!(
            "require_project_write_middleware mounted on a route without {{project_id}}"
        );
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let Some(user) = extract_user(&db, &jar).await else {
        return if should_redirect_to_login(&request) {
            Redirect::to("/auth/login").into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        };
    };

    if has_project_write(&db, &policy, &user, project_id).await {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// Middleware: require dashboard admin when OAuth is enabled.
pub async fn require_admin_middleware(
    State((db, policy)): State<(Database, AuthPolicy)>,
    jar: CookieJar,
    request: Request,
    next: Next,
) -> Response {
    if !policy.oauth_enabled() {
        if policy.require_login_to_view {
            tracing::error!(
                "Refusing admin request: OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true but GitHub OAuth is not configured"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "Login is required to access this dashboard, but GitHub OAuth is not configured",
            )
                .into_response();
        }
        return next.run(request).await;
    }
    match extract_user(&db, &jar).await {
        None => {
            if should_redirect_to_login(&request) {
                Redirect::to("/auth/login").into_response()
            } else {
                StatusCode::UNAUTHORIZED.into_response()
            }
        }
        Some(user) => {
            if is_dashboard_admin_with_policy(&db, &policy, &user).await {
                next.run(request).await
            } else {
                StatusCode::FORBIDDEN.into_response()
            }
        }
    }
}

async fn has_project_write(
    db: &Database,
    policy: &AuthPolicy,
    user: &AuthUser,
    project_id: &str,
) -> bool {
    if !is_authorized_viewer_with_policy(db, policy, user).await {
        return false;
    }
    if is_dashboard_admin_with_policy(db, policy, user).await {
        return true;
    }

    if let Ok(Some(project)) = db.get_project(project_id).await
        && let Some(ref repo) = project.github_repo
        && !repo.is_empty()
    {
        let perm = check_repo_permission(db, user, repo).await;
        if perm == "admin" || perm == "maintain" || perm == "write" {
            return true;
        }
    }

    false
}

/// Require admin/maintain/write on a project's linked repo (or dashboard admin).
/// Returns Ok(None) if OAuth is not configured and login-to-view is not enabled.
pub async fn require_project_write(
    db: &Database,
    jar: &CookieJar,
    project_id: &str,
) -> Result<Option<AuthUser>, AuthGuardError> {
    let policy = AuthPolicy::from_env();
    if !policy.oauth_enabled() {
        if policy.require_login_to_view {
            return Err(AuthGuardError::ServiceUnavailable);
        }
        return Ok(None);
    }
    let user = extract_user(db, jar)
        .await
        .ok_or(AuthGuardError::Redirect(Redirect::to("/auth/login")))?;

    if has_project_write(db, &policy, &user, project_id).await {
        Ok(Some(user))
    } else {
        Err(AuthGuardError::Forbidden)
    }
}

/// Error type for auth guards that need to distinguish redirect, forbidden, and misconfiguration.
pub enum AuthGuardError {
    Redirect(Redirect),
    Forbidden,
    ServiceUnavailable,
}

impl axum::response::IntoResponse for AuthGuardError {
    fn into_response(self) -> axum::response::Response {
        match self {
            AuthGuardError::Redirect(r) => r.into_response(),
            AuthGuardError::Forbidden => StatusCode::FORBIDDEN.into_response(),
            AuthGuardError::ServiceUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Authentication is required (OMNIVORE_REQUIRE_LOGIN_TO_VIEW=true) but GitHub OAuth is not configured",
            )
                .into_response(),
        }
    }
}

#[derive(Deserialize)]
struct OrgMembershipResp {
    role: String,
    #[serde(default)]
    state: String,
}

fn classify_org_membership(resp: &OrgMembershipResp) -> OrgMembership {
    // GitHub returns 200 with `state: "pending"` for unaccepted org invitations;
    // only active memberships with an explicit `admin` or `member` role grant access.
    if resp.state != "active" {
        return OrgMembership::None;
    }
    match resp.role.as_str() {
        "admin" => OrgMembership::Admin,
        "member" => OrgMembership::Member,
        _ => OrgMembership::None,
    }
}

/// Returns `Some(OrgMembership)` for definitive GitHub outcomes (200, 403, 404,
/// or invalid ident), and `None` on transient errors so the cache is not poisoned.
async fn fetch_org_membership(token: &str, username: &str, org: &str) -> Option<OrgMembership> {
    if !is_valid_github_ident(org) || !is_valid_github_ident(username) {
        return Some(OrgMembership::None);
    }
    let client = omnivore_core::http_client();
    let url = format!(
        "https://api.github.com/orgs/{}/memberships/{}",
        org, username
    );

    let resp = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", "omnivore-dashboard")
        .send()
        .await
        .ok()?;

    let status = resp.status();
    if status.is_success() {
        return omnivore_core::read_json_capped::<OrgMembershipResp>(
            resp,
            GITHUB_AUTH_JSON_MAX_BYTES,
        )
        .await
        .ok()
        .map(|m| classify_org_membership(&m));
    }

    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND {
        return Some(OrgMembership::None);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_state_hmac_and_ttl_reject_forged_and_expired_tokens() {
        let now = 1_700_000_000;
        let state = mint_oauth_state_at(now);
        assert!(verify_oauth_state_at(&state, now));
        assert!(verify_oauth_state_at(&state, now + OAUTH_STATE_TTL_SECS));
        assert!(!verify_oauth_state_at(
            &state,
            now + OAUTH_STATE_TTL_SECS + 1
        ));
        assert!(!verify_oauth_state_at(&state, now - 61));
        assert!(!verify_oauth_state_at("attacker-unsigned-state", now));
        let mut tampered = state.clone();
        tampered.replace_range(0..1, if tampered.starts_with('a') { "b" } else { "a" });
        assert!(!verify_oauth_state_at(&tampered, now));
    }

    #[test]
    fn pending_or_unknown_org_memberships_never_grant_access() {
        assert_eq!(
            classify_org_membership(&OrgMembershipResp {
                role: "admin".into(),
                state: "pending".into(),
            }),
            OrgMembership::None
        );
        assert_eq!(
            classify_org_membership(&OrgMembershipResp {
                role: "member".into(),
                state: "pending".into(),
            }),
            OrgMembership::None
        );
        assert_eq!(
            classify_org_membership(&OrgMembershipResp {
                role: "".into(),
                state: "active".into(),
            }),
            OrgMembership::None
        );
        assert_eq!(
            classify_org_membership(&OrgMembershipResp {
                role: "billing_manager".into(),
                state: "active".into(),
            }),
            OrgMembership::None
        );
        assert_eq!(
            classify_org_membership(&OrgMembershipResp {
                role: "admin".into(),
                state: "active".into(),
            }),
            OrgMembership::Admin
        );
        assert_eq!(
            classify_org_membership(&OrgMembershipResp {
                role: "member".into(),
                state: "active".into(),
            }),
            OrgMembership::Member
        );
    }
}
