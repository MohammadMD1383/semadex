#!/bin/sh
# Installs the archive in ./dist as if it came from a release, into a semadex that has nothing else, and asks
# about the project in test/shop. Needs semadex in PATH, CMake and a C++ compiler.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
work=$(cd "$work" && pwd -P)
export XDG_DATA_HOME="$work/data" XDG_CACHE_HOME="$work/cache" XDG_RUNTIME_DIR="$work"
trap 'cd "$work/shop" && semadex stop > /dev/null || true; cd /; rm -rf "$work"' EXIT
mkdir -p "$work/hub/some/semadex-cpp/releases/latest"
cp -R "$here/shop" "$work/shop"
ln -s "$here/../dist" "$work/hub/some/semadex-cpp/releases/latest/download"
cd "$work/shop"

failed=0
# `asks "WORDS" COMMAND...`: the answer must have the words.
asks() {
    want=$1
    shift
    got=$("$@" 2>&1) || true
    case $got in
        *"$want"*) echo "ok      $*" ;;
        *) failed=1; printf 'FAILED  %s\n  wanted: %s\n  got: %s\n' "$*" "$want" "$got" ;;
    esac
}
export SEMADEX_GITHUB_URL="file://$work/hub"
asks "from some/semadex-cpp" semadex plugin install some/semadex-cpp
asks "configure ok" semadex run configure
asks "method Cart::total" semadex outline src/cart.cpp
asks "src/cart.cpp:7:11" semadex def Cart::total
asks "return sum;" semadex body Cart::total
asks "6:10  cart.add" semadex refs Cart::add
asks "function main" semadex callers Cart::total
asks "class Item" semadex subs Priced
asks "What a customer wants to buy" semadex doc Cart
asks "method  total" semadex complete src/main.cpp:7:17
asks "0 errors in 3 files" semadex check --all
asks "changed src/main.cpp" semadex rename Cart::total sum --apply
asks "verify ok" semadex run verify
# Files change without the plugin being told, as when an agent edits them.
echo 'int again(const shop::Cart& c) { return c.sum(); }' >> src/cart.cpp
asks "src/cart.cpp:14:5" semadex def again
sed 's/void add/void clear() {}\
    void add/' include/shop/cart.h > new && mv new include/shop/cart.h
asks "src/cart.cpp:5:12" semadex def Cart::add
rm src/cart.cpp
asks "no symbol" semadex def again
sed 's/sum() == 7/sum() == "7"/' src/main.cpp > new && mv new src/main.cpp
asks "src/main.cpp:7:23: error" semadex check --all
asks "verify failed" semadex run verify
exit $failed
