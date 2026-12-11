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

# ext-php-rs generates its PHP bindings with libclang. Where none is installed,
# as in Laravel Cloud's build image, use the self-contained libclang 18 from
# PyPI's libclang wheel, with clang 18's builtin headers (stddef.h,
# arm_neon.h) from Zig 0.13's wheel.
unwheel() { # wheel, member prefix, directory
	if command -v unzip >/dev/null; then
		unzip -q "$1" "$2*" -d "$3"
	else
		python3 -I -c 'import sys, zipfile; z = zipfile.ZipFile(sys.argv[1]); z.extractall(sys.argv[3], [n for n in z.namelist() if n.startswith(sys.argv[2])])' "$1" "$2" "$3"
	fi
}
if [ -z "${LIBCLANG_PATH:-}" ] && ! ls /usr/lib/llvm-*/lib/libclang*.so* /usr/lib/*/libclang*.so* /usr/lib64/libclang*.so* >/dev/null 2>&1; then
	case $(uname -m) in
	aarch64) wheel=manylinux2014_aarch64 sum=54dda940a4a0491a9d1532bf071ea3ef26e6dbaf03b5000ed94dd7174e8f9592 ;;
	x86_64) wheel=manylinux2010_x86_64 sum=c533091d8a3bbf7460a00cb6c1a71da93bffe148f172c7d03b1c31fbf8aa2a0b ;;
	*) echo "build.sh: install libclang (ext-php-rs needs it)" >&2 && exit 1 ;;
	esac
	if [ ! -f .libclang/clang/18/include/stddef.h ]; then
		rm -rf .libclang && mkdir -p .libclang/clang/18
		pypi=https://files.pythonhosted.org/packages
		curl -fsSL --retry 5 -o .libclang/libclang.whl "$pypi/py2.py3/l/libclang/libclang-18.1.1-py2.py3-none-$wheel.whl"
		# The headers are the same on every platform.
		curl -fsSL --retry 5 -o .libclang/zig.whl "$pypi/py3/z/ziglang/ziglang-0.13.0-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl"
		sha256sum -c - <<-SUMS
			$sum  .libclang/libclang.whl
			3ce0c9f16547e5d61b32e0d226926e9a2552ef4b91fccf7ab5ea1a623a77824b  .libclang/zig.whl
		SUMS
		unwheel .libclang/libclang.whl libclang-18.1.1.data/platlib/clang/native/libclang.so .libclang/wheel
		unwheel .libclang/zig.whl ziglang/lib/include/ .libclang/wheel
		mv .libclang/wheel/libclang-18.1.1.data/platlib/clang/native/libclang.so .libclang/
		mv .libclang/wheel/ziglang/lib/include .libclang/clang/18/
		rm -rf .libclang/wheel .libclang/*.whl
	fi
	export LIBCLANG_PATH=$PWD/.libclang
	# bindgen asks a clang binary for its builtin headers; with none, use these.
	clang=$(command -v clang || find /usr/bin /usr/local/bin -name 'clang-[0-9]*' -executable 2>/dev/null | head -1)
	if [ -z "$clang" ] || [ ! -x "$clang" ]; then
		export BINDGEN_EXTRA_CLANG_ARGS="-isystem $PWD/.libclang/clang/18/include ${BINDGEN_EXTRA_CLANG_ARGS:-}"
	fi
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
