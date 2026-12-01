#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
fixture=$(mktemp -d "${TMPDIR:-/tmp}/lore-install-test.XXXXXX")
trap 'rm -rf "$fixture"' EXIT
dest="$fixture/bin with spaces"
mkdir "$dest"
printf '#!/bin/sh\necho old\n' > "$fixture/old"
printf '#!/bin/sh\necho new\n' > "$fixture/new"
chmod +x "$fixture/new" "$fixture/old"
ln -s "$fixture/old" "$dest/lorectl"

install_cli() {
    sh "$script_dir/install-cli.sh" "$1" "$dest"
}
cp "$fixture/old" "$dest/lore"
if install_cli "$fixture/new"; then exit 1; fi
test "$("$dest/lore")" = old
rm "$dest/lore"
install_cli "$fixture/new"
test "$(readlink "$dest/lorectl")" = lore
test "$("$dest/lore")" = new
test "$("$dest/lorectl")" = new
test "$("$fixture/old")" = old
install_cli "$fixture/old"
test "$("$dest/lorectl")" = old

# An interruption between the two replacements left the new executable in
# place and agents still using the old standalone launcher.
dest="$fixture/interrupted"
mkdir "$dest"
cp "$fixture/new" "$dest/lore"
ln -s "$fixture/old" "$dest/lorectl"
install_cli "$fixture/new"
test "$(readlink "$dest/lorectl")" = lore
test "$("$dest/lorectl")" = new
test "$("$fixture/old")" = old

dest="$fixture/symlink"
mkdir "$dest"
ln -s "$fixture/new" "$dest/lore"
if install_cli "$fixture/new"; then exit 1; fi
test "$(readlink "$dest/lore")" = "$fixture/new"
test ! -e "$dest/lorectl"
