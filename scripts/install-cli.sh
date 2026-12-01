#!/bin/sh
# Install both names on one filesystem so each replacement is atomic.
set -eu

if [ "$#" -ne 2 ] || [ ! -f "$1" ] || [ ! -x "$1" ]; then
    echo "usage: sh install-cli.sh <lore-executable> <bin-directory>" >&2
    exit 1
fi

binary=$1
mkdir -p "$2"
dest=$(cd "$2" && pwd -P)
if [ -L "$dest/lore" ] || { [ -e "$dest/lore" ] && {
    [ ! -f "$dest/lore" ] || [ "$(readlink "$dest/lorectl" || :)" != lore ]
}; }; then
    echo "install-cli: $dest/lore is already in use" >&2
    exit 1
fi
if [ -d "$dest/lorectl" ]; then
    echo "install-cli: $dest/lorectl is a directory" >&2
    exit 1
fi

stage=$(mktemp -d "$dest/.lore-install.XXXXXX")
trap 'rm -rf "$stage"' EXIT
install -m 755 "$binary" "$stage/lore"
ln -s lore "$stage/lorectl"
mv -f "$stage/lore" "$dest/lore"
mv -f "$stage/lorectl" "$dest/lorectl"
