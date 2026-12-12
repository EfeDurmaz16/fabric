#!/bin/sh
# Run from a matching Fabric source checkout. Never replace an existing file.
set -eu
case "${1:-}" in
    /*/fabric) ;;
    *) echo 'Usage: dashboard/install.sh /absolute/path/to/fabric' >&2; exit 2 ;;
esac
if [ "$#" -ne 1 ] || [ -L "$1" ] || [ ! -f "$1" ] || [ ! -x "$1" ]; then
    echo 'Specify the installed fabric executable itself, not a symlink.' >&2
    exit 2
fi
dir=$(CDPATH='' cd -P "$(dirname "$1")" && pwd)
dest="$dir/fabric-dashboard"
if [ -e "$dest" ] || [ -L "$dest" ]; then
    echo "Refusing to replace $dest. Move it aside before installing." >&2
    exit 1
fi

CDPATH='' cd -P "$(dirname "$0")"
bun install --frozen-lockfile
bun run build
target=${CARGO_TARGET_DIR:-"$PWD/target"}
# Avoid building in place if Fabric itself lives in the shared release directory.
if [ "$dir" -ef "$target/release" ]; then
    target="$target/dashboard"
fi
cargo +stable build --release --locked --target-dir "$target" --bin fabric-dashboard

# Publish a complete executable with a no-overwrite hard link on the same volume.
tmp=$(mktemp "$dir/.fabric-dashboard.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
cat "$target/release/fabric-dashboard" > "$tmp"
chmod 755 "$tmp"
ln "$tmp" "$dest"
echo "Installed $dest. Run fabric dashboard from your project."
