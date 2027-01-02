//! Encryption for secrets held at rest in SQLite.
//!
//! The only secret stored today is a user's GitHub OAuth access token, kept for
//! the life of their session so the dashboard can make API calls on their
//! behalf. In plaintext that makes `omnivore.db` a credential store: a backup, a
//! stray volume mount, or a `docker cp` yields working GitHub tokens for every
//! logged-in user. Reducing the default OAuth scope limits what those tokens can
//! do, but does not make them safe to leave lying around.
//!
//! ## Design
//!
//! ChaCha20-Poly1305 with a random 96-bit nonce per record, keyed by
//! `OMNIVORE_SECRET_KEY`. AEAD rather than a bare stream cipher so a tampered
//! ciphertext fails loudly instead of decrypting to garbage that then gets sent
//! to GitHub.
//!
//! Encryption is **opt-in**: without `OMNIVORE_SECRET_KEY` values are stored as
//! before. A self-hosted instance must keep working after an upgrade without the
//! operator having to do anything first, and silently generating a key would be
//! worse than not encrypting — a key that lives only in memory invalidates every
//! session on restart, and one written to disk beside the database protects
//! against nothing.
//!
//! Stored values are tagged so both forms can coexist: ciphertext is
//! `omnivore:v1:<base64(nonce||ciphertext)>`, anything else is plaintext. That
//! makes enabling encryption a no-downtime change (old rows keep working, new
//! ones are encrypted) and disabling it survivable.

use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sha2::{Digest, Sha256};

const PREFIX: &str = "omnivore:v1:";
/// Tag for unencrypted values that themselves start with a reserved `omnivore:`
/// prefix, preventing prefix-collision lockouts when `OMNIVORE_SECRET_KEY` is unset.
const PLAIN_PREFIX: &str = "omnivore:plain:";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

/// Errors that mean a secret could not be encrypted or recovered.
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("secret is encrypted but OMNIVORE_SECRET_KEY is not set")]
    MissingKey,
    #[error("stored secret is malformed")]
    Malformed,
    #[error("stored secret failed authentication — wrong key, or the data was tampered with")]
    Undecryptable,
    #[error("failed to encrypt secret")]
    EncryptionFailed,
}

/// Wipe sensitive byte buffers from stack memory so key material does not linger.
fn volatile_zero(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, uniquely borrowed mutable byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// RAII wrapper around a 32-byte ChaCha20-Poly1305 key that wipes key bytes
/// from memory when dropped.
struct ZeroizingKey(Key);

impl Drop for ZeroizingKey {
    fn drop(&mut self) {
        volatile_zero(self.0.as_mut_slice());
    }
}

/// Is encryption configured?
pub fn is_enabled() -> bool {
    key_material().is_some()
}

fn key_material() -> Option<ZeroizingKey> {
    let mut raw = std::env::var("OMNIVORE_SECRET_KEY").ok()?;
    let key = derive_key(&raw);
    // SAFETY: zeroing the UTF-8 buffer with ASCII NUL bytes keeps it valid UTF-8.
    unsafe { volatile_zero(raw.as_bytes_mut()) };
    key
}

/// Optional fallback keys for zero-downtime key rotation via
/// `OMNIVORE_SECRET_KEY_PREVIOUS` (comma-separated; use comma-free keys such
/// as `openssl rand -hex 32`).
fn previous_key_materials() -> Vec<ZeroizingKey> {
    let Ok(mut raw) = std::env::var("OMNIVORE_SECRET_KEY_PREVIOUS") else {
        return Vec::new();
    };
    let keys = parse_previous_keys(&raw);
    // SAFETY: zeroing with NUL bytes keeps the buffer valid UTF-8.
    unsafe { volatile_zero(raw.as_bytes_mut()) };
    keys
}

fn parse_previous_keys(raw: &str) -> Vec<ZeroizingKey> {
    raw.split(',').filter_map(derive_key).collect()
}

/// Turn a configured high-entropy key (or passphrase) into a 32-byte key;
/// returns `None` when blank.
///
/// Operators should supply a high-entropy random value (e.g., `openssl rand -hex 32`).
fn derive_key(raw: &str) -> Option<ZeroizingKey> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"omnivore-secret-key-v1");
    hasher.update(raw.as_bytes());
    let mut digest: [u8; 32] = hasher.finalize().into();
    let key = ZeroizingKey(Key::from(digest));
    volatile_zero(&mut digest);
    Some(key)
}

