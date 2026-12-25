#!/bin/sh
# Builds the engines of the bundled plugins into plugins/*/bin: all of them, or those named,
# as in `scripts/build-engines.sh php`.
# CARGO_BUILD_JOBS=1 keeps memory low on small machines.
set -eu
cd "$(dirname "$0")/.."

# build <folder in engines> <program> <plugin>
build() {
    # Each engine has its own workspace, so cargo has to run inside it.
    (cd "engines/$1" && cargo build --release --locked --bin "$2")
    mkdir -p "plugins/$3/bin"
    # A new file, not an overwrite: a running engine keeps the old one.
    install -s -m 755 "engines/$1/target/release/$2" "plugins/$3/bin/$2"
}

for e in ${*:-java kotlin php}; do
    case $e in
        java | kotlin) build "$e" "$e-analyzer" jvm ;;
        php)
            engines/php/fetch.sh
            build php semadex-php php
            ;;
        *) echo "no engine $e" >&2; exit 3 ;;
    esac
done
