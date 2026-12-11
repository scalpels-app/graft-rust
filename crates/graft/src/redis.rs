//! Laravel Classic's Redis stores. Every key starts with Laravel Classic's
//! Redis prefix (`REDIS_PREFIX`, by default `Str::slug(APP_NAME).'-database-'`),
//! and the stores use the connections Laravel Classic's `config/cache.php`,
//! `session.php` and `queue.php` name by default: `cache` for cached values,
//! `default` for sessions, locks and queues.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use laravel::cache::{Store, StoreDefinition};

use crate::cache::add_to_integer;
use laravel::config::redis::ConnectionConfig;
use laravel::config::{Config, Env};
use laravel::queue::{ConnectionDefinition, Driver, Failed, Reservation, ReservedJob};
use laravel::redis::{self, Connection};
use laravel::session::{Identity, SessionStore, Write};
use serde_json::{Map, Value};

use crate::env::var;
use crate::serialize::{Php, serialize, unserialize};
use crate::session::ClassicSessionStore;

/// Laravel Classic's Redis key prefix, which every Redis key both apps share starts with.
pub fn prefix() -> String {
    var("REDIS_PREFIX")
        .filter(|prefix| prefix != "null")
        .unwrap_or_else(|| crate::redis_prefix(&laravel::config().app.name))
}

/// Points Laravel for Rust's Redis connections at the server Laravel
/// Classic's `REDIS_HOST`, `REDIS_PORT`, `REDIS_USERNAME`, `REDIS_PASSWORD`
/// and `REDIS_SCHEME` describe, as Laravel Cloud sets them, when `REDIS_URL`
/// isn't set.
pub(crate) fn configure(config: &mut Config, env: &Env) {
    let get = |name: &str| env.get::<String>(name).filter(|v| !v.is_empty() && v != "null");
    if get("REDIS_URL").is_some() {
        return;
    }
    let Some(host) = get("REDIS_HOST") else { return };
    let scheme = if get("REDIS_SCHEME").as_deref() == Some("tls") {
        "rediss"
    } else {
        "redis"
    };
    let credentials = match get("REDIS_PASSWORD") {
        Some(password) => format!(
            "{}:{}@",
            encode(&get("REDIS_USERNAME").unwrap_or_default()),
            encode(&password)
        ),
        None => String::new(),
    };
    let url = format!(
        "{scheme}://{credentials}{host}:{}",
        get("REDIS_PORT").unwrap_or_else(|| "6379".into())
    );
    for connection in config.redis.connections.values_mut() {
        *connection = ConnectionConfig {
            database: connection.database,
            ..ConnectionConfig::new(url.clone())
        };
    }
}

/// Percent-encodes a URL's user or password.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// A TTL in whole seconds, at least one, as Laravel Classic's RedisStore writes it.
fn seconds(ttl: Duration) -> u64 {
    (ttl.as_secs() + u64::from(ttl.subsec_nanos() > 0)).max(1)
}

/// The strings PHP's `is_numeric` accepts, which RedisStore stores unserialized.
fn numeric(s: &str) -> bool {
    let t = s.trim();
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mantissa, exponent) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = (!whole.is_empty() || !fraction.is_empty())
        && digits(whole)
        && digits(fraction)
        && !(mantissa.contains('.') && whole.is_empty() && fraction.is_empty());
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    !t.is_empty() && mantissa_ok && exponent_ok
}

/// A Laravel for Rust value (JSON) as RedisStore stores it: numbers as they
/// are, so INCRBY works on them, and everything else PHP-serialized.
fn redis_encode(json: &str) -> laravel::Result<String> {
    let value: Value = serde_json::from_str(json)?;
    Ok(match &value {
        Value::Number(n) => n.to_string(),
        Value::String(s) if numeric(s) => s.clone(),
        _ => serialize(&value),
    })
}

/// A value RedisStore stored, as JSON. A bare number reads as a JSON number,
/// even when PHP stored a numeric string.
fn redis_decode(stored: &str) -> laravel::Result<String> {
    if numeric(stored) {
        let trimmed = stored.trim();
        if let Ok(i) = trimmed.parse::<i64>() {
            return Ok(i.to_string());
        }
        let f: f64 = trimmed
            .parse()
            .map_err(|_| laravel::Error::msg(format!("{stored:?} isn't a number")))?;
        return Ok(serde_json::to_string(&f)?);
    }
    Ok(unserialize(stored).map_err(laravel::Error::msg)?.to_json().to_string())
}

