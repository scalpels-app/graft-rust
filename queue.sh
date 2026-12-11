#!/usr/bin/env bash
# Runs the Rust queue worker on the "rust" queue, where scalpels/graft sends the
# PHP jobs marked #[Ported(to: 'rust')].
set -euo pipefail
cd "$(dirname "$0")"
export PHPRC="$PWD/php.ini"
exec ./app queue:work --sleep 1
