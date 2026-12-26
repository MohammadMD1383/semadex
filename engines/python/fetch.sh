#!/bin/sh
# Puts the pinned Ruff, which holds ty too, with ruff.patch applied, into ./ruff.
# Changing the pin or the patch makes the next run start over.
set -eu
cd "$(dirname "$0")"
rev=650cd513d4cb3f50c2694b68a895e2a5e86854f1
stamp="$rev $(cksum < ruff.patch)"
if [ "$(cat ruff/.semadex-stamp 2>/dev/null || true)" = "$stamp" ]; then
    exit 0
fi
rm -rf ruff
git init -q ruff
git -C ruff fetch -q --depth 1 https://github.com/astral-sh/ruff "$rev"
git -C ruff checkout -q FETCH_HEAD
git -C ruff apply ../ruff.patch
echo "$stamp" > ruff/.semadex-stamp
