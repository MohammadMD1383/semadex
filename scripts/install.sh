#!/bin/sh
# Installs semadex and, if named, plugins for this user:
#
#   curl -fsSL https://github.com/MohammadMD1383/semadex/releases/latest/download/install.sh | sh -s -- jvm js
#
# The program goes to ~/.local/bin, or to $SEMADEX_BIN.
set -eu
base=${SEMADEX_PLUGINS_URL:-https://github.com/MohammadMD1383/semadex/releases/latest/download}
bin=${SEMADEX_BIN:-$HOME/.local/bin}
name=semadex-$(uname -m | sed 's/arm64/aarch64/')-$(uname -s | tr '[:upper:]' '[:lower:]' | sed 's/darwin/macos/').tar.gz
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fsSL "$base/SHA256SUMS" -o "$work/SHA256SUMS"
if ! grep " [ *]$name\$" "$work/SHA256SUMS" > "$work/sum"; then
    echo "there is no $name; build semadex from source" >&2
    exit 1
fi
curl -fsSL "$base/$name" -o "$work/$name"
sum=sha256sum
command -v $sum > /dev/null || sum='shasum -a 256' # macOS
(cd "$work" && $sum -c sum > /dev/null)
tar -xzf "$work/$name" -C "$work"
mkdir -p "$bin"
install -m 755 "$work/semadex" "$bin/semadex"
echo "installed $("$bin/semadex" --version) in $bin"
case :$PATH: in *":$bin:"*) ;; *) echo "note: $bin is not in PATH" ;; esac
[ $# -eq 0 ] || "$bin/semadex" plugin install "$@"
