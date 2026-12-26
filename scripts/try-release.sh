#!/bin/sh
# Installs everything from the packages in a folder, as a user would, and lets each language find one error:
#
#   scripts/try-release.sh dist
set -eu
dist=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
python3 -m http.server 8931 --bind 127.0.0.1 --directory "$dist" 2> /dev/null &
server=$!
trap 'kill $server; "$work/bin/semadex" stop > /dev/null 2>&1 || true; rm -rf "$work"' EXIT
until python3 -c 'import socket; socket.create_connection(("127.0.0.1", 8931))' 2> /dev/null; do sleep 0.2; done

export XDG_DATA_HOME="$work/data" XDG_CONFIG_HOME="$work/config" XDG_CACHE_HOME="$work/cache"
export SEMADEX_PLUGINS_URL=http://127.0.0.1:8931 SEMADEX_BIN="$work/bin" no_proxy=127.0.0.1
mkdir -p "$work/project/src/main/kotlin" "$work/project/src/main/java" "$work/project/src/bin"
cd "$work/project"
plugins=$(for p in $(ls "$here/plugins"); do [ ! -f "$dist/semadex-plugin-$p-$(uname -m)-linux.tar.gz" ] || echo "$p"; done)
# shellcheck disable=SC2086
sh "$here/scripts/install.sh" $plugins

echo 'class A { int a = "x"; }' > src/main/java/A.java
echo 'class B { val b: C = B() }; class C' > src/main/kotlin/B.kt
echo 'export const c: number = "x"' > c.ts
echo '<?php function d(): int { return new DateTime(); }' > d.php
printf 'module e\n\ngo 1.21\n' > go.mod
printf 'package main\n\nvar e int = "x"\n\nfunc main() {}\n' > e.go
printf '[package]\nname = "f"\nversion = "1.0.0"\nedition = "2021"\n' > Cargo.toml
echo 'fn main() { let _f: i32 = "x"; }' > src/main.rs
found=$("$work/bin/semadex" check --all --severity error) || true
echo "$found"
for p in $plugins; do
    case $p in
        jvm) files="A.java B.kt" ;;
        js) files=c.ts ;;
        php) files=d.php ;;
        go) files=e.go ;;
        rust) files=main.rs ;;
        *) echo "no example for $p"; exit 1 ;;
    esac
    for f in $files; do
        echo "$found" | grep -q "$f:.*error" || { echo "no error found in $f"; exit 1; }
    done
done
echo "all of these work: $plugins"
