#!/usr/bin/env bash
# Builds ./app with PHP linked in (`./build.sh test` runs the Rust tests instead),
# and fetches the Laravel PHP app it serves (graft.lock) into .php-app. PHP
# comes from the php-embed release pinned below, downloaded into .php/ once;
# the binary then needs only the system C and C++ runtimes.
#
# php-embed publishes Linux arm64 builds for Laravel Cloud. Elsewhere, build
# your own (see github.com/laravel-recipes/php-embed) and either point
# PHP_EMBED_URL at your fork's releases or set PHP_EMBED_ARCHIVE to a local
# archive.
set -euo pipefail
cd "$(dirname "$0")"

./graft.sh fetch

PHP_EMBED_TAG=${PHP_EMBED_TAG:-php-8.5.13}
PHP_EMBED_SHA256=${PHP_EMBED_SHA256:-68a0156364c9fde3ca416d3d96b17141145609c48d406534432f6cb6c43f35ec}
PHP_EMBED_URL=${PHP_EMBED_URL:-https://github.com/laravel-recipes/php-embed/releases/download}

want=${PHP_EMBED_ARCHIVE:-$PHP_EMBED_SHA256}
if [ "$(cat .php/.source 2>/dev/null)" != "$want" ] || [ ! -f .php/lib/libphp.a ]; then
	rm -rf .php && mkdir .php
	if [ -n "${PHP_EMBED_ARCHIVE:-}" ]; then
		tar -xzf "$PHP_EMBED_ARCHIVE" -C .php --strip-components=1
	else
		version=${PHP_EMBED_TAG#php-}
		version=${version%-r*}
		curl -fsSL --retry 5 -o .php.tgz \
			"$PHP_EMBED_URL/$PHP_EMBED_TAG/php-embed-$version-linux-$(uname -m).tar.gz"
		echo "$PHP_EMBED_SHA256  .php.tgz" | sha256sum -c -
		tar -xzf .php.tgz -C .php --strip-components=1
		rm .php.tgz
	fi
	echo "$want" >.php/.source
fi

# php-config names the directory PHP was built in; ext-php-rs reads the headers' path from it.
built=$(sed -n 's/^prefix="\(.*\)"$/\1/p' .php/bin/php-config)
if [ -n "$built" ] && [ "$built" != "$PWD/.php" ]; then
	sed -i "s#$built#$PWD/.php#g" .php/bin/php-config
fi

# .cargo/config.toml points php-sapi at .php (PHP_EMBED_ROOT, PHP_CONFIG).
if [ "${1:-}" = test ]; then
	export PHPRC=$PWD/php.ini
	exec cargo test --workspace
fi
cargo build --release
cp "${CARGO_TARGET_DIR:-target}/release/app" ./app

# Composer for the PHP app, run with the embedded PHP's CLI (.php/bin/php).
[ -f .php/composer.phar ] || curl -fsSL --retry 5 -o .php/composer.phar https://getcomposer.org/download/latest-stable/composer.phar
