// Compiles src/sapi.c, the parts of php-sapi that need PHP internals, and
// links the static PHP from a php-embed archive (https://github.com/laravel-recipes/php-embed).
// PHP_EMBED_ROOT is the unpacked archive; its php-embed.env holds the linker flags
// for libphp.a and every library it needs. ext-php-rs finds the headers through
// PHP_CONFIG, which should be $PHP_EMBED_ROOT/bin/php-config.
//
// The flags are passed as link-lib entries, not link args, because only those
// reach the binaries of the applications that depend on this crate. libphp.a
// is linked whole: the linker reads static libraries once, in order, and
// ext-php-rs (linked after this crate) needs PHP symbols this crate doesn't use.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=PHP_EMBED_ROOT");
    println!("cargo:rerun-if-changed=src/sapi.c");
    let root = PathBuf::from(env::var("PHP_EMBED_ROOT").expect("set PHP_EMBED_ROOT to the unpacked php-embed archive"));

    let include = root.join("include/php");
    let mut sapi = cc::Build::new();
    for dir in ["", "main", "TSRM", "Zend", "ext", "ext/date/lib"] {
        sapi.include(include.join(dir));
    }
    sapi.file("src/sapi.c").warnings(false).compile("php_sapi_c");
    let env_file = root.join("php-embed.env");
    println!("cargo:rerun-if-changed={}", env_file.display());

    let contents = fs::read_to_string(&env_file).unwrap_or_else(|e| panic!("read {}: {e}", env_file.display()));
    let ldflags = contents
        .lines()
        .find_map(|line| line.strip_prefix("PHP_EMBED_LDFLAGS="))
        .expect("php-embed.env has no PHP_EMBED_LDFLAGS")
        .trim_matches('"')
        .replace("$PHP_EMBED_ROOT", root.to_str().unwrap());

    let mut dirs = vec![root.join("lib")];
    for flag in ldflags.split_whitespace() {
        if let Some(dir) = flag.strip_prefix("-L") {
            dirs.push(dir.into());
        }
    }
    for dir in &dirs {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    for flag in ldflags.split_whitespace() {
        if let Some(name) = flag.strip_prefix("-l") {
            let is_static = dirs.iter().any(|dir| dir.join(format!("lib{name}.a")).exists());
            match (name, is_static) {
                ("php", _) => println!("cargo:rustc-link-lib=static:-bundle,+whole-archive=php"),
                (_, true) => println!("cargo:rustc-link-lib=static:-bundle={name}"),
                (_, false) => println!("cargo:rustc-link-lib={name}"),
            }
        } else if flag.ends_with(".a") {
            println!("cargo:rustc-link-arg={flag}");
        }
    }
}