/// Sessions where Laravel Classic's `redis` session driver keeps them: as
/// cache entries on the session connection (`SESSION_CONNECTION`, or
/// `default`), keyed by the cache prefix and the session ID, holding the
/// serialized JSON of the session's attributes.
pub struct RedisSessionStore {
    translate: ClassicSessionStore,
}

impl RedisSessionStore {
    pub fn new() -> laravel::Result<Self> {
        Ok(Self {
            translate: ClassicSessionStore::new()?,
        })
    }

    fn connection() -> laravel::Result<Connection> {
        redis::connection(
            &var("SESSION_CONNECTION")
                .filter(|c| c != "null")
                .unwrap_or_else(|| "default".into()),
        )
    }

    fn key(id: &str) -> String {
        format!("{}{}{id}", prefix(), laravel::config().cache.prefix)
    }
}

impl SessionStore for RedisSessionStore {
    async fn read(&self, id: &str, _lifetime: Duration) -> laravel::Result<Option<String>> {
        let stored: Option<String> = Self::connection()?.command("GET").arg(Self::key(id)).await?;
        let Some(stored) = stored else { return Ok(None) };
        let Ok(Php::String(json)) = unserialize(&stored) else {
            return Err(laravel::Error::msg(format!("session {id} isn't a serialized string")));
        };
        let attributes: Map<String, Value> = serde_json::from_str(&json)?;
        Ok(Some(serde_json::to_string(&self.translate.to_rust(attributes).await?)?))
    }

    async fn write(
        &self,
        id: &str,
        payload: String,
        lifetime: Duration,
        _identity: &Identity,
        _write: Write,
    ) -> laravel::Result<()> {
        let attributes: Map<String, Value> = serde_json::from_str(&payload)?;
        let json = serde_json::to_string(&self.translate.to_classic(attributes).await?)?;
        let () = Self::connection()?
            .command("SET")
            .arg(Self::key(id))
            .arg(serialize(&Value::String(json)))
            .arg("EX")
            .arg(seconds(lifetime))
            .await?;
        Ok(())
    }

    async fn destroy(&self, id: &str) -> laravel::Result<()> {
        let _: i64 = Self::connection()?.command("DEL").arg(Self::key(id)).await?;
        Ok(())
    }

    /// Laravel Classic's Redis sessions have no index by user, so other
    /// devices stay logged in until their password hash check fails.
    async fn destroy_others(&self, _user_id: &Value, _except: &str) -> laravel::Result<()> {
        Ok(())
    }

    async fn collect_garbage(&self, _lifetime: Duration) -> laravel::Result<()> {
        Ok(())
    }
}

/// Laravel Classic's `redis` cache store: values on the store's connection
/// (`cache`) and locks on its lock connection (`default`).
pub struct RedisCacheStore {
    connection: String,
    lock_connection: String,
}

impl RedisCacheStore {
    pub fn new(definition: &StoreDefinition) -> laravel::Result<Self> {
        let (connection, lock_connection) = match definition.config() {
            laravel::config::cache::StoreConfig::Redis(store) => {
                (store.connection.clone(), store.lock_connection.clone())
            }
            _ => ("cache".into(), "default".into()),
        };
        Ok(Self {
            connection,
            lock_connection,
        })
    }

    fn values(&self) -> laravel::Result<Connection> {
        redis::connection(&self.connection)
    }

    fn locks(&self) -> laravel::Result<Connection> {
        redis::connection(&self.lock_connection)
    }
}

const INCREMENT_EXISTING: &str = r"
if redis.call('exists', KEYS[1]) == 1 then
    return redis.call('incrby', KEYS[1], ARGV[1])
end
return false";

const SWAP: &str = r"
if redis.call('get', KEYS[1]) == ARGV[1] then
    redis.call('set', KEYS[1], ARGV[2], 'EX', ARGV[3])
    return 1
end
return 0";

/// RedisLock's SET NX EX, extended for an owner that already holds the lock.
const ACQUIRE_LOCK: &str = r"
local owner = redis.call('get', KEYS[1])
if owner == false then
    redis.call('set', KEYS[1], ARGV[1], 'EX', ARGV[2])
    return 1
elseif owner == ARGV[1] then
    redis.call('expire', KEYS[1], ARGV[2])
    return 1
end
return 0";

/// Laravel Classic's `LuaScripts::releaseLock`.
const RELEASE_LOCK: &str = r#"
if redis.call("get",KEYS[1]) == ARGV[1] then
    return redis.call("del",KEYS[1])
