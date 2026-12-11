//! Laravel for Rust's `database` cache store, on Laravel Classic's `cache` and
//! `cache_locks` tables in Laravel Classic's format.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::cache::{Store, StoreDefinition};
use laravel::config::cache::StoreConfig;
use laravel::db::{self, Builder, col, values};
use serde_json::Value;

use crate::serialize::{serialize, unserialize};

/// How far ahead `Cache::forever` expires in Laravel Classic, which also caps
/// longer TTLs.
const FOREVER: Duration = Duration::from_secs(315_360_000);

/// A cache store over Laravel Classic's tables, so both apps read and write
/// the same entries: values are PHP-serialized, as `Cache::put` stores them,
/// and expirations are Unix seconds. [`Graft`](crate::Graft) gives Rust
/// Laravel Classic's key prefix, so the two name keys alike.
pub struct CacheStore {
    table: String,
    lock_table: String,
}

impl CacheStore {
    /// The store for a `database` store definition, with its tables
    /// (`DB_CACHE_TABLE`, `DB_CACHE_LOCK_TABLE`).
    pub fn new(definition: &StoreDefinition) -> laravel::Result<Self> {
        let (table, lock_table) = match definition.config() {
            StoreConfig::Database(store) => (store.table.clone(), store.lock_table.clone()),
            _ => ("cache".into(), "cache_locks".into()),
        };
        Ok(Self { table, lock_table })
    }

    fn values(&self) -> Builder {
        db::table(self.table.as_str())
    }

    fn locks(&self) -> Builder {
        db::table(self.lock_table.as_str())
    }

