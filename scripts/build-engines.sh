#!/bin/sh
# Builds the engines of the bundled plugins into plugins/*/bin: all, or those named, as in
# `scripts/build-engines.sh js`.
# CARGO_BUILD_JOBS=1 keeps memory low on small machines.
set -eu
cd "$(dirname "$0")/.."
build() { # folder of the engine, plugin, program
    # Each engine has its own workspace, so cargo has to run inside it.
    (cd "engines/$1" && cargo build --release --locked --bin "$3")
    mkdir -p "plugins/$2/bin"
    # A new file, not an overwrite: a running engine keeps the old one.
    install -s -m 755 "engines/$1/target/release/$3" "plugins/$2/bin/$3"
}
[ $# -gt 0 ] || set -- java kotlin js php go
for e in "$@"; do
    case $e in
        java | kotlin) build "$e" jvm "$e-analyzer" ;;
        js) build js js js-engine ;;
        php)
            engines/php/fetch.sh
            build php php semadex-php
            ;;
        go)
            mkdir -p plugins/go/bin
            engines/go/build.sh plugins/go/bin/semadex-go.new
            (cd engines/go/debug && GOWORK=off CGO_ENABLED=0 go build -trimpath -ldflags '-s -w' -o ../../../plugins/go/bin/semadex-go-debug.new .)
            for p in semadex-go semadex-go-debug; do mv "plugins/go/bin/$p.new" "plugins/go/bin/$p"; done
            ;;
        *) echo "unknown engine: $e" >&2; exit 2 ;;
    esac
done
