//! Laravel for Rust's `database` queue driver, on Laravel Classic's `jobs` and
//! `failed_jobs` tables, so Rust workers run jobs the PHP app dispatches.
//!
//! Laravel for Rust's worker sees each Laravel Classic job as a Rust job named
//! after the PHP class: a job declared `#[job(name = "App\\Jobs\\SendInvoice")]`
//! runs `App\Jobs\SendInvoice`'s jobs, with the PHP object's properties as its
//! fields. Jobs Rust dispatches are stored in Laravel for Rust's own payload
//! format in the same table. scalpels/graft sends the PHP jobs marked
//! `#[Ported(to: 'rust')]` to the `rust` queue, which only Rust's worker takes.

use std::time::Duration;

use laravel::config::Config;
use laravel::config::queue::ConnectionConfig;
use laravel::db::{self, Builder, Condition, Expr, col, values};
use laravel::queue::{ConnectionDefinition, Driver, Failed, LEASE, Reservation, ReservedJob};
use serde_json::{Map, Value, json};

use crate::cache::now;
use crate::serialize::{Php, unserialize};

/// Points the `database` and `redis` queue connections at the [`QUEUE`](crate::QUEUE)
/// queue, unless `DB_QUEUE` or `REDIS_QUEUE` names another.
pub(crate) fn configure(config: &mut Config) {
    for (name, connection) in &mut config.queue.connections {
        match connection {
            ConnectionConfig::Database(queue) if name == "database" && std::env::var_os("DB_QUEUE").is_none() => {
                queue.queue = crate::QUEUE.into();
            }
            ConnectionConfig::Redis(queue) if name == "redis" && std::env::var_os("REDIS_QUEUE").is_none() => {
                queue.queue = crate::QUEUE.into();
            }
            _ => {}
        }
    }
}

/// The table where failures go: Laravel Classic's `failed_jobs`, which
/// `php artisan queue:failed` lists and `queue:retry` pushes back.
pub(crate) fn failed_table() -> String {
    crate::env::var("DB_QUEUE_FAILED_TABLE").unwrap_or_else(|| "failed_jobs".into())
}

/// The queue driver.
pub struct Queue {
    table: String,
    /// Laravel Classic's name for the connection, recorded with failed jobs.
    connection: String,
}

impl Queue {
    pub fn new(definition: &ConnectionDefinition) -> laravel::Result<Self> {
        let table = match definition.config() {
            ConnectionConfig::Database(queue) => queue.table.clone(),
            _ => "jobs".into(),
        };
        Ok(Self {
            table,
            connection: definition.name().to_owned(),
        })
    }

    fn jobs(&self) -> Builder {
        db::table(self.table.as_str())
    }
}

/// Whether a worker can take a job now: due and unreserved, or its reservation lapsed.
fn available(now: i64) -> Condition {
    (col("reserved_at").is_null() & col("available_at").le(now)) | col("reserved_at").le(now - LEASE.as_secs() as i64)
}

impl Driver for Queue {
    type Job = Reserved;

    async fn push(&self, queue: &str, payload: String, delay: Duration) -> laravel::Result<()> {
        let now = now();
        self.jobs()
            .insert(values! {
                queue: queue,
                payload: payload,
                attempts: 0,
                available_at: now + delay.as_secs() as i64,
                created_at: now,
            })
            .await?;
        Ok(())
    }

    /// Claims the oldest available job, as Laravel Classic's `DatabaseQueue`
    /// does, by moving it to its next attempt, so a stale claim matches nothing.
    async fn reserve(&self, queues: &[String]) -> laravel::Result<Option<Reserved>> {
        for queue in queues {
            loop {
                let now = now();
                let candidates: Vec<(i64, i64)> = self
                    .jobs()
                    .select(["id", "attempts"])
                    .filter(col("queue").eq(queue.as_str()) & available(now))
                    .order_by("id")
                    .limit(5)
                    .get()
                    .await?;
                if candidates.is_empty() {
                    break;
                }
                for (id, attempts) in candidates {
                    let claimed = self
                        .jobs()
                        .filter(col("id").eq(id) & col("attempts").eq(attempts) & available(now))
                        .update(values! { attempts: col("attempts") + 1, reserved_at: now })
                        .await?;
                    if claimed == 0 {
                        continue;
                    }
                    let row: Option<(String, i64)> = self
                        .jobs()
                        .select(["payload", "created_at"])
                        .filter(col("id").eq(id))
                        .first()
                        .await?;
                    let Some((original, created_at)) = row else { continue };
                    let (payload, uuid) = to_rust_payload(&original, created_at);
                    return Ok(Some(Reserved {
                        jobs: self.jobs(),
                        id,
                        attempts: u32::try_from(attempts + 1).unwrap_or(u32::MAX),
                        queue: queue.clone(),
                        connection: self.connection.clone(),
                        original,
                        payload,
                        uuid,
                    }));
                }
            }
        }
        Ok(None)
    }

    async fn clear(&self, queue: &str) -> laravel::Result<u64> {
        self.jobs().filter(col("queue").eq(queue)).delete().await
    }
}

pub struct Reserved {
    jobs: Builder,
    id: i64,
    attempts: u32,
    queue: String,
    connection: String,
    /// The payload as stored, which a failure keeps.
    original: String,
    /// The payload as Laravel for Rust reads it.
    payload: String,
    uuid: String,
}

