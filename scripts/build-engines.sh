#!/bin/sh
# Builds the engines of the bundled plugins into plugins/*/bin.
# CARGO_BUILD_JOBS=1 keeps memory low on small machines.
set -eu
cd "$(dirname "$0")/.."
bin=plugins/jvm/bin
mkdir -p "$bin"
for e in java kotlin; do
    # Each engine has its own workspace, so cargo has to run inside it.
    (cd "engines/$e" && cargo build --release --locked --bin "$e-analyzer")
    # A new file, not an overwrite: a running engine keeps the old one.
    install -s -m 755 "engines/$e/target/release/$e-analyzer" "$bin/$e-analyzer"
done
