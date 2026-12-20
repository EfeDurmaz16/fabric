#!/bin/sh
# No network, release credentials or user files.
set -eu
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export HOME="$root"
mkdir -p "$root/.local/bin"
dest=$root/.local/bin/fabric
echo previous >"$dest"
cat >"$root/curl" <<'STUB'
#!/bin/sh
while [ "$1" != -o ]; do shift; done
printf 'corrupt' > "$2"
STUB
chmod +x "$root/curl"
export PATH="$root:$PATH"
if sh install.sh 2>"$root/log"; then exit 1; fi
grep -q 'SHA256 mismatch' "$root/log"
test "$(cat "$dest")" = previous
test "$(ls -A "$root/.local/bin")" = fabric
mv "$dest" "$root/original"
ln -s "$root/original" "$dest"
if sh install.sh 2>"$root/log"; then exit 1; fi
grep -q 'symlink' "$root/log"
test -L "$dest"
test "$(cat "$dest")" = previous
