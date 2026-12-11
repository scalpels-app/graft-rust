//! Graft lets a Laravel for Rust app serve some of a Laravel PHP app's routes,
//! jobs and commands while the PHP app ("Laravel Classic") serves the rest, in
//! the same process. The two share sessions, logins, cache and queues.
//!
//! Laravel for Rust already encrypts cookies the way Laravel Classic does, and
//! keeps the same session bookkeeping (`_token`, `_flash`, `_previous`,
//! `_old_input`, `url.intended`). This crate translates the parts whose formats
//! differ, on the framework's public extension points:
//!
//! - [`session::ClassicSessionStore`]: Laravel Classic's `sessions` table and
//!   payload (`session.serialization` set to `json`, `SESSION_ENCRYPT=false`).
//! - [`remember::remember_cookie`]: the remember-me cookie.
//! - [`cache::CacheStore`]: the `cache` and `cache_locks` tables, with values in
//!   PHP's `serialize()` format.
//! - [`queue::Queue`]: the `jobs` and `failed_jobs` tables, so Rust workers run
//!   jobs PHP dispatches.
//! - [`redis`]: the same, on Redis.
//!
//! [`boot`] starts it all from `main`, [`php`] serves the PHP app, and
//! [`Graft`] is the service provider that registers the drivers, the schedule
//! bridge and `graft:check`.
//!
//! It supports the `web` session guard backed by a `users` table with integer IDs.

mod boot;
pub mod cache;
mod check;
mod env;
mod keys;
mod lock;
pub mod php;
pub mod queue;
pub mod redis;
pub mod remember;
mod serialize;
pub mod session;

use std::path::PathBuf;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use boot::boot;
pub use check::Check;
pub use env::share_env;

/// The runtime the PHP app is told it runs inside (`GRAFT_RUNTIME`). scalpels/graft
/// acts only on `#[Ported]` code whose `to` names it.
pub const RUNTIME: &str = "rust";

/// The queue Rust's worker takes. scalpels/graft sends the PHP jobs marked
/// `#[Ported(to: 'rust')]` there (`GRAFT_QUEUE`), and Rust's own dispatches land there.
pub const QUEUE: &str = "rust";

/// The Laravel PHP app's directory: `GRAFT_PHP_APP`, or `.php-app` in the
/// working directory, where graft.sh puts the locked commit. [`boot`] points
/// `GRAFT_PHP_APP` at a `.php-app` next to the executable when there is one.
pub fn php_app() -> PathBuf {
    std::env::var_os("GRAFT_PHP_APP")
        .filter(|path| !path.is_empty())
        .map_or_else(|| ".php-app".into(), PathBuf::from)
}

/// Laravel Classic's default cache key prefix for an app named `name`:
/// `Str::slug(APP_NAME).'-cache-'`.
pub fn cache_prefix(name: &str) -> String {
    format!("{}-cache-", slug(name))
}

/// Laravel Classic's default Redis key prefix: `Str::slug(APP_NAME).'-database-'`.
pub fn redis_prefix(name: &str) -> String {
    format!("{}-database-", slug(name))
}

/// `Str::slug` for the ASCII names apps use: lowercase letters and digits,
/// with runs of anything else as one dash.
pub(crate) fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            out.push(c);
            dash = false;
        } else {
            dash = true;
        }
    }
    out
}

/// The service provider. Register it in `src/app.rs` with the jobs Rust took
/// over from PHP, which `graft:check` compares with PHP's `#[Ported]` jobs:
///
/// ```ignore
/// .with_providers(|providers| {
///     providers.add(graft::Graft::new().job::<ThankSigner>());
/// })
/// ```
///
/// It:
/// - registers the `database` and `redis` session, cache and queue drivers in
///   Laravel Classic's formats, so `SESSION_DRIVER`, `CACHE_STORE` and
///   `QUEUE_CONNECTION` pick the same storage for both apps;
/// - gives the cache Laravel Classic's key prefix, and the `database` and
///   `redis` queue connections the [`QUEUE`] queue;
/// - schedules the PHP app's own schedule (`artisan schedule:run`) every
///   minute, as the task "php schedule";
/// - adds the `artisan` and `graft:check` commands.
#[derive(Debug, Default, Clone)]
pub struct Graft {
    jobs: Vec<&'static str>,
}

impl Graft {
    pub fn new() -> Self {
        Self::default()
    }

    /// A job Rust runs in place of the PHP job class it's named after, such
    /// as `#[job(name = "App\\Jobs\\ThankSigner")]`.
    #[must_use]
    pub fn job<J: laravel::queue::Job>(mut self) -> Self {
        self.jobs.push(J::NAME);
        self
    }
}

impl ServiceProvider for Graft {
    fn config(&self, config: &mut Config, env: &Env) {
        if env.get::<String>("CACHE_PREFIX").is_none() {
            config.cache.prefix = cache_prefix(&config.app.name);
        }
        queue::configure(config);
        redis::configure(config, env);
    }

    fn register(&self, app: &mut Registrar) {
        app.sessions()
            .extend("database", |_app| async { session::ClassicSessionStore::new() });
        app.sessions()
            .extend("redis", |_app| async { redis::RedisSessionStore::new() });
        app.cache().extend("database", |_app, definition| async move {
            cache::CacheStore::new(&definition)
        });
        app.cache().extend("redis", |_app, definition| async move {
            redis::RedisCacheStore::new(&definition)
        });
        app.queue().extend(
            "database",
            |_app, definition| async move { queue::Queue::new(&definition) },
        );
        app.queue().extend("redis", |_app, definition| async move {
            redis::RedisQueue::new(&definition)
        });

        app.commands().add::<php::Artisan>();
        app.commands().add::<Check>();
        app.singleton({
            let jobs = self.jobs.clone();
            move |_| {
                let jobs = jobs.clone();
                async move { Ok(check::RustJobs(jobs)) }
            }
        });

        // The PHP app's own schedule (routes/console.php), run with the
        // embedded PHP. scalpels/graft skips the commands marked #[Ported]
        // to Rust, so they don't run twice.
        app.schedule()
            .command("artisan schedule:run")
            .every_minute()
            .name("php schedule");
    }
}
