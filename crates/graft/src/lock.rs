//! graft.lock, which pins the Laravel PHP app this app serves:
//!
//! ```toml
//! repository = "https://github.com/acme/shop"
//! branch     = "main"
//! commit     = "3f2a9c1e…"
//!
//! # The PHP code marked #[Ported], as it was when Rust took it over.
//! [ported]
//! 'App\Jobs\ThankSigner' = "9f86d08…"
//! ```
//!
//! graft.sh reads the pin to fetch the PHP app; `graft:check` compares the
//! ported hashes with the PHP app's current code.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

pub(crate) const LOCK_FILE: &str = "graft.lock";

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Lock {
    /// A `#[Ported]` class, or `class::method`, and the sha256 of its code when it was ported.
    pub(crate) ported: BTreeMap<String, String>,
    /// The lines before `[ported]`, kept as written.
    header: Vec<String>,
}

impl Lock {
    /// Reads graft.lock at `path`. A missing file is an empty lock.
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Self::parse(&contents).map_err(|line| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: can't read {line:?}", path.display()),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    fn parse(contents: &str) -> Result<Self, String> {
        let mut lock = Self::default();
        let mut in_ported = false;
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed == "[ported]" {
                in_ported = true;
                continue;
            }
            if !in_ported {
                lock.header.push(line.to_owned());
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (key, value) = trimmed.split_once('=').ok_or_else(|| line.to_owned())?;
            lock.ported
                .insert(unquote(key.trim()).to_owned(), unquote(value.trim()).to_owned());
        }
        Ok(lock)
    }

    /// The lock as text, with everything above `[ported]` as it was.
    pub(crate) fn render(&self) -> String {
        let mut header = self.header.as_slice();
        // The comment above [ported] is written again below.
        while let [rest @ .., last] = header
            && (last.trim().is_empty() || last.trim_start().starts_with('#'))
        {
            header = rest;
        }
        let mut out = String::new();
        for line in header {
            out.push_str(line);
            out.push('\n');
        }
        if !self.ported.is_empty() {
            out.push_str("\n# The PHP code marked #[Ported], as it was when Rust took it over.\n# `app graft:check --accept` updates this after you port a change.\n[ported]\n");
            for (key, hash) in &self.ported {
                let _ = writeln!(out, "'{key}' = \"{hash}\"");
            }
        }
        out
    }

    pub(crate) fn write(&self, path: &Path) -> io::Result<()> {
        std::fs::write(path, self.render())
    }
}

fn unquote(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && (bytes[0] == b'"' || bytes[0] == b'\'') && bytes[bytes.len() - 1] == bytes[0] {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"# The Laravel PHP app this app serves.
repository = "https://github.com/scalpels-app/graft-demo-php"
branch     = "main"
commit     = "5a67067440335d3c130fcb83f43d5bdcd66e90aa"

# The PHP code marked #[Ported], as it was when Rust took it over.
[ported]
'App\Jobs\ThankSigner' = "29c9"
'App\Http\Controllers\GuestbookController::store' = "3251"
"#;

    #[test]
    fn accepting_rewrites_only_the_ported_section() {
        let mut lock = Lock::parse(LOCK).unwrap();
        assert_eq!(lock.ported[r"App\Jobs\ThankSigner"], "29c9");
        lock.ported.remove(r"App\Jobs\ThankSigner");
        lock.ported
            .insert(r"App\Console\Commands\GuestbookStats".into(), "420f".into());
        let written = lock.render();
        assert!(written.starts_with("# The Laravel PHP app this app serves.\nrepository = "));
        assert!(written.contains("commit     = \"5a67067440335d3c130fcb83f43d5bdcd66e90aa\"\n\n# The PHP code"));
        assert!(written.ends_with(
            "[ported]\n'App\\Console\\Commands\\GuestbookStats' = \"420f\"\n'App\\Http\\Controllers\\GuestbookController::store' = \"3251\"\n"
        ));
        // Accepting again writes the same file.
        assert_eq!(Lock::parse(&written).unwrap().render(), written);
    }
}
