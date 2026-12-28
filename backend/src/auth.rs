use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use uuid::Uuid;

use crate::instagram::verify_webhook_token;

type HmacSha256 = Hmac<Sha256>;

/// Domain separation label used to derive the session-token signing key from `API_AUTH_TOKEN`.
pub const SESSION_SIGNING_DOMAIN: &[u8] = b"magician-session-signing-v1";
/// Session token lifetime: 30 days in seconds.
pub const SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;
const SESSION_TOKEN_VERSION: &str = "v1";

/// Issued server-signed session token metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedSessionToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

/// Derives a 32-byte HMAC signing key from `API_AUTH_TOKEN`:
/// `HMAC-SHA256(key = b"magician-session-signing-v1", message = api_auth_token)`.
/// Rotating `API_AUTH_TOKEN` produces a different signing key and invalidates all prior tokens.
pub fn derive_session_signing_key(api_auth_token: &str) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(SESSION_SIGNING_DOMAIN).expect("HMAC accepts any key length");
    mac.update(api_auth_token.as_bytes());
    mac.finalize().into_bytes().into()
}

/// Issues a server-signed HMAC-SHA256 session token (`v1.<exp_unix>.<nonce_hex>.<sig_hex>`)
/// valid for [`SESSION_TTL_SECS`] seconds from `now`.
pub fn issue_session_token(api_auth_token: &str, now: DateTime<Utc>) -> Option<IssuedSessionToken> {
    if api_auth_token.is_empty() {
        return None;
    }

    let exp_unix = now.timestamp().checked_add(SESSION_TTL_SECS)?;
    let expires_at = DateTime::<Utc>::from_timestamp(exp_unix, 0)?;
    let nonce_hex = Uuid::new_v4().as_simple().to_string();
    let token = sign_session_token_with_nonce(api_auth_token, exp_unix, &nonce_hex)?;

    Some(IssuedSessionToken { token, expires_at })
}

/// Signs a session token with an explicit expiration timestamp and nonce (useful for deterministic tests).
pub fn sign_session_token_with_nonce(
    api_auth_token: &str,
    exp_unix: i64,
    nonce_hex: &str,
) -> Option<String> {
    if api_auth_token.is_empty() || exp_unix <= 0 || !is_valid_nonce_hex(nonce_hex) {
        return None;
    }

    let signing_key = derive_session_signing_key(api_auth_token);
    let payload = format!("{SESSION_TOKEN_VERSION}.{exp_unix}.{nonce_hex}");

    let mut mac = HmacSha256::new_from_slice(&signing_key).expect("HMAC accepts 32-byte key");
    mac.update(payload.as_bytes());
    let sig_hex = hex::encode(mac.finalize().into_bytes());

    Some(format!("{payload}.{sig_hex}"))
}

/// Verifies a server-signed session token (`v1.<exp_unix>.<nonce_hex>.<sig_hex>`) in constant time
/// and checks that it has not expired at `now_unix`.
pub fn verify_session_token(api_auth_token: &str, token: &str, now_unix: i64) -> bool {
    if api_auth_token.is_empty() {
        return false;
    }

    let mut parts = token.split('.');
    let (Some(version), Some(exp_str), Some(nonce_hex), Some(sig_hex), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };

    if version != SESSION_TOKEN_VERSION {
        return false;
    }

    if exp_str.is_empty() || !exp_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(exp_unix) = exp_str.parse::<i64>() else {
        return false;
    };
    if exp_unix <= now_unix {
        return false;
    }

    if !is_valid_nonce_hex(nonce_hex) {
        return false;
    }

    if sig_hex.len() != 64 || !sig_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };
    if sig_bytes.len() != 32 {
        return false;
    }

    let signing_key = derive_session_signing_key(api_auth_token);
    let payload = format!("{version}.{exp_str}.{nonce_hex}");
    let Ok(mut mac) = HmacSha256::new_from_slice(&signing_key) else {
        return false;
    };
    mac.update(payload.as_bytes());
    mac.verify_slice(&sig_bytes).is_ok()
}

/// Verifies either a valid non-expired session token OR a direct `API_AUTH_TOKEN` in constant time.
pub fn verify_bearer_credentials(api_auth_token: &str, provided: &str, now_unix: i64) -> bool {
    if api_auth_token.is_empty() || provided.is_empty() {
        return false;
    }

    let direct_ok = verify_webhook_token(api_auth_token, provided);
    let session_ok = verify_session_token(api_auth_token, provided, now_unix);
    direct_ok || session_ok
}

fn is_valid_nonce_hex(nonce: &str) -> bool {
    nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}
