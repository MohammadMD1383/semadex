#!/bin/sh
# Builds the Go engine, gopls with our additions, to the path given.
# It needs Go; the go command fetches the exact version that gopls wants.
set -eu
out=$1
case $out in /*|[A-Za-z]:/*|[A-Za-z]:\\*) ;; *) out=$PWD/$out ;; esac
cd "$(dirname "$0")"
version=v0.25.0
stamp="$version $(cat gopls.patch $(find new -type f | sort) | cksum)"
src=target/gopls
if [ "$(cat $src/.semadex-stamp 2>/dev/null || true)" != "$stamp" ]; then
    # The go command checks the download against the public checksum database.
    dir=$(cd / && go mod download -json "golang.org/x/tools/gopls@$version" | sed -n 's/^[[:space:]]*"Dir": "\(.*\)",$/\1/p' | sed 's|\\\\|/|g')
    rm -rf $src
    mkdir -p target
    cp -R "$dir" $src
    chmod -R u+w $src
    # git apply would skip files inside a repository's ignored folder.
    patch -s -p1 -d $src < gopls.patch
    cp -R new/. $src
    echo "$stamp" > $src/.semadex-stamp
fi
cd $src
GOWORK=off GOFLAGS= CGO_ENABLED=0 go build -trimpath -ldflags '-s -w' -o "$out" .
