#!/bin/bash
# Builds the static site into build/. Fonts are bundled in assets/;
# mdBook is required once docs/book.toml exists.
set -euo pipefail
cd "$(dirname "$0")"

die() {
    echo "$@" >&2
    exit 1
}

rm -rf build
mkdir -p build/assets

cp index.html en.html showcase.html showcase-en.html build/
cp style.css landing.css showcase.css site.js build/
cp assets/icon.svg assets/home.png assets/mobile.png assets/rune.png assets/overpass.woff2 assets/overpass-mono.ttf build/assets/

if [ -f docs/book.toml ]; then
    command -v mdbook >/dev/null 2>&1 || die "mdbook is required to build docs/"
    docs_tmp=$(mktemp -d)
    trap 'rm -rf "$docs_tmp"' EXIT
    mkdir -p "$docs_tmp/src"
    cp ../docs/*.md "$docs_tmp/src/"
    cp docs/SUMMARY.md docs/index.md "$docs_tmp/src/"
    cp docs/book.toml "$docs_tmp/book.toml"
    cp -R docs/theme "$docs_tmp/theme"
    # -i.bak works with both BSD and GNU sed; remove the backups afterwards.
    sed -i.bak 's|](\.\./README\.md)|](https://github.com/jianlongliu/antex/blob/master/README.md)|g' "$docs_tmp"/src/*.md
    rm -f "$docs_tmp"/src/*.md.bak
    mdbook build "$docs_tmp" -d "$PWD/build/docs"
fi

echo "built website/build"
