#!/bin/sh
# Puts the pinned Rust Intelligence (ridx), with ridx.patch applied, and rust-analyzer into ./ridx
# and ./rust-analyzer. Changing a pin or the patch makes the next run start over.
set -eu
cd "$(dirname "$0")"
get() { # folder, repository, commit
    stamp="$3$([ ! -f "$1.patch" ] || cksum < "$1.patch")"
    if [ "$(cat "$1/.semadex-stamp" 2>/dev/null || true)" = "$stamp" ]; then
        return 0
    fi
    rm -rf "$1"
    git init -q "$1"
    git -C "$1" config core.autocrlf false
    git -C "$1" fetch -q --depth 1 "https://github.com/$2" "$3"
    git -C "$1" checkout -q FETCH_HEAD
    [ ! -f "$1.patch" ] || git -C "$1" apply "../$1.patch"
    echo "$stamp" > "$1/.semadex-stamp"
}
get ridx alex09x/rust-intelligence aa0804da73d1573ba0f741db8eefc4f10a12b414
# Release 2026-12-21.
get rust-analyzer rust-lang/rust-analyzer 93f48034d8e96a3428438ad77da548025550bf84
