#!/bin/sh
# Moves the Rust plugin to another version of the compiler and tests it, as in `scripts/move-rust.sh 1.102.0`.
# engines/UPSTREAM.md tells what to do when it stops.
set -eu
cd "$(dirname "$0")/.."
new=$1
old=$(cat engines/rust/toolchain)
echo "$new" > engines/rust/toolchain
sed "s/$old/$new/g" README.md > README.new
mv README.new README.md
scripts/build-engines.sh rust
cd engines/rust
# The driver's own tests read the compiler's data for every kind of item.
(cd ridx && RUSTC_BOOTSTRAP=1 RUSTFLAGS="-C prefer-dynamic" \
    cargo "+$new" test --release --locked -p ridx-driver --target-dir target/driver)
cargo test --locked
echo "The Rust plugin works with Rust $new."