/// Encrypt a secret for storage.
///
/// Returns the value unchanged when encryption is not configured (escaping any
/// reserved `omnivore:` prefix so decryption stays unambiguous). Fails closed
/// with [`CryptoError::EncryptionFailed`] if encryption is configured and fails.
pub fn encrypt(plaintext: &str) -> Result<String, CryptoError> {
    let key = key_material();
    encrypt_with(key.as_ref(), plaintext)
}

/// [`encrypt`] with an explicit key, so tests need not touch process env.
fn encrypt_with(key: Option<&ZeroizingKey>, plaintext: &str) -> Result<String, CryptoError> {
    let Some(key) = key else {
        if plaintext.starts_with(PREFIX) || plaintext.starts_with(PLAIN_PREFIX) {
            return Ok(format!("{PLAIN_PREFIX}{plaintext}"));
        }
        return Ok(plaintext.to_string());
    };

    let cipher = ChaCha20Poly1305::new(&key.0);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce_bytes).map_err(|_| {
        tracing::error!("System RNG unavailable — refusing to store secret unencrypted");
        CryptoError::EncryptionFailed
    })?;
    let nonce = Nonce::from(nonce_bytes);

    let ciphertext = cipher.encrypt(&nonce, plaintext.as_bytes()).map_err(|_| {
        tracing::error!("Failed to encrypt secret — refusing to store unencrypted");
        CryptoError::EncryptionFailed
    })?;

    let mut payload = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    payload.extend_from_slice(&nonce_bytes);
    payload.extend_from_slice(&ciphertext);
    Ok(format!(
        "{PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(payload)
    ))
}

/// Decrypt a stored secret.
///
/// Untagged values and `omnivore:plain:`-escaped values are returned as-is,
/// allowing rows written before encryption was enabled to keep working.
/// Supports zero-downtime key rotation by trying `OMNIVORE_SECRET_KEY` first
/// and falling back to comma-separated keys in `OMNIVORE_SECRET_KEY_PREVIOUS`.
pub fn decrypt(stored: &str) -> Result<String, CryptoError> {
    let primary = key_material();
    let previous = previous_key_materials();
    decrypt_with_keys(primary.as_ref(), &previous, stored)
}