else
    return 0
end"#;

const REFRESH_LOCK: &str = r"
if redis.call('get', KEYS[1]) == ARGV[1] then
    return redis.call('expire', KEYS[1], ARGV[2])
end
return 0";

impl Store for RedisCacheStore {
    async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
        let stored: Option<String> = self.values()?.command("GET").arg(format!("{}{key}", prefix())).await?;
        stored.as_deref().map(redis_decode).transpose()
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
        let () = self
            .values()?
            .command("SET")
            .arg(format!("{}{key}", prefix()))
            .arg(redis_encode(&value)?)
            .arg("EX")
            .arg(seconds(ttl))
            .await?;
        Ok(())
    }

    /// `Cache::add`'s SET NX.
    async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
        let set: Option<String> = self
            .values()?
            .command("SET")
            .arg(format!("{}{key}", prefix()))
            .arg(redis_encode(&value)?)
            .arg("EX")
            .arg(seconds(ttl))
            .arg("NX")
            .await?;
        Ok(set.is_some())
    }

    /// INCRBY, which `Cache::increment` runs, on a key that exists: Laravel
    /// for Rust's `increment` leaves a missing key missing.
    async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
        let key = format!("{}{key}", prefix());
        match self
            .values()?
            .eval::<Option<i64>>(INCREMENT_EXISTING)
            .key(&key)
            .arg(by)
            .await
        {
            Ok(value) => Ok(value),
            Err(error) if error.to_string().contains("not an integer") => {
                // Report it as Laravel for Rust does for any store.
                let current = self.get(&key[prefix().len()..]).await?.unwrap_or_default();
                add_to_integer(&key, &current, by).map(Some)
            }
            Err(error) => Err(error),
        }
    }

    async fn forget(&self, key: &str) -> laravel::Result<bool> {
        let removed: i64 = self.values()?.command("DEL").arg(format!("{}{key}", prefix())).await?;
        Ok(removed > 0)
    }

    /// FLUSHDB on the cache connection, as Laravel Classic's `Cache::flush`
    /// does, so keep the cache in a database of its own (`REDIS_CACHE_DB`, 1).
    async fn flush(&self) -> laravel::Result<()> {
        let () = self.values()?.command("FLUSHDB").await?;
        Ok(())
    }

    /// Compares decoded values, because PHP arrays decode with their keys in
    /// PHP's order, then swaps only if the stored text is still what was read.
    async fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> laravel::Result<bool> {
        let Some(current) = current else {
            return self.add(key, new, ttl).await;
        };
        let full = format!("{}{key}", prefix());
        let stored: Option<String> = self.values()?.command("GET").arg(&full).await?;
        let Some(stored) = stored else { return Ok(false) };
        let same =
            serde_json::from_str::<Value>(&redis_decode(&stored)?).ok() == serde_json::from_str::<Value>(current).ok();
        if !same {
            return Ok(false);
        }
        let swapped: i64 = self
            .values()?
            .eval(SWAP)
            .key(&full)
            .arg(stored)
            .arg(redis_encode(&new)?)
            .arg(seconds(ttl))
            .await?;
        Ok(swapped == 1)
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let n: i64 = self
            .locks()?
            .eval(ACQUIRE_LOCK)
            .key(format!("{}{name}", prefix()))
            .arg(owner)
            .arg(seconds(ttl))
            .await?;
        Ok(n == 1)
    }

    async fn release_lock(&self, name: &str, owner: &str) -> laravel::Result<bool> {
        let n: i64 = self
            .locks()?
            .eval(RELEASE_LOCK)
            .key(format!("{}{name}", prefix()))
            .arg(owner)
            .await?;
        Ok(n > 0)
    }

    async fn force_release_lock(&self, name: &str) -> laravel::Result<()> {
        let _: i64 = self.locks()?.command("DEL").arg(format!("{}{name}", prefix())).await?;
        Ok(())
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> laravel::Result<bool> {
        let n: i64 = self
            .locks()?
            .eval(REFRESH_LOCK)
            .key(format!("{}{name}", prefix()))
            .arg(owner)
            .arg(seconds(ttl))
            .await?;
        Ok(n == 1)
    }

    async fn lock_owner(&self, name: &str) -> laravel::Result<Option<String>> {
        self.locks()?.command("GET").arg(format!("{}{name}", prefix())).await
    }
}

// Laravel Classic's LuaScripts::push, ::pop, ::migrateExpiredJobs, ::release and ::clear.
const PUSH: &str = r"
redis.call('rpush', KEYS[1], ARGV[1])
redis.call('rpush', KEYS[2], 1)";