    fn live(&self, key: &str) -> Builder {
        self.values().filter(col("key").eq(key) & col("expiration").gt(now()))
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// When an entry stored now for `ttl` expires, rounded up to whole seconds.
pub(crate) fn expires_at(ttl: Duration) -> i64 {
    let ttl = ttl.min(FOREVER);
    now() + ttl.as_secs() as i64 + i64::from(ttl.subsec_nanos() > 0)
}

/// A Laravel for Rust value (JSON) in PHP's `serialize()` format, base64-encoded
/// when it holds a NUL byte, as Laravel Classic does on PostgreSQL.
pub(crate) fn encode(json: &str) -> laravel::Result<String> {
    let value: Value = serde_json::from_str(json)?;
    let php = serialize(&value);
    Ok(if php.contains('\0') { STANDARD.encode(php) } else { php })
}

/// A value Laravel Classic stored, as JSON.
pub(crate) fn decode(stored: &str) -> laravel::Result<String> {
    let php = if stored.contains([':', ';']) {
        stored.to_owned()
    } else {
        let raw = STANDARD
            .decode(stored)
            .map_err(|_| laravel::Error::msg("a cached value isn't serialized PHP"))?;
        String::from_utf8_lossy(&raw).into_owned()
    };
    let value = unserialize(&php).map_err(laravel::Error::msg)?;
    Ok(value.to_json().to_string())
}

/// Adds `by` to a cached integer (as JSON), which PHP may have stored as a
/// numeric string, as `Cache::increment` does.
pub(crate) fn add_to_integer(key: &str, json: &str, by: i64) -> laravel::Result<i64> {
    let current = match serde_json::from_str::<Value>(json) {
        Ok(Value::Number(n)) => n.as_i64(),
        Ok(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    current
        .ok_or_else(|| laravel::Error::msg(format!("the cached value of `{key}` isn't an integer")))?
        .checked_add(by)
        .ok_or_else(|| laravel::Error::msg(format!("incrementing `{key}` overflowed")))
}

fn same(a: &str, b: &str) -> bool {
    // PHP arrays decode with their keys in PHP's order, so compare values, not text.
    matches!((serde_json::from_str::<Value>(a), serde_json::from_str::<Value>(b)), (Ok(x), Ok(y)) if x == y)
}

impl Store for CacheStore {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        let value: Option<String> = self.live(key).value("value").await?;
        value.as_deref().map(decode).transpose()
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        let row = values! { key: key, value: encode(&value)?, expiration: expires_at(ttl) };
        self.values().upsert(row, ["key"], ["value", "expiration"]).await?;
        Ok(())
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        self.values()
            .filter(col("key").eq(key) & col("expiration").le(now()))
            .delete()
            .await?;
        let inserted = self
            .values()
            .insert_or_ignore(values! { key: key, value: encode(&value)?, expiration: expires_at(ttl) })
            .await?;
        Ok(inserted > 0)
    }

    /// Adds to an integer entry, which Laravel Classic stores as `i:N;` (or a
    /// numeric string), keeping its expiration, as `Cache::increment` does.
    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        let key = key.to_owned();
        let table = self.table.clone();
        db::transaction(async move |_| {
            let live = db::table(table.as_str()).filter(col("key").eq(&key) & col("expiration").gt(now()));
            let Some(stored) = live.clone().lock_for_update().value::<String>("value").await? else {
                return Ok(None);
            };
            let value = add_to_integer(&key, &decode(&stored)?, by)?;
            live.update(values! { value: format!("i:{value};") }).await?;
            Ok(Some(value))
        })
        .await
    }

    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        let existed = self.live(key).exists().await?;
        self.values().filter(col("key").eq(key)).delete().await?;
        Ok(existed)
    }

    /// Empties the cache table, as `Cache::flush` does on Laravel Classic's
    /// database store, for both apps.
    async fn flush(&self) -> laravel::Result<()> {
        self.values().delete().await?;
        Ok(())
    }

    async fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> laravel::Result<bool> {
        let Some(current) = current.map(str::to_owned) else {
            return self.add(key, new, ttl).await;
        };
        let (key, table, new) = (key.to_owned(), self.table.clone(), encode(&new)?);
        db::transaction(async move |_| {
            let live = db::table(table.as_str()).filter(col("key").eq(&key) & col("expiration").gt(now()));
            let Some(stored) = live.clone().lock_for_update().value::<String>("value").await? else {
                return Ok(false);
            };
            if !same(&decode(&stored)?, &current) {
                return Ok(false);
            }
            live.update(values! { value: new, expiration: expires_at(ttl) }).await?;
            Ok(true)
        })
        .await
    }

    async fn touch(&self, key: &str, ttl: Duration) -> laravel::Result<bool> {
        Ok(self.live(key).update(values! { expiration: expires_at(ttl) }).await? > 0)
    }

    async fn prune(&self) -> laravel::Result<bool> {
        self.values().filter(col("expiration").le(now())).delete().await?;
        self.locks().filter(col("expiration").le(now())).delete().await?;
        Ok(true)
    }

    /// Takes the lock the way Laravel Classic's `DatabaseLock` does, so a lock
    /// held by either app blocks the other.
    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let expiration = expires_at(ttl);
        let inserted = self
            .locks()
            .insert_or_ignore(values! { key: name, owner: owner, expiration: expiration })
            .await?;
        if inserted > 0 {
            return Ok(true);
        }
        let taken = self
            .locks()
            .filter(col("key").eq(name) & (col("owner").eq(owner) | col("expiration").le(now())))
            .update(values! { owner: owner, expiration: expiration })
            .await?;
        Ok(taken > 0)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> laravel::Result<bool> {
        Ok(self
            .locks()
            .filter(col("key").eq(name) & col("owner").eq(owner))
            .delete()
            .await?
            > 0)
    }

    async fn force_release_lock(&self, name: &str) -> laravel::Result<()> {
        self.locks().filter(col("key").eq(name)).delete().await?;
        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let refreshed = self
            .locks()
            .filter(col("key").eq(name) & col("owner").eq(owner) & col("expiration").gt(now()))
            .update(values! { expiration: expires_at(ttl) })
            .await?;
        Ok(refreshed > 0)
    }

    async fn lock_owner(&self, name: &str) -> laravel::Result<Option<String>> {
        self.locks()
            .filter(col("key").eq(name) & col("expiration").gt(now()))
            .value("owner")
            .await
    }
}
