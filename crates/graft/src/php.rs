//! The Laravel PHP app, served by [php-sapi](php_sapi) inside the Rust process.
//!
//! Register [`classic`] (and [`octane`] for routes that are safe under Laravel
//! Octane) on routes outside the `web` and `api` groups, so the PHP app gets
//! each request as the browser sent it and runs its own sessions, cookies and
//! CSRF protection.
//!
//! PHP starts on the first request it serves, so Rust commands that serve no
//! requests never start it. Its settings come from the environment:
//!
//! | Variable | Default |
//! | --- | --- |
//! | `GRAFT_PHP_APP` | `.php-app` (see [`php_app`](crate::php_app)) |
//! | `PHPRC` | `php.ini` next to the executable (see [`boot`](crate::boot)) |
//! | `PHP_THREADS` | two per core, for classic requests |
//! | `OCTANE_WORKERS` | `2`; `0` serves Octane routes in classic mode |

use std::path::Path;
use std::sync::OnceLock;

use axum::http::{HeaderValue, StatusCode};
use axum::response::IntoResponse;
/// The request and response types of [`classic`] and [`octane`], for handlers that wrap them.
pub use axum::{extract::Request, response::Response};
use laravel::console::{Console, clap, command};
use php_sapi::{Config, Php, ServerVars, WorkerConfig};

/// The header that says which side served a response: `php`, `php-octane`,
/// or `php-static` from here, and `rust` from the app's own routes.
pub const SERVED_BY: &str = "x-served-by";

/// Laravel Octane's FrankenPHP worker script, run from the PHP app's vendor
/// directory: the PHP app needs `laravel/octane` installed, but not Octane's
/// `public/frankenphp-worker.php` stub.
const OCTANE_WORKER: &str = "vendor/laravel/octane/bin/frankenphp-worker.php";

static PHP: OnceLock<Result<Php, String>> = OnceLock::new();

/// Serves a request with the PHP app in classic mode: a fresh Laravel boot
/// per request, as under php-fpm, so code that keeps state in statics or
/// singletons behaves as it always has.
pub async fn classic(request: Request) -> Response {
    serve(request, false).await
}

/// Serves a request with a Laravel Octane worker, which keeps the app booted
/// between requests: much faster, but only safe for code written for Octane.
/// Opt routes in one at a time; without workers it serves them in classic mode.
pub async fn octane(request: Request) -> Response {
    serve(request, true).await
}

async fn serve(mut request: Request, octane: bool) -> Response {
    let php = match PHP.get_or_init(start) {
        Ok(php) => php,
        Err(error) => {
            tracing::error!(target: "php", "PHP isn't running: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let served_by = if php.public_file(request.uri().path()).is_some() {
        "php-static"
    } else if octane && php.has_workers() {
        "php-octane"
    } else {
        "php"
    };
    let vars = visitor(&mut request);
    request.extensions_mut().insert(vars);
    let mut response = if octane {
        php.handle_worker(request).await
    } else {
        php.handle(request).await
    };
    response
        .headers_mut()
        .insert(SERVED_BY, HeaderValue::from_static(served_by));
    response
}

/// Tells PHP the visitor's scheme and address, so the PHP app needs no trusted
/// proxies, and removes the forwarded headers from PHP's copy of the request,
/// so a PHP app that trusts proxies itself doesn't apply them twice.
fn visitor(request: &mut Request) -> ServerVars {
    let headers = request.headers_mut();
    let mut vars = Vec::new();
    let first = |value: &str| value.split(',').next().unwrap_or_default().trim().to_owned();
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| first(proto).eq_ignore_ascii_case("https"))
    {
        vars.push(("HTTPS".into(), "on".into()));
    }
    if let Some(chain) = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        && let Some(ip) = chain.rsplit(',').next().map(str::trim).filter(|ip| !ip.is_empty())
    {
        vars.push(("REMOTE_ADDR".into(), ip.to_owned()));
    }
    for name in [
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-port",
        "x-forwarded-prefix",
        "x-forwarded-proto",
    ] {
        headers.remove(name);
    }
    ServerVars(vars)
}

fn start() -> Result<Php, String> {
    let base = crate::php_app();
    let base = base
        .canonicalize()
        .map_err(|error| format!("{}: {error}", base.display()))?;
    let mut config = Config::new(base.join("public"));
    if let Some(threads) = std::env::var("PHP_THREADS").ok().and_then(|n| n.parse().ok()) {
        config.threads = threads;
    }
    // The Rust app's own public files win over the PHP app's, like its routes.
    config.other_public_dirs.push("public".into());

    let workers = crate::boot::octane_workers();
    let worker = base.join(OCTANE_WORKER);
    if workers > 0 && worker.is_file() {
        config.worker = Some(WorkerConfig {
            script: worker,
            threads: workers,
            env: vec![
                ("APP_BASE_PATH".into(), path(&base)),
                ("APP_PUBLIC_PATH".into(), path(&base.join("public"))),
            ],
        });
    } else if workers > 0 {
        tracing::info!(target: "php", "laravel/octane isn't installed in the PHP app, so Octane routes run in classic mode");
    }

    let threads = config.threads;
    let php = Php::start(config).map_err(|error| format!("{}: {error}", base.display()))?;
    tracing::info!(target: "php", "serving {} with {threads} PHP threads and {} Octane workers", base.display(), if php.has_workers() { workers } else { 0 });
    Ok(php)
}

fn path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Run a Laravel PHP artisan command, as in `app artisan guestbook:thank`.
///
/// [`boot`](crate::boot) hands `app artisan …` to the embedded PHP before Laravel
/// for Rust starts, so this command exists for the scheduler, which runs each
/// scheduled command in a child process of the app, and so `app list` shows it.
#[derive(clap::Parser)]
#[command(name = "artisan")]
pub struct Artisan {
    /// The artisan command and its arguments.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[command]
impl Artisan {
    async fn handle(self, _console: &mut Console) -> laravel::Result<u8> {
        let program = std::env::current_exe()?;
        let status = tokio::process::Command::new(program)
            .arg("artisan")
            .args(&self.command)
            .status()
            .await?;
        Ok(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1))
    }
}
