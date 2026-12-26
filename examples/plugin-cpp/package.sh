#!/bin/sh
# Makes what a release needs in ./dist: an archive for each system named, or for this one.
#
#   ./package.sh x86_64-linux aarch64-linux x86_64-macos aarch64-macos
#
# clangd is not built here. It comes from the packages that https://pypi.org/project/clangd publishes.
set -eu
cd "$(dirname "$0")"
clangd=22.1.1
[ $# -gt 0 ] || set -- "$(uname -m | sed 's/arm64/aarch64/')-$(uname -s | tr '[:upper:]' '[:lower:]' | sed 's/darwin/macos/')"
mkdir -p dist
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for system; do
    case $system in
        x86_64-linux) wheel=manylinux_2_28_x86_64 ;;
        aarch64-linux) wheel=manylinux_2_28_aarch64 ;;
        x86_64-macos) wheel=macosx_10_13_x86_64 ;;
        aarch64-macos) wheel=macosx_11_0_arm64 ;;
        *) echo "no clangd for $system" >&2; exit 1 ;;
    esac
    dir=$work/$system
    mkdir -p "$dir/cpp-sample"
    python3 -m pip download --quiet --disable-pip-version-check --no-deps --only-binary :all: --platform "$wheel" --dest "$dir" "clangd==$clangd"
    # A wheel is a zip file. clangd finds the headers of the compiler in ../lib.
    unzip -q "$dir"/*.whl -d "$dir/wheel"
    mv "$dir/wheel/clangd/data/bin" "$dir/wheel/clangd/data/lib" "$dir/cpp-sample/"
    chmod +x "$dir/cpp-sample/bin/clangd"
    cp plugin.toml LICENSE "$dir/cpp-sample/"
    tar -czf "dist/semadex-plugin-cpp-sample-$system.tar.gz" -C "$dir" cpp-sample
done
cd dist
if command -v sha256sum > /dev/null; then sum=sha256sum; else sum='shasum -a 256'; fi
$sum ./*.tar.gz | sed 's|\./||' > SHA256SUMS
