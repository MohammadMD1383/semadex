#!/bin/sh
# Puts the pinned Ruff, which holds ty too, with ruff.patch applied, into ./ruff.
# Changing the pin or the patch makes the next run start over.
#
# And debugpy, the debugger that goes into the programs, into ./debugpy.
set -eu
cd "$(dirname "$0")"
debugpy=1.8.23
if [ "$(cat debugpy/.semadex-stamp 2>/dev/null || true)" != "$debugpy" ]; then
    rm -rf debugpy
    mkdir debugpy
    curl -fsSL --retry 5 --retry-all-errors -o debugpy/wheel.zip \
        "https://files.pythonhosted.org/packages/04/90/727107de3bd0293183e511ef2dd89b2997b115593dfb8b0f58307f2ef11c/debugpy-$debugpy-py2.py3-none-any.whl"
    sum=$(sha256sum debugpy/wheel.zip 2>/dev/null || shasum -a 256 debugpy/wheel.zip)
    [ "${sum%% *}" = 3de923cdca73124a59f380cef34fbfd7c04d1b9640128247551959f85a9c9813 ] || { echo "debugpy is not the one expected" >&2; exit 1; }
    unzip -q debugpy/wheel.zip -d debugpy
    mv "debugpy/debugpy-$debugpy.dist-info/licenses/LICENSE" debugpy/LICENSE
    # Only for Windows, or for people at a terminal.
    attach=debugpy/debugpy/_vendored/pydevd/pydevd_attach_to_process
    rm -rf debugpy/wheel.zip "debugpy/debugpy-$debugpy.dist-info" "$attach/winappdbg" "$attach/windows" "$attach"/*.pdb "$attach"/*.dll "$attach"/*.exe
    echo "$debugpy" > debugpy/.semadex-stamp
fi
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
