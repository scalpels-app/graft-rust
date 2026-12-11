#!/usr/bin/env bash
# Serves the app; PORT defaults to 8000.
set -euo pipefail
cd "$(dirname "$0")"
export PHPRC="$PWD/php.ini"
exec ./app serve --host 0.0.0.0 --port "${PORT:-8000}"
