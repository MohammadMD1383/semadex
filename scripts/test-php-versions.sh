#!/bin/sh
# Tries the debugger and coverage with the PHP on the path and each of these test tools:
#   scripts/test-php-versions.sh xdebug|pcov phpunit/phpunit:^9.6 …
set -eu
cd "$(dirname "$0")/../engines/php"
with=$1
shift
php -v
php -r "exit(extension_loaded('$with') ? 0 : 1);" || { echo "PHP has no $with" >&2; exit 1; }
[ "$with" = pcov ] || cargo test --locked --test debug
for tool; do
    echo "== $tool"
    export SEMADEX_TEST_RUNNER="$tool"
    cargo test --locked --test engine coverage_tells
    [ "$with" = pcov ] || cargo test --locked --test debug stops_in
done
