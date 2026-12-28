#!/bin/sh
# Puts the pinned Ruff, which holds ty too, with ruff.patch applied, into ./ruff.
# Changing the pin or the patch makes the next run start over.
#
# Salsa with salsa.patch goes into ./salsa. And debugpy, the debugger that goes into the programs, into ./debugpy.
set -eu
cd "$(dirname "$0")"
debugpy=1.8.23
if [ "$(cat debugpy/.semadex-stamp 2>/dev/null || true)" != "$debugpy-win" ]; then
    rm -rf debugpy
    mkdir debugpy
    curl -fsSL --retry 5 --retry-all-errors -o debugpy/wheel.zip \
        "https://files.pythonhosted.org/packages/04/90/727107de3bd0293183e511ef2dd89b2997b115593dfb8b0f58307f2ef11c/debugpy-$debugpy-py2.py3-none-any.whl"
    sum=$(sha256sum debugpy/wheel.zip 2>/dev/null || shasum -a 256 debugpy/wheel.zip)
    [ "${sum%% *}" = 3de923cdca73124a59f380cef34fbfd7c04d1b9640128247551959f85a9c9813 ] || { echo "debugpy is not the one expected" >&2; exit 1; }
    unzip -q debugpy/wheel.zip -d debugpy
    mv "debugpy/debugpy-$debugpy.dist-info/licenses/LICENSE" debugpy/LICENSE
    # Keep Windows attach helpers (.dll, .exe, winappdbg, windows), dropping only MSVC debug symbols.
    attach=debugpy/debugpy/_vendored/pydevd/pydevd_attach_to_process
    rm -rf debugpy/wheel.zip "debugpy/debugpy-$debugpy.dist-info" "$attach"/*.pdb
    echo "$debugpy-win" > debugpy/.semadex-stamp
fi
# Salsa, which remembers for ty what it has worked out, with salsa.patch.
salsa=0.29.0
stamp="$salsa $(cksum < salsa.patch)"
if [ "$(cat salsa/.semadex-stamp 2>/dev/null || true)" != "$stamp" ]; then
    rm -rf salsa
    mkdir salsa
    curl -fsSL --retry 5 --retry-all-errors -o salsa/crate.tar.gz "https://static.crates.io/crates/salsa/salsa-$salsa.crate"
    sum=$(sha256sum salsa/crate.tar.gz 2>/dev/null || shasum -a 256 salsa/crate.tar.gz)
    [ "${sum%% *}" = 9843d333573a320f84e919104645308e096fb1baa25338880e37074f9eace430 ] || { echo "Salsa is not the one expected" >&2; exit 1; }
    tar -xzf salsa/crate.tar.gz -C salsa --strip-components=1
    # Its own list of versions and its own Rust don't matter here.
    rm salsa/crate.tar.gz salsa/Cargo.lock salsa/rust-toolchain.toml
    patch -s -p1 -d salsa < salsa.patch
    echo "$stamp" > salsa/.semadex-stamp
fi
rev=650cd513d4cb3f50c2694b68a895e2a5e86854f1
stamp="$rev $(cksum < ruff.patch)"
if [ "$(cat ruff/.semadex-stamp 2>/dev/null || true)" = "$stamp" ]; then
    exit 0
fi
rm -rf ruff
git init -q ruff
git -C ruff config core.autocrlf false
git -C ruff fetch -q --depth 1 https://github.com/astral-sh/ruff "$rev"
git -C ruff checkout -q FETCH_HEAD
git -C ruff apply ../ruff.patch
echo "$stamp" > ruff/.semadex-stamp