impl Reserved {
    fn reservation(&self) -> Builder {
        self.jobs
            .clone()
            .filter(col("id").eq(self.id) & col("attempts").eq(i64::from(self.attempts)))
    }
}

impl ReservedJob for Reserved {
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
        let renewed = self.reservation().update(values! { reserved_at: now() }).await?;
        Ok(if renewed > 0 {
            Reservation::Held
        } else {
            Reservation::Lost
        })
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        let deleted = self.reservation().delete().await?;
        Ok(if deleted > 0 {
            Reservation::Held
        } else {
            Reservation::Lost
        })
    }

    async fn release(&self, delay: Duration) -> laravel::Result<Reservation> {
        let released = self
            .reservation()
            .update(values! { reserved_at: None::<Expr>, available_at: now() + delay.as_secs() as i64 })
            .await?;
        Ok(if released > 0 {
            Reservation::Held
        } else {
            Reservation::Lost
        })
    }

    /// Moves the job to Laravel Classic's `failed_jobs` with its original
    /// payload, where `php artisan queue:failed` lists it.
    async fn fail(&self, error: &laravel::Error) -> laravel::Result<Failed> {
        if self.reservation().delete().await? == 0 {
            return Ok(Failed::Lost);
        }
        record_failed(&self.connection, &self.queue, &self.uuid, &self.original, error).await?;
        Ok(Failed::Kept)
    }
}

pub(crate) async fn record_failed(
    connection: &str,
    queue: &str,
    uuid: &str,
    payload: &str,
    error: &laravel::Error,
) -> laravel::Result<()> {
    db::table(failed_table().as_str())
        .insert(values! {
            uuid: uuid,
            connection: connection,
            queue: queue,
            payload: payload,
            exception: error.to_string(),
            failed_at: laravel::now(),
        })
        .await?;
    Ok(())
}

/// A stored payload as Laravel for Rust's worker reads it, and the job's UUID.
/// A Laravel Classic payload becomes a Rust payload named after its PHP class,
/// with the object's properties as its data; a Rust payload passes through. A
/// payload that can't be read becomes one whose job name is the error, so the
/// worker fails it into `failed_jobs` rather than retrying it forever.
pub(crate) fn to_rust_payload(raw: &str, created_at: i64) -> (String, String) {
    let Ok(stored) = serde_json::from_str::<Map<String, Value>>(raw) else {
        let uuid = laravel::str::uuid().to_string();
        return (failure(&uuid, "a queued job isn't JSON"), uuid);
    };
    if stored.get("version").and_then(Value::as_u64).is_some_and(|v| v > 0) {
        let id = stored.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
        return (raw.to_owned(), id);
    }
    let uuid = stored
        .get("uuid")
        .and_then(Value::as_str)
        .map_or_else(|| laravel::str::uuid().to_string(), str::to_owned);
    match classic_job(&stored) {
        Ok((name, data)) => {
            let payload = json!({ "version": 1, "id": uuid, "job": name, "data": data, "dispatched_at": created_at });
            (payload.to_string(), uuid)
        }
        Err(error) => (failure(&uuid, &error), uuid),
    }
}

fn classic_job(stored: &Map<String, Value>) -> Result<(String, Value), String> {
    let name = stored
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or("a PHP job")
        .to_owned();
    let mut command = stored
        .get("data")
        .and_then(|data| data.get("command"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{name} has no serialized command"))?
        .to_owned();
    if !command.starts_with("O:") {
        // ShouldBeEncrypted jobs store encrypt(serialize($job)).
        command =
            laravel::crypt::decrypt_string(&command).map_err(|error| format!("{name} can't be decrypted: {error}"))?;
        if let Ok(Php::String(inner)) = unserialize(&command) {
            command = inner;
        }
    }
    match unserialize(&command)? {
        object @ Php::Object(..) => Ok((name, object.to_json())),
        _ => Err(format!("{name} isn't a serialized object")),
    }
}

fn failure(uuid: &str, error: &str) -> String {
    json!({ "version": 1, "id": uuid, "job": error, "data": {}, "dispatched_at": now() }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_classic_payload_becomes_a_rust_payload() {
        let command = r#"O:20:"App\Jobs\ThankSigner":1:{s:5:"entry";O:45:"Illuminate\Contracts\Database\ModelIdentifier":2:{s:5:"class";s:16:"App\Models\Entry";s:2:"id";i:7;}}"#;
        let raw = json!({
            "uuid": "0193b9a6-0000-7000-8000-000000000001",
            "displayName": "App\\Jobs\\ThankSigner",
            "job": "Illuminate\\Queue\\CallQueuedHandler@call",
            "data": { "commandName": "App\\Jobs\\ThankSigner", "command": command },
        })
        .to_string();
        let (payload, uuid) = to_rust_payload(&raw, 1_765_000_000);
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(uuid, "0193b9a6-0000-7000-8000-000000000001");
        assert_eq!(payload["job"], "App\\Jobs\\ThankSigner");
        assert_eq!(payload["data"], json!({ "entry": 7 }));
        assert_eq!(payload["version"], 1);
        assert_eq!(payload["dispatched_at"], 1_765_000_000);
    }

    #[test]
    fn a_rust_payload_passes_through() {
        let raw = r#"{"version":1,"id":"abc","job":"x","data":{},"dispatched_at":1}"#;
        assert_eq!(to_rust_payload(raw, 5), (raw.to_owned(), "abc".to_owned()));
    }
}