const POP: &str = r"
local job = redis.call('lpop', KEYS[1])
local reserved = false

if(job ~= false) then
    reserved = cjson.decode(job)
    reserved['attempts'] = reserved['attempts'] + 1
    reserved = cjson.encode(reserved)
    redis.call('zadd', KEYS[2], ARGV[1], reserved)
    redis.call('lpop', KEYS[3])
end

return {job, reserved}";

const MIGRATE: &str = r"
local val = redis.call('zrangebyscore', KEYS[1], '-inf', ARGV[1], 'limit', 0, ARGV[2])

if(next(val) ~= nil) then
    redis.call('zremrangebyrank', KEYS[1], 0, #val - 1)

    for i = 1, #val, 100 do
        redis.call('rpush', KEYS[2], unpack(val, i, math.min(i+99, #val)))
        for j = i, math.min(i+99, #val) do
            redis.call('rpush', KEYS[3], 1)
        end
    end
end

return val";

const RELEASE: &str = r"
if redis.call('zrem', KEYS[2], ARGV[1]) == 1 then
    redis.call('zadd', KEYS[1], ARGV[2], ARGV[1])
    return 1
end
return 0";

const RENEW: &str = r"
if redis.call('zscore', KEYS[1], ARGV[2]) then
    redis.call('zadd', KEYS[1], ARGV[1], ARGV[2])
    return 1
end
return 0";

const CLEAR: &str = r"
local size = redis.call('llen', KEYS[1]) + redis.call('zcard', KEYS[2]) + redis.call('zcard', KEYS[3])
redis.call('del', KEYS[1], KEYS[2], KEYS[3], KEYS[4])
return size";

/// Laravel Classic's `redis` queue: the list `queues:<name>` with the sorted
/// sets `queues:<name>:delayed` and `:reserved`, moved with Laravel Classic's
/// own Lua scripts, on the connection's Redis connection (`default`). A
/// reserved job stays reserved for `REDIS_QUEUE_RETRY_AFTER` seconds (90)
/// between renewals.
pub struct RedisQueue {
    redis: String,
    /// Laravel Classic's name for the connection, recorded with failed jobs.
    connection: String,
}

impl RedisQueue {
    pub fn new(definition: &ConnectionDefinition) -> laravel::Result<Self> {
        let redis = match definition.config() {
            laravel::config::queue::ConnectionConfig::Redis(queue) => queue.connection.clone(),
            _ => "default".into(),
        };
        Ok(Self {
            redis,
            connection: definition.name().to_owned(),
        })
    }

    fn client(&self) -> laravel::Result<Connection> {
        redis::connection(&self.redis)
    }
}

struct Keys {
    list: String,
    delayed: String,
    reserved: String,
    notify: String,
}

fn keys(queue: &str) -> Keys {
    let list = format!("{}queues:{queue}", prefix());
    Keys {
        delayed: format!("{list}:delayed"),
        reserved: format!("{list}:reserved"),
        notify: format!("{list}:notify"),
        list,
    }
}

fn retry_after() -> i64 {
    var("REDIS_QUEUE_RETRY_AFTER")
        .and_then(|n| n.parse().ok())
        .unwrap_or(90)
}

impl Driver for RedisQueue {
    type Job = RedisJob;

    /// Stores Laravel for Rust's payload with the `attempts` count Laravel
    /// Classic's pop script increments.
    async fn push(&self, queue: &str, payload: String, delay: Duration) -> laravel::Result<()> {
        let mut fields: Map<String, Value> = serde_json::from_str(&payload)?;
        fields.entry("attempts").or_insert(Value::from(0));
        let payload = serde_json::to_string(&fields)?;
        let keys = keys(queue);
        if delay > Duration::ZERO {
            let _: i64 = self
                .client()?
                .command("ZADD")
                .arg(&keys.delayed)
                .arg(now() + delay.as_secs() as i64)
                .arg(payload)
                .await?;
        } else {
            let () = self
                .client()?
                .eval(PUSH)
                .key(&keys.list)
                .key(&keys.notify)
                .arg(payload)
                .await?;
        }
        Ok(())
    }

    /// What Laravel Classic's `RedisQueue::pop` does: moves due delayed jobs
    /// and lapsed reservations back onto the queue, then pops the first job
    /// onto the reserved set.
    async fn reserve(&self, queues: &[String]) -> laravel::Result<Option<RedisJob>> {
        let client = self.client()?;
        for queue in queues {
            let keys = keys(queue);
            for from in [&keys.delayed, &keys.reserved] {
                let _: Vec<String> = client
                    .eval(MIGRATE)
                    .key(from)
                    .key(&keys.list)
                    .key(&keys.notify)
                    .arg(now())
                    .arg(-1)
                    .await?;
            }
            let (original, member): (Option<String>, Option<String>) = client
                .eval(POP)
                .key(&keys.list)
                .key(&keys.reserved)
                .key(&keys.notify)
                .arg(now() + retry_after())
                .await?;
            let (Some(original), Some(member)) = (original, member) else {
                continue;
            };
            let meta: Map<String, Value> = serde_json::from_str(&member).unwrap_or_default();
            let attempts = meta.get("attempts").and_then(Value::as_u64).unwrap_or(1);
            let created_at = meta.get("createdAt").and_then(Value::as_i64).unwrap_or_else(now);
            let (payload, uuid) = crate::queue::to_rust_payload(&original, created_at);
            return Ok(Some(RedisJob {
                client: client.clone(),
                queue: queue.clone(),
                connection: self.connection.clone(),
                keys,
                member,
                original,
                payload,
                uuid,
                attempts: u32::try_from(attempts).unwrap_or(u32::MAX),
            }));
        }
        Ok(None)
    }

    async fn clear(&self, queue: &str) -> laravel::Result<u64> {
        let keys = keys(queue);
        let size: i64 = self
            .client()?
            .eval(CLEAR)
            .key(&keys.list)
            .key(&keys.delayed)
            .key(&keys.reserved)
            .key(&keys.notify)
            .await?;
        Ok(u64::try_from(size).unwrap_or_default())
    }
}

pub struct RedisJob {
    client: Connection,
    queue: String,
    connection: String,
    keys: Keys,
    /// The job as the reserved set holds it.
    member: String,
    /// The job as it was pushed, which a failure keeps.
    original: String,
    payload: String,
    uuid: String,
    attempts: u32,
}

fn held(n: i64) -> Reservation {
    if n > 0 { Reservation::Held } else { Reservation::Lost }
}

impl ReservedJob for RedisJob {
    fn queue(&self) -> &str {
        &self.queue
    }

    fn payload(&self) -> &str {
        &self.payload
    }

    fn attempts(&self) -> u32 {
        self.attempts
    }

    async fn renew(&self) -> laravel::Result<Reservation> {
        let n: i64 = self
            .client
            .eval(RENEW)
            .key(&self.keys.reserved)
            .arg(now() + retry_after())
            .arg(&self.member)
            .await?;
        Ok(held(n))
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        let n: i64 = self
            .client
            .command("ZREM")
            .arg(&self.keys.reserved)
            .arg(&self.member)
            .await?;
        Ok(held(n))
    }

    async fn release(&self, delay: Duration) -> laravel::Result<Reservation> {
        let n: i64 = self
            .client
            .eval(RELEASE)
            .key(&self.keys.delayed)
            .key(&self.keys.reserved)
            .arg(&self.member)
            .arg(now() + delay.as_secs() as i64)
            .await?;
        Ok(held(n))
    }

    /// Moves the job to Laravel Classic's `failed_jobs`, with the payload it
    /// was pushed with, as `RedisJob`'s raw body.
    async fn fail(&self, error: &laravel::Error) -> laravel::Result<Failed> {
        let n: i64 = self
            .client
            .command("ZREM")
            .arg(&self.keys.reserved)
            .arg(&self.member)
            .await?;
        if n == 0 {
            return Ok(Failed::Lost);
        }
        crate::queue::record_failed(&self.connection, &self.queue, &self.uuid, &self.original, error).await?;
        Ok(Failed::Kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_stored_as_they_are() {
        assert_eq!(redis_encode("5").unwrap(), "5");
        assert_eq!(redis_encode("\"12\"").unwrap(), "12");
        assert_eq!(redis_encode("\"1e3\"").unwrap(), "1e3");
        assert_eq!(redis_encode("\"abc\"").unwrap(), "s:3:\"abc\";");
        assert_eq!(redis_encode("\".\"").unwrap(), "s:1:\".\";");
        assert_eq!(redis_decode("12").unwrap(), "12");
        assert_eq!(redis_decode("2.5").unwrap(), "2.5");
        assert_eq!(redis_decode("a:1:{s:1:\"a\";i:1;}").unwrap(), "{\"a\":1}");
    }
}
