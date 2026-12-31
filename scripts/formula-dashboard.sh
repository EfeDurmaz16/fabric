#!/bin/sh
# Make the Homebrew formula dist wrote also put fabric-dashboard in bin,
# beside fabric, where `fabric dashboard` looks for it. dist treats the
# dashboard as an extra file of the archive, and its formula puts those in
# share.
#
# Usage: scripts/formula-dashboard.sh FORMULA
# Fails, and leaves the formula alone, unless it has one install line for each
# archive it names, so a new dist version cannot drop the dashboard in silence.
set -eu
[ "$#" -eq 1 ] || { echo "usage: $0 FORMULA" >&2; exit 2; }
found=$(grep -c '^ *bin\.install "fabric"$' "$1" || true)
archives=$(grep -c '^ *url "' "$1" || true)
[ "$archives" -gt 0 ] && [ "$found" -eq "$archives" ] || {
  echo "error: $1 names $archives archives but has $found lines that install fabric" >&2
  exit 1
}
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
sed 's/^\( *bin\.install "fabric"\)$/\1, "fabric-dashboard"/' "$1" >"$tmp"
cat "$tmp" >"$1"
