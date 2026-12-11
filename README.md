# Graft for Rust

A [Laravel for Rust](https://github.com/laravel/rust-framework) app that serves a few routes, a job and a command of a separate Laravel PHP app, [graft-demo-php](https://github.com/scalpels-app/graft-demo-php), and hands it everything else, in one process. Visitors share one session and one login across both. Copy it to graft your own app: point `graft.lock` at your PHP repo and replace the handlers.

It is the Rust twin of [graft-go](https://github.com/scalpels-app/graft-go) and [graft-demo-go](https://github.com/scalpels-app/graft-demo-go), and serves the same PHP app.

Every response has an `X-Served-By` header: `rust`, `php`, `php-octane` (an Octane route) or `php-static`.

| Directory | What it is |
| --- | --- |
| `crates/php-sapi` | FrankenPHP for Rust: embeds PHP through its SAPI, built on [ext-php-rs](https://github.com/extphprs/ext-php-rs). Classic per-request mode, worker mode that runs Laravel Octane's `frankenphp-worker.php` unchanged, and an in-process PHP CLI |
| `crates/graft` | The compatibility layer: sessions, remember-me, cache, queues and Redis in Laravel PHP's formats, the schedule bridge, and `graft:check`. It uses only the framework's public extension points; `laravel-rust` is unmodified |
| `src/`, `tests/` | The demo app, from the `laravel/rust` v0.2.0 skeleton, with `laravel-rust` 0.2 from crates.io |
| `.php-app/` | The PHP app at the commit `graft.lock` pins (gitignored) |

## The PHP app is pinned in graft.lock

```toml
repository = "https://github.com/scalpels-app/graft-demo-php"
branch     = "main"
commit     = "…"
```

`build.sh` checks that commit out in `.php-app`, where people and agents can read it next to the Rust code. Because the PHP commit is part of a Rust commit, a rollback rolls back both apps.

- `./graft.sh update` locks the PHP branch's head; `./graft.sh update <ref>` a branch, tag or commit.
- `./graft.sh use ../shop` serves a local working copy instead, to try unmerged PHP work.
- The PHP repo's Graft workflow moves the lock on every push to its `main`.

## What Rust serves

| Piece | Rust | PHP original, marked `#[Ported(to: ['go', 'rust'])]` |
| --- | --- | --- |
| `POST /guestbook`, `POST /login` | `src/routes/web.rs`, `src/http/handlers/` | `GuestbookController@store`, `LoginController@store` |
| `/rust/guestbook`, `/rust/account` | Rust pages reading the same session, cache and data | none |
| `guestbook:stats` | `src/console/guestbook_stats.rs` | `GuestbookStats` |
| `App\Jobs\ThankSigner` | `src/jobs/thank_signer.rs` | `ThankSigner` |
| Schedule | `src/console/mod.rs` runs Rust's tasks; `graft::Graft` adds PHP's `schedule:run`, which skips ported commands | `routes/console.php`, unchanged |
| Octane | `GET /guestbook` and `GET /runtime` opted in, in `src/routes/php.rs` | needs only `laravel/octane` installed |

Wiring it into an app takes three lines: `graft::boot()` first in `main`, `graft::Graft::new().job::<ThankSigner>()` as a service provider, and `graft::remember::remember_cookie` prepended to the web middleware. `src/routes/php.rs` sends every route Rust doesn't claim to `graft::php::classic` or `graft::php::octane`.

To take over another piece: write it in Rust, mark the PHP code `#[Ported(to: 'rust')]` in the PHP repo, and run `./app graft:check --accept` once the port matches.

## graft:check stops a release when the apps disagree

`./app graft:check` runs in CI and as the first deploy command. It fails when:

- a `#[Ported]` method or class changed in PHP since it was ported to Rust (the change would never run);
- Rust serves a route, job or command that PHP doesn't mark `#[Ported(to: 'rust')]`, or the reverse;
- the apps read settings differently: `APP_KEY`, session driver, cookie, lifetime and serialization, cache store and prefix, queue connection, Redis prefix, or SQLite;
- the PHP app's packages need an extension the embedded PHP lacks.

`--accept` records the current `#[Ported]` code in `graft.lock`. Code ported only to Go is ignored.

## Environment

`graft::boot` loads `.env`, then gives both apps Laravel PHP's defaults: database sessions, cache and queues, the `<app-slug>-session` cookie, `DATABASE_URL` as PHP's `DB_URL` with `DB_CONNECTION=pgsql`, and `REDIS_CLIENT=predis` (set `REDIS_CLIENT=phpredis` to use the phpredis extension php-embed includes). It tells PHP `GRAFT_RUNTIME=rust` and `GRAFT_QUEUE=rust`. Variables you set win.

| Variable | Default |
| --- | --- |
| `GRAFT_PHP_APP` | `.php-app` next to the binary, or in the working directory |
| `PHPRC` | `php.ini` next to the binary |
| `PHP_THREADS` | two per core, for classic requests |
| `OCTANE_WORKERS` | `2`; `0` serves Octane routes in classic mode |

The PHP app owns the schema: run `./app artisan migrate`. Rust's tests build their databases from `database/schema/pgsql-schema.sql`, a dump of it (`./app schema:dump --without-migration-data`).

## Deploy to Laravel Cloud

Deploys go through CI, so `graft:check` runs before every release, including ones a PHP push starts.

| Setting | Value |
| --- | --- |
| Build command | `./cloud-build.sh` |
| Start command | `./app` |
| Deploy command | `./app graft:check && ./app artisan migrate --force` |
| Push to deploy | Off; turn on the deploy hook and store it as the `LARAVEL_CLOUD_DEPLOY_HOOK` secret in this repo |
| Resources | a Postgres or MySQL database, and a Valkey cache |
| Background processes | `./app queue:work` (Rust's jobs) and `./app artisan queue:work` (PHP's) |
| Scheduler | On |
| Variables | `SESSION_DRIVER=redis`, `QUEUE_CONNECTION=redis`, `CACHE_STORE=redis`, `REDIS_CACHE_DB=0` |

## Run it locally

You need Rust 1.99 or later, PostgreSQL, optionally Redis, and a php-embed build for your machine. Releases are Linux arm64 only; elsewhere build one with php-embed's `build.sh`.

```sh
PHP_EMBED_ARCHIVE=/path/to/php-embed-8.5.13-linux-x86_64.tar.gz ./build.sh
(cd .php-app && ../.php/bin/php ../.php/composer.phar install && cp .env.example .env)
cp .env.example .env      # same APP_KEY and database as .php-app/.env
./app artisan migrate --seed
PORT=8000 ./run.sh        # web server
./queue.sh                # Rust queue worker
./schedule.sh             # scheduler, Rust and PHP tasks
./build.sh test           # Rust tests
```
