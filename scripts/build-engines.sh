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
build_rust() {
    # ridx reads the compiler's own data, so it is built with and runs with exactly this compiler.
    # Projects keep the toolchain they have.
    v=$(cat engines/rust/toolchain)
    rustup toolchain install $v --profile minimal --component rustc-dev,rust-src,llvm-tools
    engines/rust/fetch.sh
    (cd engines/rust/ridx && cargo +$v build --release --locked -p ridx &&
        RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C prefer-dynamic" \
            cargo +$v build --release --locked -p ridx-driver --target-dir target/driver)
    (cd engines/rust/rust-analyzer && cargo +$v build --release --locked -p rust-analyzer --bin rust-analyzer)
    build rust rust rust-engine
    for f in ridx/target/release/ridx ridx/target/driver/release/ridx-driver rust-analyzer/target/release/rust-analyzer; do
        install -s -m 755 "engines/rust/$f" "plugins/rust/bin/${f##*/}"
    done
}
[ $# -gt 0 ] || set -- java kotlin js php go rust python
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
            for p in debug nil; do
                (cd "engines/go/$p" && GOWORK=off CGO_ENABLED=0 go build -trimpath -ldflags '-s -w' -o "../../../plugins/go/bin/semadex-go-$p.new" .)
            done
            for p in semadex-go semadex-go-debug semadex-go-nil; do mv "plugins/go/bin/$p.new" "plugins/go/bin/$p"; done
            ;;
        rust) build_rust ;;
        python)
            engines/python/fetch.sh
            build python python semadex-python
            rm -rf plugins/python/bin/debugpy
            cp -R engines/python/debugpy plugins/python/bin/debugpy
            # What Python compiled in tests.
            find plugins/python/bin/debugpy -name __pycache__ -prune -exec rm -rf {} +
            ;;
        *) echo "unknown engine: $e" >&2; exit 2 ;;
    esac
done
