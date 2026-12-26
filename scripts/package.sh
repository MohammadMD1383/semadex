#!/bin/sh
# Makes the downloads of a release in ./dist: the program itself (`core`), and one archive for
# each plugin named, or for everything. Builds what is in them. Needs jq.
#
#   scripts/package.sh core jvm
set -eu
cd "$(dirname "$0")/.."
platform=$(uname -m | sed 's/arm64/aarch64/')-$(uname -s | tr '[:upper:]' '[:lower:]' | sed 's/darwin/macos/')
[ $# -gt 0 ] || set -- core $(ls plugins)
mkdir -p dist
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The licences of all crates, or Go modules, that a workspace is built from, each text once.
licences() {
    if [ -f "$1/go.mod" ]; then
        (cd "$1" && printf 'Go\t%s\tBSD-3-Clause\t%s\n' "$(go env GOVERSION)" "$(go env GOROOT)/go.mod" &&
            go list -deps -f '{{with .Module}}{{.Path}}{{"\t"}}{{or .Version "changed"}}{{"\tsee below\t"}}{{.Dir}}/go.mod{{end}}' . | sort -u)
    else
        (cd "$1" && cargo metadata --format-version 1 --locked) | jq -r '.packages[] | [.name, .version, .license // "see below", .manifest_path] | @tsv'
    fi |
    while IFS="$(printf '\t')" read -r name version licence manifest; do
        for text in "$(dirname "$manifest")"/LICEN[CS]E* "$(dirname "$manifest")"/NOTICE*; do
            [ -f "$text" ] && printf '%s\t%s %s (%s)\t%s\n' "$(cksum < "$text")" "$name" "$version" "$licence" "$text"
        done
    done | sort | awk -F '\t' '
        function flush(  line) { if (file == "") return; while ((getline line < file) > 0) print line; close(file); print "" }
        $1 != sum { flush(); sum = $1; file = $3; print "========" }
        { print $2 }
        END { flush() }'
}

for part; do
    dir=$work/$part
    mkdir "$dir"
    cp LICENSE "$dir/"
    case $part in
        core)
            cargo build --release --locked
            cp target/release/semadex "$dir/"
            licences . > "$dir/THIRD-PARTY.txt"
            name=semadex-$platform
            ;;
        *)
            case $part in jvm) engines='java kotlin' ;; *) engines=$part ;; esac
            scripts/build-engines.sh $engines
            # The programs themselves, where a checkout has links to them.
            cp -RL "plugins/$part/." "$dir/"
            for e in $engines; do
                [ ! -f "engines/$e/LICENSE" ] || cp "engines/$e/LICENSE" "$dir/LICENSE-$e"
                [ ! -f "engines/$e/Cargo.toml" ] || licences "engines/$e" >> "$dir/THIRD-PARTY.txt"
            done
            [ "$part" != go ] || { licences engines/go/target/gopls; licences engines/go/debug; licences engines/go/nil; } > "$dir/THIRD-PARTY.txt"
            if [ "$part" = rust ]; then
                # Two of its programs are built from the sources of others.
                for e in ridx rust-analyzer; do
                    for f in "engines/rust/$e"/LICENSE*; do cp "$f" "$dir/$(basename "$f")-$e"; done
                    licences "engines/rust/$e" >> "$dir/THIRD-PARTY.txt"
                done
            fi
            if [ "$part" = python ]; then
                cp engines/python/ruff/LICENSE "$dir/LICENSE-ruff"
                cp engines/python/debugpy/LICENSE "$dir/LICENSE-debugpy"
                cp engines/python/salsa/LICENSE-MIT "$dir/LICENSE-salsa"
                cp engines/python/ruff/crates/ty_vendored/vendor/typeshed/LICENSE "$dir/LICENSE-typeshed"
            fi
            name=semadex-plugin-$part-$platform
            ;;
    esac
    tar -czf "dist/$name.tar.gz" -C "$dir" .
    ls -l "dist/$name.tar.gz"
done
