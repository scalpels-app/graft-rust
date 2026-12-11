use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use laravel::config::Config;
use laravel::config::session::Driver;
use laravel::console::{Console, clap, command};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::Value;

use crate::lock::{LOCK_FILE, Lock};

/// The PHP job classes Rust runs, from [`Graft::job`](crate::Graft::job).
#[derive(Debug, Clone)]
pub(crate) struct RustJobs(pub(crate) Vec<&'static str>);

/// Check that the Rust app and the Laravel PHP app it serves agree.
///
/// Fails when they disagree in a way that would break production: settings
/// the two read differently, PHP code that changed after Rust took it over,
/// and routes, jobs or commands that one side ported and the other doesn't
/// know about. Run it in CI and as the first deploy command.
#[derive(clap::Parser)]
#[command(name = "graft:check")]
pub struct Check {
    /// Record the current #[Ported] PHP code in graft.lock, after porting any change to Rust.
    #[arg(long)]
    accept: bool,
}

/// What the embedded PHP reports about the PHP app (inspect.php).
#[derive(Debug, Deserialize)]
struct Inspection {
    php: String,
    #[serde(default)]
    missing_extensions: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    graft_installed: bool,
    #[serde(default)]
    ported: Vec<Ported>,
    #[serde(default)]
    commands: Vec<String>,
    /// The commands the PHP app defines itself, rather than Laravel or a package.
    #[serde(default)]
    app_commands: Option<Vec<String>>,
    #[serde(default)]
    routes: Vec<PhpRoute>,
    #[serde(default)]
    config: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct Ported {
    #[serde(default, deserialize_with = "one_or_many")]
    to: Vec<String>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    class: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    routes: Vec<String>,
    #[serde(default)]
    file: String,
    #[serde(default)]
    lines: Value,
    #[serde(default)]
    hash: String,
}

impl Ported {
    fn id(&self) -> String {
        match &self.method {
            Some(method) if !method.is_empty() => format!("{}::{method}", self.class),
            _ => self.class.clone(),
        }
    }

    fn place(&self) -> String {
        let lines = match &self.lines {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        format!("{}:{lines}", self.file)
    }
}

/// `to` was a string before scalpels/graft let #[Ported] name several apps.
fn one_or_many<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(s) => vec![s],
        Value::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    })
}

#[derive(Debug, Deserialize)]
struct PhpRoute {
    method: String,
    uri: String,
    #[serde(default)]
    action: String,
}

#[derive(Debug, Deserialize)]
struct RustRoute {
    methods: Vec<String>,
    uri: String,
    handler: String,
}

#[command]
impl Check {
    async fn handle(self, console: &mut Console, jobs: Inject<RustJobs>) -> laravel::Result<u8> {
        let php = inspect().await?;
        let lock_path = Path::new(LOCK_FILE);
        let mut lock = Lock::read(lock_path)?;
        let rust_routes = rust_routes().await?;

        if self.accept {
            lock.ported = php.ported.iter().map(|p| (p.id(), p.hash.clone())).collect();
            lock.write(lock_path)?;
            console.success(format!(
                "Recorded {} #[Ported] PHP pieces in {LOCK_FILE}.",
                php.ported.len()
            ));
        }

        let mut problems = Vec::new();
        check_config(&laravel::config(), &php, &mut problems);
        for (extension, by) in &php.missing_extensions {
            problems.push(format!(
                "The embedded PHP {} has no {extension} extension, which {} requires. Build php-embed with it.",
                php.php,
                by.join(", ")
            ));
        }
        let commands = rust_commands();
        check_ported(&php, &lock, &rust_routes, &jobs.0, &commands, &mut problems);

        if problems.is_empty() {
            console.success(format!(
                "The Rust app and the PHP app agree (PHP {}, {} pieces ported).",
                php.php,
                php.ported.len()
            ));
            return Ok(0);
        }
        for problem in &problems {
            console.error(problem);
        }
        Ok(1)
    }
}

