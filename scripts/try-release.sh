#!/bin/sh
# Installs what is in a folder of downloads (./dist) as a user would, away from this checkout, and
# asks every plugin named for the mistake in a small project. CI runs it on every system.
#
#   scripts/try-release.sh dist jvm js
set -eu
dist=$(cd "$1" && pwd)
shift
work=$(mktemp -d)
trap '"$work/bin/semadex" stop > /dev/null 2>&1 || true; rm -rf "$work"' EXIT
export SEMADEX_PLUGINS_URL="file://$dist" SEMADEX_BIN="$work/bin" XDG_DATA_HOME="$work/data"
sh "$dist/install.sh" "$@"
mkdir "$work/project"
cd "$work/project"
failed=
for plugin; do
    case $plugin in
        js) file=a.ts; echo '{}' > tsconfig.json; echo 'export const wrong: number = "text";' > $file ;;
        php) file=a.php; printf '<?php\nfunction f(int $n): int { return $n; }\nf();\n' > $file ;;
        go) file=a.go; echo 'module example.com/a' > go.mod; printf 'package a\n\nvar wrong int = "text"\n' > $file ;;
        jvm) file=A.java; echo 'class A { int wrong = "text"; }' > $file ;;
        rust)
            file=src/lib.rs
            mkdir src
            printf '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2024"\n' > Cargo.toml
            echo 'pub static WRONG: u32 = "text";' > $file
            ;;
        python) file=a.py; printf 'def f(n):\n    return n\n\n\nf()\n' > $file ;;
    esac
    echo "== $plugin"
    out=$("$SEMADEX_BIN/semadex" check "$file" 2>&1) || true
    echo "$out"
    case $out in *"$file:"*error*) ;; *) failed="$failed $plugin" ;; esac
done
[ -z "$failed" ] || { echo "not found by:$failed" >&2; exit 1; }
