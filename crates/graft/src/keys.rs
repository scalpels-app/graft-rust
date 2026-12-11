//! The two frameworks' signatures of a user's password hash, which each puts in
//! the session and the remember cookie so a password change logs out other
//! devices. Laravel Classic signs with the raw `APP_KEY` string, `base64:`
//! prefix included; Laravel for Rust signs with the decoded key bytes.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use laravel::db::{self, col};
use serde_json::Value;
use sha1::{Digest, Sha1};
use sha2::Sha256;

/// Laravel Classic's SessionGuard names its keys after its class:
/// `'login_web_'.sha1(SessionGuard::class)` and `'remember_web_'.sha1(...)`.
pub(crate) fn guard_hash() -> String {
    hex::encode(Sha1::digest(br"Illuminate\Auth\SessionGuard"))
}

pub(crate) const PASSWORD_HASH_KEY: &str = "password_hash_web";

#[derive(Clone)]
pub(crate) struct Keys {
    classic: Vec<u8>,
    rust: Vec<u8>,
}

impl Keys {
    /// The application's `APP_KEY`, from its configuration.
    pub(crate) fn from_config() -> laravel::Result<Self> {
        let key = laravel::config().app.key.clone().unwrap_or_default();
        if key.is_empty() {
            return Err(laravel::Error::msg("Graft needs APP_KEY, the same in both apps"));
        }
        let rust = match key.strip_prefix("base64:") {
            Some(encoded) => STANDARD
                .decode(encoded)
                .map_err(|_| laravel::Error::msg("APP_KEY isn't valid base64"))?,
            None => key.as_bytes().to_vec(),
        };
        Ok(Self {
            classic: key.into_bytes(),
            rust,
        })
    }

    /// Re-signs Laravel Classic's signature of `password` for Laravel for Rust.
    /// Returns `None` when it doesn't match the user's current password hash, so
    /// the session or cookie stops authenticating, as it would in Laravel Classic.
    pub(crate) fn to_rust(&self, password: &str, classic: &str) -> Option<String> {
        let valid = verify(&self.classic, password, classic) || password == classic;
        valid.then(|| sign(&self.rust, password))
    }

    /// `to_rust` in the other direction.
    pub(crate) fn to_classic(&self, password: &str, fingerprint: &str) -> Option<String> {
        verify(&self.rust, password, fingerprint).then(|| sign(&self.classic, password))
    }

    /// Laravel for Rust's signature, for a Laravel Classic session that logged
    /// in before it stored one (Laravel Classic trusts those).
    pub(crate) fn rust_signature(&self, password: &str) -> String {
        sign(&self.rust, password)
    }
}

fn mac(key: &[u8]) -> Hmac<Sha256> {
    Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length")
}

fn sign(key: &[u8], value: &str) -> String {
    let mut mac = mac(key);
    mac.update(value.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn verify(key: &[u8], value: &str, signature: &str) -> bool {
    let Ok(signature) = hex::decode(signature) else {
        return false;
    };
    let mut mac = mac(key);
    mac.update(value.as_bytes());
    mac.verify_slice(&signature).is_ok()
}

/// A user ID as the `users` table's integer key.
pub(crate) fn user_id(id: &Value) -> Option<i64> {
    match id {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// The password hash of user `id`, or `None` when there's no such user.
pub(crate) async fn password_of(id: i64) -> laravel::Result<Option<String>> {
    db::table("users")
        .select(["password"])
        .filter(col("id").eq(id))
        .into_query()
        .scalar::<String>()
        .await
}