fn check_config(config: &Config, php: &Inspection, problems: &mut Vec<String>) {
    let get = |key: &str| match php.config.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let mut same = |what: &str, key: &str, rust: String| {
        let value = get(key);
        if value != rust {
            problems.push(format!("{what} differs: PHP's {key} is {value:?}, Rust's is {rust:?}."));
        }
    };

    let driver = match &config.session.driver {
        Driver::File => "file".to_owned(),
        Driver::Database => "database".to_owned(),
        Driver::Redis => "redis".to_owned(),
        Driver::Cookie => "cookie".to_owned(),
        Driver::Memory => "memory".to_owned(),
        Driver::Custom(name) => name.clone(),
    };
    same("The session driver", "session.driver", driver.clone());
    same("The session cookie", "session.cookie", config.session.cookie.clone());
    let lifetime: Duration = config.session.lifetime.into();
    same(
        "The session lifetime",
        "session.lifetime",
        (lifetime.as_secs() / 60).to_string(),
    );
    if driver == "database" {
        same("The sessions table", "session.table", config.session.table.clone());
    }
    same("The cache store", "cache.default", config.cache.default.clone());
    same("The cache prefix", "cache.prefix", config.cache.prefix.clone());
    same("The queue connection", "queue.default", config.queue.default.clone());
    same(
        "The Redis key prefix",
        "database.redis.options.prefix",
        crate::redis::prefix(),
    );

    if get("app.key") != config.app.key.clone().unwrap_or_default() {
        problems.push("APP_KEY differs between the apps, so neither can read the other's cookies or sessions.".into());
    }
    if get("database.driver") == "sqlite" {
        problems.push("The PHP app uses SQLite. Two SQLite libraries in one process corrupt each other's files; use PostgreSQL or MySQL.".into());
    }
    let serialization = get("session.serialization");
    if !serialization.is_empty() && serialization != "json" {
        problems.push(format!(
            "PHP's session.serialization is {serialization:?}; Rust reads only \"json\" (Laravel's default)."
        ));
    }
}

fn check_ported(
    php: &Inspection,
    lock: &Lock,
    rust_routes: &[RustRoute],
    rust_jobs: &[&str],
    rust_commands: &BTreeSet<String>,
    problems: &mut Vec<String>,
) {
    if !php.ported.is_empty() && !php.graft_installed {
        problems.push(
            "The PHP app marks code #[Ported] but scalpels/graft isn't installed: composer require scalpels/graft."
                .into(),
        );
    }

    // PHP code changed after Rust took it over: the change would never run.
    let mut seen = BTreeSet::new();
    for p in &php.ported {
        let id = p.id();
        match lock.ported.get(&id) {
            None => problems.push(format!(
                "{id} ({}) is newly #[Ported]. Check the Rust port matches it, then run `app graft:check --accept`.",
                p.place()
            )),
            Some(hash) if *hash != p.hash => problems.push(format!(
                "{id} ({}) changed in PHP after it was ported, and Rust serves it in production. Port the change to Rust, then run `app graft:check --accept`.",
                p.place()
            )),
            Some(_) => {}
        }
        seen.insert(id);
    }
    for id in lock.ported.keys().filter(|id| !seen.contains(*id)) {
        problems.push(format!(
            "{id} is in graft.lock but no longer #[Ported] to Rust in PHP. If it was deleted or moved back to PHP, run `app graft:check --accept`."
        ));
    }

    // Jobs: Rust runs the PHP classes it claims, and PHP sends exactly those.
    let rust_jobs: BTreeSet<&str> = rust_jobs.iter().copied().filter(|name| name.contains('\\')).collect();
    let php_jobs: BTreeSet<&str> = php
        .ported
        .iter()
        .filter(|p| p.kind == "job")
        .map(|p| p.class.as_str())
        .collect();
    for class in php_jobs.difference(&rust_jobs) {
        problems.push(format!(
            "PHP sends {class} to Rust's queue (#[Ported]), but no Rust job is named {class:?} (#[job(name = ...)], registered with Graft::job)."
        ));
    }
    for class in rust_jobs.difference(&php_jobs) {
        problems.push(format!(
            "Rust runs {class}, but PHP still queues it for its own worker. Mark the class #[Ported(to: 'rust')]."
        ));
    }

    // Commands: a command both apps have runs twice on schedule unless PHP's is #[Ported].
    let php_ported: BTreeSet<&str> = php
        .ported
        .iter()
        .filter(|p| p.kind == "command")
        .filter_map(|p| p.name.as_deref())
        .collect();
    for name in &php_ported {
        if !rust_commands.contains(*name) {
            problems.push(format!(
                "PHP's {name} command is #[Ported], but Rust has no {name} command, so its schedule runs nowhere."
            ));
        }
    }
    // Laravel and Laravel for Rust both ship commands such as queue:work, and
    // both starter apps have inspire; only the PHP app's own namespaced
    // commands, like guestbook:stats, can run twice on schedule.
    let own = php.app_commands.as_ref().unwrap_or(&php.commands);
    for name in own.iter().filter(|name| name.contains(':')) {
        if rust_commands.contains(name) && !php_ported.contains(name.as_str()) {
            problems.push(format!(
                "Both apps have a {name} command. Mark PHP's #[Ported] so its schedule doesn't run it too."
            ));
        }
    }

    // Routes: Rust serves what PHP marks, and PHP marks what Rust serves.
    let served: BTreeSet<String> = rust_routes
        .iter()
        .flat_map(|route| {
            route
                .methods
                .iter()
                .map(move |method| format!("{method} {}", pattern(&route.uri)))
        })
        .collect();
    let mut marked = BTreeSet::new();
    for p in &php.ported {
        for route in &p.routes {
            let (method, uri) = route.split_once(' ').unwrap_or(("GET", route));
            let key = format!("{method} {}", pattern(uri));
            if !served.contains(&key) {
                problems.push(format!(
                    "{} is #[Ported] for {route}, but Rust has no {route} route, so PHP still serves it.",
                    p.id()
                ));
            }
            marked.insert(key);
        }
    }
    for route in &php.routes {
        let key = format!("{} {}", route.method, pattern(&route.uri));
        if served.contains(&key) && !marked.contains(&key) && route.uri != "/up" {
            problems.push(format!(
                "Rust serves {} {}, which PHP's {} also handles. Mark it #[Ported(to: 'rust')].",
                route.method, route.uri, route.action
            ));
        }
    }
}

