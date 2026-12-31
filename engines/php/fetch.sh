#!/bin/sh
# Puts the pinned PHPantom, with phpantom.patch applied, into ./phpantom.
# Changing the pin or the patch makes the next run start over.
set -eu
cd "$(dirname "$0")"
rev=a443d94d5aaa5d30780b1caca818008edb16124d
stamp="$rev $(cksum < phpantom.patch)"
if [ "$(cat phpantom/.semadex-stamp 2>/dev/null || true)" = "$stamp" ]; then
    exit 0
fi
rm -rf phpantom
git init -q phpantom
git -C phpantom config core.autocrlf false
git -C phpantom fetch -q --depth 1 https://github.com/PHPantom-dev/phpantom_lsp "$rev"
git -C phpantom checkout -q FETCH_HEAD
git -C phpantom apply ../phpantom.patch
echo "$stamp" > phpantom/.semadex-stamp
