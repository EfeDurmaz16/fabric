#!/bin/sh
# Assemble same-revision inputs from the same trusted Actions run.
set -eu
if [ "$#" != 3 ]; then
  echo "usage: $0 HOST_TARGET REVISION OUTPUT_DIRECTORY" >&2
  exit 2
fi
name=fabric-fleet-$1
revision=$2
case "$revision" in ''|*[!0-9a-f]*) exit 2 ;; esac
[ "${#revision}" -eq 40 ]
out=$3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for archive in "$name.tar.gz" fleet-runtime.tar.gz; do
  [ "$(shasum -a 256 "$archive")" = "$(cat "$archive.sha256")" ] || {
    echo "Wrong checksum for $archive" >&2
    exit 1
  }
done
tar -xzf "$name.tar.gz" -C "$work"
bundle=$work/$name
tar -xzf fleet-runtime.tar.gz -C "$bundle"
for file in "$bundle/REVISION" "$bundle/linux/REVISION"; do
  [ "$(cat "$file")" = "$revision" ] || { echo "Mixed revisions" >&2; exit 1; }
done
mkdir -p "$out"
COPYFILE_DISABLE=1 tar -czf "$out/$name.tar.gz" -C "$work" "$name"
(cd "$out" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
digest=$(cut -d ' ' -f1 "$out/$name.tar.gz.sha256")
sed "s/@SHA256@/$digest/g; s/@REVISION@/$revision/g" \
  "$(dirname "$0")/install-fleet.sh" > "$out/install-fleet.sh"