/// [`decrypt`] with explicit primary and optional previous keys for testing.
fn decrypt_with_keys(
    primary: Option<&ZeroizingKey>,
    previous: &[ZeroizingKey],
    stored: &str,
) -> Result<String, CryptoError> {
    if let Some(plain) = stored.strip_prefix(PLAIN_PREFIX) {
        return Ok(plain.to_string());
    }

    let Some(encoded) = stored.strip_prefix(PREFIX) else {
        return Ok(stored.to_string());
    };

    if primary.is_none() && previous.is_empty() {
        return Err(CryptoError::MissingKey);
    }

    let payload = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| CryptoError::Malformed)?;
    if payload.len() < NONCE_LEN + TAG_LEN {
        return Err(CryptoError::Malformed);
    }

    let (nonce_bytes, ciphertext) = payload.split_at(NONCE_LEN);
    let nonce_arr: [u8; NONCE_LEN] = nonce_bytes.try_into().map_err(|_| CryptoError::Malformed)?;
    let nonce = Nonce::from(nonce_arr);

    for key in primary.into_iter().chain(previous.iter()) {
        let cipher = ChaCha20Poly1305::new(&key.0);
        if let Ok(plaintext) = cipher.decrypt(&nonce, ciphertext) {
            return String::from_utf8(plaintext).map_err(|_| CryptoError::Malformed);
        }
    }

    Err(CryptoError::Undecryptable)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keys are passed in rather than set in the environment: process env is
    // shared by every test in the binary, and a lock only orders the tests
    // that remember to take it.
    fn key(passphrase: &str) -> Option<ZeroizingKey> {
        derive_key(passphrase)
    }

    fn decrypt_with(k: Option<&ZeroizingKey>, stored: &str) -> Result<String, CryptoError> {
        decrypt_with_keys(k, &[], stored)
    }

    #[test]
    fn round_trips_with_a_key() {
        let k = key("correct horse battery staple");
        let stored = encrypt_with(k.as_ref(), "ghp_secret").unwrap();
        assert!(stored.starts_with(PREFIX), "should be tagged: {stored}");
        assert!(!stored.contains("ghp_secret"), "plaintext must not survive");
        assert_eq!(decrypt_with(k.as_ref(), &stored).unwrap(), "ghp_secret");
    }

    #[test]
    fn is_a_no_op_without_a_key() {
        assert_eq!(encrypt_with(None, "ghp_secret").unwrap(), "ghp_secret");
        assert_eq!(decrypt_with(None, "ghp_secret").unwrap(), "ghp_secret");
        assert!(
            key("   ").is_none(),
            "a blank passphrase means no encryption"
        );
    }

    #[test]
    fn plaintext_with_reserved_prefix_does_not_collide_without_key() {
        for raw in [
            "omnivore:v1:user-chosen-hmac-secret",
            "omnivore:plain:nested-secret",
        ] {
            let stored = encrypt_with(None, raw).unwrap();
            assert!(stored.starts_with(PLAIN_PREFIX));
            // Must round-trip both without a key and after enabling a key later.
            assert_eq!(decrypt_with(None, &stored).unwrap(), raw);
            assert_eq!(decrypt_with(key("new-key").as_ref(), &stored).unwrap(), raw);
        }
    }

    #[test]
    fn rotates_keys_using_previous_keys_fallback() {
        let old = key("old-secret-key-material").unwrap();
        let new = key("new-secret-key-material").unwrap();
        let stored = encrypt_with(Some(&old), "whsec_rotated").unwrap();

        // Fails with new key alone
        assert!(matches!(
            decrypt_with_keys(Some(&new), &[], &stored),
            Err(CryptoError::Undecryptable)
        ));
        // Succeeds when old key is provided in previous keys
        let previous = parse_previous_keys("unrelated, old-secret-key-material , ");
        assert_eq!(
            decrypt_with_keys(Some(&new), &previous, &stored).unwrap(),
            "whsec_rotated"
        );
    }

    #[test]
    fn plaintext_rows_still_decrypt_after_enabling_encryption() {
        // The upgrade path: rows written before a key was configured must keep
        // working, or enabling encryption logs every existing user out.
        assert_eq!(
            decrypt_with(key("k").as_ref(), "ghp_written_before_encryption").unwrap(),
            "ghp_written_before_encryption"
        );
    }

    #[test]
    fn encrypted_rows_fail_loudly_if_the_key_goes_away() {
        let stored = encrypt_with(key("k").as_ref(), "ghp_secret").unwrap();
        assert!(matches!(
            decrypt_with(None, &stored),
            Err(CryptoError::MissingKey)
        ));
    }

    #[test]
    fn wrong_key_is_rejected_rather_than_returning_garbage() {
        let stored = encrypt_with(key("right").as_ref(), "ghp_secret").unwrap();
        assert!(matches!(
            decrypt_with(key("wrong").as_ref(), &stored),
            Err(CryptoError::Undecryptable)
        ));
    }

    #[test]
    fn tampering_is_detected() {
        let stored = encrypt_with(key("k").as_ref(), "ghp_secret").unwrap();
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(stored.strip_prefix(PREFIX).unwrap())
            .unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let tampered = format!(
            "{PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        assert!(matches!(
            decrypt_with(key("k").as_ref(), &tampered),
            Err(CryptoError::Undecryptable)
        ));
    }

    #[test]
    fn nonce_is_per_record() {
        let k = key("k");
        assert_ne!(
            encrypt_with(k.as_ref(), "same").unwrap(),
            encrypt_with(k.as_ref(), "same").unwrap(),
            "identical plaintexts must not produce identical ciphertexts"
        );
    }

    #[test]
    fn handles_empty_unicode_and_malformed_payloads() {
        let k = key("unicode-key-🔑");
        let enc_empty = encrypt_with(k.as_ref(), "").unwrap();
        assert_eq!(decrypt_with(k.as_ref(), &enc_empty).unwrap(), "");

        let unicode = "tok_🚀_日本語_éàü";
        let enc_uni = encrypt_with(k.as_ref(), unicode).unwrap();
        assert_eq!(decrypt_with(k.as_ref(), &enc_uni).unwrap(), unicode);

        assert!(matches!(
            decrypt_with(k.as_ref(), "omnivore:v1:!!!not-base64!!!"),
            Err(CryptoError::Malformed)
        ));
        // Payloads shorter than NONCE_LEN + TAG_LEN (28 bytes) must be Malformed.
        for len in [0usize, 12, 20, 27] {
            let short = format!(
                "{PREFIX}{}",
                base64::engine::general_purpose::STANDARD.encode(vec![0u8; len])
            );
            assert!(
                matches!(
                    decrypt_with(k.as_ref(), &short),
                    Err(CryptoError::Malformed)
                ),
                "expected Malformed for {len}-byte payload"
            );
        }
    }
}
