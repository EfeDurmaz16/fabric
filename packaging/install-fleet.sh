#!/bin/sh
# Run only from a trusted preview. Assembly pins this build's archive digest.
set -eu
[ "$#" = 1 ] && [ "$1" = '@REVISION@' ] || {
  echo 'Usage: sh install-fleet.sh EXPECTED_FABRIC_COMMIT (full SHA from the trusted run)' >&2
  exit 2
}
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) host=aarch64-apple-darwin ;;
  Darwin-x86_64) host=x86_64-apple-darwin ;;
  Linux-x86_64) host=x86_64-unknown-linux-gnu ;;
  *) echo 'Unsupported platform' >&2; exit 1 ;;
esac
cd "$(dirname "$0")"
name=fabric-fleet-$host
archive=$name.tar.gz
[ "$(shasum -a 256 "$archive")" = "@SHA256@  $archive" ] || {
  echo "Missing or corrupt $archive" >&2
  exit 1
}
umask 077
mkdir -p "${HOME:?}/.local"
dest=$(mktemp -d "$HOME/.local/fleet.XXXXXXXX")
trap 'rm -rf "$dest"' EXIT
tar -xzf "$archive" -C "$dest"
bundle=$dest/$name
[ "$(cat "$bundle/REVISION")" = "$1" ]
[ "$(cat "$bundle/linux/REVISION")" = "$1" ]
[ "$(shasum -a 256 < "$bundle/linux/fabric" | cut -d ' ' -f1)" = "$(cat "$bundle/linux/fabric.sha256")" ]
test -x "$bundle/fabric" && test -x "$bundle/fabric-dashboard" || exit 1
test -d "$bundle/capsule"
trap - EXIT
printf '%s\n' "$bundle"
