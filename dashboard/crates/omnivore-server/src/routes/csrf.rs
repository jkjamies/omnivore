//! CSRF protection for the HTML form endpoints.
//!
//! The settings pages submit ordinary `POST` forms that change global
//! thresholds, delete projects, and mint API keys. `SameSite=Lax` blocks the
//! obvious cross-site form post, and that is why this was not a critical gap —
//! but it is the *only* thing that was stopping it. Lax is a browser-side
//! default that a same-site subdomain, an older browser, or a future relaxation
//! of the routes' cookie settings would quietly remove, and the actions behind
//! these forms are destructive.
//!
//! ## Design: signed double-submit
//!
//! A token is a random value plus an HMAC over it, handed out in a cookie and
//! echoed in a hidden form field. A request is accepted only when both are
//! present, equal, and carry a valid signature. An attacker on another origin
//! can neither read the cookie (to copy it into their form) nor forge the
//! signature, so they cannot produce a matching pair.
//!
//! Signing means the server does not have to remember issued tokens, which
//! keeps this stateless across restarts and avoids another table.
//!
//! ## Applicability
//!
//! Only enforced when OAuth is enabled. With no authentication there is no
//! session for an attacker to ride, so demanding a token would add friction
//! (and break `curl`-driven setup) while protecting nothing.

use axum::http::StatusCode;
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};

pub const COOKIE_NAME: &str = "omnivore_csrf";
pub const FIELD_NAME: &str = "csrf_token";

/// Issue a token, returning it alongside the cookie that must be set with it.
///
/// The cookie is deliberately **not** `HttpOnly`: the double-submit pattern
/// requires the page to read it. It carries no authority on its own — it
/// authorises nothing without the session cookie, which stays `HttpOnly`.
pub fn issue(jar: CookieJar) -> (CookieJar, String) {
    let session_id = session_binding(&jar);
    // Reuse an existing valid token bound to the current session so multiple
    // forms on a page, and multiple tabs, all agree.
    if let Some(existing) = jar.get(COOKIE_NAME).map(|c| c.value().to_string())
        && verify_signature(&existing, session_id)
    {
        return (jar, existing);
    }

    let token = mint(session_id);
    let cookie = Cookie::build((COOKIE_NAME, token.clone()))
        .path("/")
        .http_only(false)
        .secure(super::auth::cookie_secure())
        .same_site(SameSite::Lax)
        .build();

    (jar.add(cookie), token)
}

/// Remove the CSRF cookie (called on login and logout so tokens never span
/// an authentication boundary).
pub fn clear(jar: CookieJar) -> CookieJar {
    let removal = Cookie::build((COOKIE_NAME, ""))
        .path("/")
        .http_only(false)
        .secure(super::auth::cookie_secure())
        .same_site(SameSite::Lax)
        .build();
    jar.remove(removal)
}

/// Validate the token submitted with a form against the cookie when OAuth is
/// enabled in the environment.
pub fn verify(jar: &CookieJar, submitted: Option<&str>) -> Result<(), (StatusCode, String)> {
    verify_with_enforced(jar, submitted, super::auth::oauth_enabled())
}

/// Validate the token submitted with a form against the cookie when `enforced`
/// is true.
///
/// The token's HMAC is bound to the caller's `omnivore_session` cookie so a
/// valid CSRF token obtained by another user (e.g. via `/auth/me`) and tossed
/// from a sibling subdomain cannot authorize a victim's destructive form POST.
pub fn verify_with_enforced(
    jar: &CookieJar,
    submitted: Option<&str>,
    enforced: bool,
) -> Result<(), (StatusCode, String)> {
    if !enforced {
        return Ok(());
    }

    let Some(session_id) = jar
        .get(super::auth::SESSION_COOKIE)
        .map(|c| c.value())
        .filter(|s| !s.is_empty())
    else {
        return Err(csrf_error());
    };

    let cookie = jar.get(COOKIE_NAME).map(|c| c.value().to_string());
    let (Some(cookie), Some(submitted)) = (cookie, submitted) else {
        return Err(csrf_error());
    };

    if !verify_signature(&cookie, session_id) || !constant_time_eq(&cookie, submitted) {
        return Err(csrf_error());
    }

    Ok(())
}

fn session_binding(jar: &CookieJar) -> &str {
    jar.get(super::auth::SESSION_COOKIE)
        .map(|c| c.value())
        .unwrap_or("")
}

fn csrf_error() -> (StatusCode, String) {
    (
        StatusCode::FORBIDDEN,
        "CSRF check failed — reload the page and try again".to_string(),
    )
}

fn mint(session_id: &str) -> String {
    let random = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let signature = sign(session_id, &random);
    format!("{random}.{signature}")
}

fn verify_signature(token: &str, session_id: &str) -> bool {
    let Some((random, signature)) = token.split_once('.') else {
        return false;
    };
    verification_keys()
        .iter()
        .any(|key| constant_time_eq(&sign_with_key(key, session_id, random), signature))
}

/// RFC 2104 HMAC-SHA256 tag (truncated to 128 bits / 32 hex chars) over the
/// session binding and random half with domain separation.
///
/// Keyed by `OMNIVORE_SECRET_KEY` when set, so tokens survive a restart. With
/// no key configured we fall back to a per-process key: tokens are then
/// invalidated by a restart, which costs a page reload and is preferable to a
/// predictable constant.
fn sign(session_id: &str, value: &str) -> String {
    let key = signing_key();
    sign_with_key(&key, session_id, value)
}

fn sign_with_key(key: &str, session_id: &str, value: &str) -> String {
    let msg = format!("omnivore-csrf-v3:{}:{session_id}:{value}", session_id.len());
    let mac = omnivore_core::webhooks::sign_hmac_sha256(key, msg.as_bytes());
    let hex_digest = mac.strip_prefix("sha256=").unwrap_or(&mac);
    hex_digest[..32.min(hex_digest.len())].to_string()
}

pub(crate) fn signing_key() -> String {
    static PROCESS_KEY: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| uuid::Uuid::new_v4().to_string());

    std::env::var("OMNIVORE_SECRET_KEY")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| PROCESS_KEY.clone())
}

/// Keys accepted when verifying signed CSRF and OAuth state tokens: the active
/// primary key followed by any non-empty `OMNIVORE_SECRET_KEY_PREVIOUS` keys
/// for zero-downtime key rotation.
pub(crate) fn verification_keys() -> Vec<String> {
    let mut keys = vec![signing_key()];
    if let Ok(prev) = std::env::var("OMNIVORE_SECRET_KEY_PREVIOUS") {
        for part in prev.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !keys.iter().any(|k| k == part) {
                keys.push(part.to_string());
            }
        }
    }
    keys
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minted_token_verifies_only_for_its_bound_session() {
        let token = mint("sess-alice");
        assert!(verify_signature(&token, "sess-alice"));
        assert!(!verify_signature(&token, "sess-bob"));
        assert!(!verify_signature(&token, ""));
    }

    #[test]
    fn a_forged_token_does_not_verify() {
        // An attacker who can guess the random half still cannot sign it.
        assert!(!verify_signature(
            "deadbeef.0000000000000000000000000000000",
            "sess-alice"
        ));
        assert!(!verify_signature("no-separator", "sess-alice"));
        assert!(!verify_signature("", "sess-alice"));
    }

    #[test]
    fn a_tampered_token_does_not_verify() {
        let token = mint("sess-alice");
        let (random, signature) = token.split_once('.').unwrap();
        let tampered = format!("{random}x.{signature}");
        assert!(!verify_signature(&tampered, "sess-alice"));
    }
}
