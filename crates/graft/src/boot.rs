use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::env::{set_default, var};

/// The hidden command line that prints the PHP app's config, routes and
/// `#[Ported]` code as JSON for `graft:check`.
pub(crate) const INSPECT_COMMAND: &str = "__graft-inspect";

const INSPECT_SCRIPT: &str = include_str!("inspect.php");

/// Readies the process for the Laravel PHP app. Call it first thing in `main`:
///
/// ```ignore
/// fn main() -> ExitCode {
///     if let Some(code) = graft::boot() {
///         return code;
///     }
///     app::configure().run()
/// }
/// ```
///
/// It:
/// - shares the host's settings with PHP ([`share_env`](crate::share_env));
/// - finds `php.ini` (`PHPRC`) and the PHP app (`GRAFT_PHP_APP`, `.php-app`)
///   next to the executable when they aren't set, as a deployed binary has them;
/// - tells the PHP app it runs inside Rust (`GRAFT_RUNTIME=rust`, and
///   `GRAFT_QUEUE`, the queue Rust's worker takes), so scalpels/graft hands
///   ported jobs and scheduled commands to Rust;
/// - runs `app artisan <command>` with the embedded PHP and returns its exit
///   status, so this binary is the only CLI the app needs.
///
/// It returns `None` when the app should start as usual. PHP itself starts on
/// the first request it serves.
pub fn boot() -> Option<ExitCode> {
    crate::share_env();
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        for (name, file) in [("PHPRC", "php.ini"), ("GRAFT_PHP_APP", ".php-app")] {
            let path = dir.join(file);
            if path.exists() {
                set_default(name, &path.to_string_lossy());
            }
        }
    }
    set_default("GRAFT_RUNTIME", crate::RUNTIME);
    set_default("GRAFT_QUEUE", crate::QUEUE);

    let args: Vec<String> = std::env::args().collect();
    let executable = args.first().cloned().unwrap_or_else(|| "app".into());
    let base = absolute(crate::php_app());
    // Child processes, such as the commands PHP's scheduler runs from the PHP
    // app's directory, find the same app.
    // SAFETY: boot runs before any other thread starts.
    unsafe { std::env::set_var("GRAFT_PHP_APP", &base) };
    match args.get(1).map(String::as_str) {
        Some("artisan") => {
            let artisan = base.join("artisan").to_string_lossy().into_owned();
            let mut argv = vec![artisan];
            argv.extend(args[2..].iter().cloned());
            // Artisan finds the app from its own path, but relative paths it
            // takes as arguments mean the working directory, as with `php artisan`.
            Some(exit(php_sapi::cli(&executable, &argv)))
        }
        Some(INSPECT_COMMAND) => Some(exit(inspect(&executable, &base))),
        _ => None,
    }
}

fn inspect(executable: &str, base: &Path) -> i32 {
    let script = std::env::temp_dir().join(format!("graft-inspect-{}.php", std::process::id()));
    if let Err(error) = std::fs::write(&script, INSPECT_SCRIPT) {
        eprintln!("graft: can't write {}: {error}", script.display());
        return 1;
    }
    let status = php_sapi::cli(
        executable,
        &[
            script.to_string_lossy().into_owned(),
            base.to_string_lossy().into_owned(),
        ],
    );
    let _ = std::fs::remove_file(&script);
    status
}

fn absolute(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

fn exit(status: i32) -> ExitCode {
    ExitCode::from(u8::try_from(status).unwrap_or(1))
}

/// How many Octane workers to start: `OCTANE_WORKERS`, 2 by default.
pub(crate) fn octane_workers() -> usize {
    var("OCTANE_WORKERS").and_then(|n| n.parse().ok()).unwrap_or(2)
}
