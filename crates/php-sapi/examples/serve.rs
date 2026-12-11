//! A bare Axum server that serves a Laravel PHP app, with one route of its own.
//!
//!     cargo run --example serve -- ../app 127.0.0.1:8080 [workers]
//!     cargo run --example serve -- cli ../app/artisan about
//!
//! With workers, requests go to Laravel Octane's FrankenPHP worker script.
use std::net::SocketAddr;

use axum::Router;
use axum::extract::Request;
use axum::routing::get;
use php_sapi::{Config, Php, WorkerConfig};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("cli") {
        std::process::exit(php_sapi::cli(&args[0], &args[2..]));
    }
    serve(args)
}

#[tokio::main]
async fn serve(args: Vec<String>) -> std::io::Result<()> {
    tracing_subscriber::fmt::init();
    let base = std::path::PathBuf::from(args.get(1).cloned().unwrap_or_else(|| "../app".into())).canonicalize()?;
    let address = args.get(2).cloned().unwrap_or_else(|| "127.0.0.1:8080".into());
    let workers: usize = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(0);

    let mut config = Config::new(base.join("public"));
    if workers > 0 {
        config.worker = Some(WorkerConfig {
            script: base.join("vendor/laravel/octane/bin/frankenphp-worker.php"),
            threads: workers,
            env: vec![
                ("APP_BASE_PATH".into(), base.display().to_string()),
                ("APP_PUBLIC_PATH".into(), base.join("public").display().to_string()),
            ],
        });
    }
    let php = Php::start(config)?;
    let app = Router::new()
        .route("/rust", get(|| async { "Hello from Rust" }))
        .fallback(move |request: Request| async move { php.handle_worker(request).await });

    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!("listening on http://{address}");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await
}
