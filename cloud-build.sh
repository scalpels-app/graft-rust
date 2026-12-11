#!/usr/bin/env bash
# Laravel Cloud's build command. Cloud's Rust image has no PHP and ships only
# this directory to the instances, so this builds ./app with PHP linked in and
# the PHP app (graft.lock) in .php-app (build.sh), installs the PHP app's
# Composer and npm dependencies with that PHP, and caches its config.
set -euo pipefail
cd "$(dirname "$0")"

# Cloud's per-deploy GitHub token can read the PHP repo when it's in the same
# GitHub account; otherwise set GRAFT_GITHUB_TOKEN as a Cloud secret.
# The same token lets Composer install private packages from GitHub.
export GRAFT_GITHUB_TOKEN
if [ -n "${GRAFT_GITHUB_TOKEN:-}" ] && [ -z "${COMPOSER_AUTH:-}" ]; then
	export COMPOSER_AUTH="{\"github-oauth\":{\"github.com\":\"$GRAFT_GITHUB_TOKEN\"}}"
fi

./build.sh

cd .php-app
../.php/bin/php ../.php/composer.phar install --no-dev --optimize-autoloader --no-interaction --prefer-dist --no-progress
if [ -f package.json ] && grep -q '"build"' package.json; then
	npm ci --no-audit --no-fund && npm run build && rm -rf node_modules
fi
cd ..
rm -rf .php-app/.git

# Cache the list of #[Ported] code, so PHP doesn't look for it per request.
if [ -d .php-app/vendor/scalpels/graft ]; then
	./app artisan graft:cache
fi

# PHP is inside ./app now; the libraries, headers, libclang and Cargo's build output
# would only weigh down the deploy.
rm -rf .php/lib .php/include target .libclang
