#!/usr/bin/env bash
# Runs the whole schedule every minute: Rust's tasks, then the PHP app's own
# (`artisan schedule:run`), which skips the commands marked #[Ported] to Rust. This
# replaces the PHP app's `php artisan schedule:run` cron entry.
set -euo pipefail
cd "$(dirname "$0")"
export PHPRC="$PWD/php.ini"
exec ./app schedule:work