/// A route URI with its parameters as `{}`, so `/posts/{post}` and
/// `/posts/{id}` compare equal.
fn pattern(uri: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in uri.chars() {
        match c {
            '{' => {
                if depth == 0 {
                    out.push_str("{}");
                }
                depth += 1;
            }
            '}' => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    format!("/{}", out.trim_matches('/'))
}

fn rust_commands() -> BTreeSet<String> {
    laravel::console::commands()
        .get_subcommands()
        .map(|command| command.get_name().to_owned())
        .collect()
}

/// Runs the embedded PHP (`boot` handles the hidden command) to read the PHP app.
async fn inspect() -> laravel::Result<Inspection> {
    let output = tokio::process::Command::new(std::env::current_exe()?)
        .arg(crate::boot::INSPECT_COMMAND)
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(laravel::Error::msg(format!(
            "can't read the PHP app at {}:\n{}{stdout}",
            crate::php_app().display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let mut php: Inspection = serde_json::from_str(last_line(&stdout))
        .map_err(|error| laravel::Error::msg(format!("can't read the PHP app: {error}\n{stdout}")))?;
    // A PHP app that a Go app also serves marks some code for Go only.
    php.ported.retain(|p| p.to.iter().any(|to| to == crate::RUNTIME));
    Ok(php)
}

/// The routes Rust itself serves, leaving out the ones it hands to PHP and
/// its health check.
async fn rust_routes() -> laravel::Result<Vec<RustRoute>> {
    let output = tokio::process::Command::new(std::env::current_exe()?)
        .args(["route:list", "--json"])
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let routes: Vec<RustRoute> = serde_json::from_str(last_line(&stdout))
        .map_err(|error| laravel::Error::msg(format!("can't list Rust's routes: {error}\n{stdout}")))?;
    Ok(routes
        .into_iter()
        // Handlers in a `php` module, such as graft::php::classic or a wrapper
        // in the app's routes/php.rs, hand the request to PHP.
        .filter(|route| !route.handler.contains("::php::") && !route.handler.contains("health"))
        .map(|mut route| {
            route.methods.retain(|method| method != "HEAD");
            route
        })
        .collect())
}

/// A command's JSON output, after any log lines before it.
fn last_line(output: &str) -> &str {
    output.trim().rsplit('\n').next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::pattern;

    #[test]
    fn route_parameters_compare_by_position() {
        assert_eq!(pattern("posts/{post}/comments/{comment?}"), "/posts/{}/comments/{}");
        assert_eq!(
            pattern("/posts/{id}/"),
            "/posts/{}/comments/{}".split("/comments").next().unwrap()
        );
        assert_eq!(pattern("/{*path}"), "/{}");
        assert_eq!(pattern("/"), "/");
    }
}
