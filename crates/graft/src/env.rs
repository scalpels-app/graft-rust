//! Settings both apps read from one process environment.

use std::env;

/// Gives Laravel Classic the settings a host such as Laravel Cloud sets for
/// Laravel for Rust, and starts both apps from Laravel Classic's defaults.
///
/// - Loads `.env` from the working directory into the process environment, as
///   Laravel for Rust would later, so the defaults below don't hide its values.
///   Variables already set win, as they do in both frameworks.
/// - Keeps sessions, the cache and queues in the database, as Laravel PHP's
///   skeleton does (Laravel for Rust defaults to cookies and memory).
/// - Points Laravel Classic at predis (`REDIS_CLIENT`), which is pure PHP. Set
///   `REDIS_CLIENT=phpredis` to use the phpredis extension php-embed includes.
/// - Names the session cookie as Laravel Classic does: `APP_NAME`'s slug plus
///   `-session`.
/// - Hands `DATABASE_URL` to Laravel Classic as `DB_URL`, with `DB_CONNECTION`
///   naming its driver (`pgsql`, `mysql` or `mariadb`). Laravel for Rust takes
///   `DB_CONNECTION` as the name of the connection `DATABASE_URL` defines, so
///   both apps read the same database.
///
/// [`boot`](crate::boot) calls it before PHP starts.
pub fn share_env() {
    if let Ok(contents) = std::fs::read_to_string(".env") {
        for (name, value) in parse(&contents) {
            set_default(&name, &value);
        }
    }

    for (name, value) in [
        ("SESSION_DRIVER", "database"),
        ("CACHE_STORE", "database"),
        ("QUEUE_CONNECTION", "database"),
    ] {
        set_default(name, value);
    }
    // predis is pure PHP; php-embed also includes phpredis for apps that set it.
    set_default("REDIS_CLIENT", "predis");
    let app_name = var("APP_NAME").unwrap_or_else(|| "laravel".into());
    set_default("SESSION_COOKIE", &format!("{}-session", crate::slug(&app_name)));

    let Some(url) = var("DATABASE_URL") else { return };
    set_default("DB_URL", &url);
    let scheme = url.split("://").next().unwrap_or_default();
    match scheme {
        "postgres" | "postgresql" | "pgsql" => set_default("DB_CONNECTION", "pgsql"),
        "mysql" | "mariadb" => set_default("DB_CONNECTION", scheme),
        _ => {}
    }
}

pub(crate) fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// Sets a variable that isn't set. Only called while one thread runs, at boot.
pub(crate) fn set_default(name: &str, value: &str) {
    if var(name).is_none() {
        // SAFETY: boot runs before Laravel, Tokio, or PHP start any threads.
        unsafe { env::set_var(name, value) };
    }
}

/// The variables of a `.env` file, for the common syntax: `NAME=value`,
/// optionally quoted, with `#` comments and an optional `export `.
fn parse(contents: &str) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => match value[1..].find(quote) {
                Some(end) => value[1..=end].to_owned(),
                None => value[1..].to_owned(),
            },
            _ => value.split(" #").next().unwrap_or_default().trim().to_owned(),
        };
        vars.push((name.trim().to_owned(), value));
    }
    vars
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn reads_dotenv_lines() {
        let vars = parse("# c\nA=1\nexport B=\"two words\"\nC='x#y' \nD=plain # note\n\nE=");
        let pairs: Vec<_> = vars.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(
            pairs,
            [("A", "1"), ("B", "two words"), ("C", "x#y"), ("D", "plain"), ("E", "")]
        );
    }
}
