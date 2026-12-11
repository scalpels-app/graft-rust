//! Laravel for Rust's sessions, kept in Laravel Classic's `sessions` table in
//! Laravel Classic's format.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::db::{self, col};
use laravel::session::{Identity, SessionStore, Write};
use serde_json::{Map, Value, json};

use crate::keys::{self, Keys, PASSWORD_HASH_KEY};

/// Laravel for Rust's session keys for the logged-in user.
const AUTH_KEY: &str = "_auth";

/// The `database` session driver, on Laravel Classic's table and payload.
/// It uses `SESSION_TABLE`, `sessions` by default.
pub struct ClassicSessionStore {
    table: String,
    keys: Keys,
    login_key: String,
}

impl ClassicSessionStore {
    pub fn new() -> laravel::Result<Self> {
        Ok(Self {
            table: std::env::var("SESSION_TABLE")
                .ok()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "sessions".into()),
            keys: Keys::from_config()?,
            login_key: format!("login_web_{}", keys::guard_hash()),
        })
    }

    /// Laravel Classic's attributes as Laravel for Rust's.
    pub(crate) async fn to_rust(&self, mut attributes: Map<String, Value>) -> laravel::Result<Map<String, Value>> {
        normalize_flash(&mut attributes);

        // {"bag": {"format": ":message", "messages": {...}}} -> {"bag": {...}}
        if let Some(Value::Object(bags)) = attributes.get_mut("errors") {
            for bag in bags.values_mut() {
                if let Some(messages) = bag.get_mut("messages").map(Value::take) {
                    *bag = messages;
                }
            }
        }

        let hash = attributes.remove(PASSWORD_HASH_KEY);
        if let Some(id) = attributes.remove(&self.login_key) {
            let password = match keys::user_id(&id) {
                Some(id) => keys::password_of(id).await?,
                None => None,
            };
            if let Some(password) = password {
                let fingerprint = match hash.as_ref().and_then(Value::as_str) {
                    None => Some(self.keys.rust_signature(&password)),
                    Some(hash) => self.keys.to_rust(&password, hash),
                };
                if let Some(fingerprint) = fingerprint {
                    attributes.insert(
                        AUTH_KEY.into(),
                        json!({ "web": { "id": id, "fingerprint": fingerprint } }),
                    );
                }
            }
        }

        Ok(attributes)
    }

    /// `to_rust` in reverse.
    pub(crate) async fn to_classic(&self, mut attributes: Map<String, Value>) -> laravel::Result<Map<String, Value>> {
        normalize_flash(&mut attributes);

        if let Some(Value::Object(bags)) = attributes.get_mut("errors") {
            for bag in bags.values_mut() {
                *bag = json!({ "format": ":message", "messages": bag.take() });
            }
        }

        let web = attributes
            .remove(AUTH_KEY)
            .and_then(|mut auth| auth.get_mut("web").map(Value::take));
        if let Some(web) = web
            && let Some(id) = web.get("id").filter(|id| !id.is_null())
        {
            attributes.insert(self.login_key.clone(), id.clone());
            let fingerprint = web.get("fingerprint").and_then(Value::as_str).unwrap_or_default();
            if let Some(id) = keys::user_id(id)
                && let Some(password) = keys::password_of(id).await?
                && let Some(hash) = self.keys.to_classic(&password, fingerprint)
            {
                attributes.insert(PASSWORD_HASH_KEY.into(), Value::String(hash));
            }
        }

        Ok(attributes)
    }
}

/// PHP's `array_diff` keeps indexes, so `json_encode` may write a flash list as
/// an object. Both apps expect `_flash` to hold `new` and `old` lists.
fn normalize_flash(attributes: &mut Map<String, Value>) {
    let flash = attributes.entry("_flash").or_insert_with(|| json!({}));
    if !flash.is_object() {
        *flash = json!({});
    }
    for which in ["new", "old"] {
        let list = match flash.get(which) {
            Some(Value::Array(list)) => list.clone(),
            Some(Value::Object(map)) => map.values().cloned().collect(),
            _ => Vec::new(),
        };
        flash[which] = Value::Array(list);
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn idle_since(lifetime: Duration) -> i64 {
    now() - lifetime.as_secs() as i64
}

fn not_json(id: &str) -> laravel::Error {
    laravel::Error::msg(format!(
        "session {id} isn't JSON: set session.serialization to json in Laravel Classic, and SESSION_ENCRYPT=false"
    ))
}

impl SessionStore for ClassicSessionStore {
    async fn read(&self, id: &str, lifetime: Duration) -> laravel::Result<Option<String>> {
        let payload = db::table(self.table.as_str())
            .select(["payload"])
            .filter(col("id").eq(id) & col("last_activity").ge(idle_since(lifetime)))
            .into_query()
            .scalar::<String>()
            .await?;
        let Some(payload) = payload else { return Ok(None) };

        // DatabaseSessionHandler stores base64_encode(json_encode($attributes)).
        let raw = STANDARD.decode(payload.trim()).map_err(|_| not_json(id))?;
        let attributes: Map<String, Value> = serde_json::from_slice(&raw).map_err(|_| not_json(id))?;
        let attributes = self.to_rust(attributes).await?;
        Ok(Some(serde_json::to_string(&attributes)?))
    }

    async fn write(
        &self,
        id: &str,
        payload: String,
        _lifetime: Duration,
        identity: &Identity,
        write: Write,
    ) -> laravel::Result<()> {
        let attributes: Map<String, Value> = serde_json::from_str(&payload).map_err(|_| not_json(id))?;
        let attributes = self.to_classic(attributes).await?;
        let payload = STANDARD.encode(serde_json::to_vec(&attributes)?);

        let row = db::values! {
            user_id: identity.user_id().and_then(keys::user_id),
            ip_address: identity.ip_address().map(|ip| ip.to_string()),
            user_agent: identity.user_agent(),
            payload: payload,
            last_activity: now(),
        };
        let sessions = db::table(self.table.as_str());
        match write {
            Write::Existing => sessions.filter(col("id").eq(id)).update(row).await?,
            Write::New => {
                let updates = ["user_id", "ip_address", "user_agent", "payload", "last_activity"];
                sessions.upsert(row.set("id", id), ["id"], updates).await?
            }
        };
        Ok(())
    }

    async fn destroy(&self, id: &str) -> laravel::Result<()> {
        db::table(self.table.as_str()).filter(col("id").eq(id)).delete().await?;
        Ok(())
    }

    async fn destroy_others(&self, user_id: &Value, except: &str) -> laravel::Result<()> {
        if let Some(user_id) = keys::user_id(user_id) {
            db::table(self.table.as_str())
                .filter(col("user_id").eq(user_id) & col("id").ne(except))
                .delete()
                .await?;
        }
        Ok(())
    }

    async fn collect_garbage(&self, lifetime: Duration) -> laravel::Result<()> {
        db::table(self.table.as_str())
            .filter(col("last_activity").lt(idle_since(lifetime)))
            .delete()
            .await?;
        Ok(())
    }
}
