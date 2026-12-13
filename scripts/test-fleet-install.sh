#!/bin/sh
# Run only on a trusted, locally built or workflow-produced preview.
set -eu
if [ "$#" -ne 2 ]; then
  echo "usage: $0 ARCHIVE EXPECTED_REVISION" >&2
  exit 2
fi
tests=$(cd "$(dirname "$0")/../dashboard/tests" && pwd -P)
archive=$(basename "$1")
cd "$(dirname "$1")"
sum=$(shasum -a 256 "$archive")
if [ "$sum" != "$(cat "$archive.sha256")" ]; then
  echo "Wrong checksum for $archive" >&2
  exit 1
fi
work=$(mktemp -d /tmp/fleet.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
tar -xzf "$archive" -C "$work"
bundle=$work/${archive%.tar.gz}
if [ "$(cat "$bundle/REVISION")" != "$2" ]; then
  echo "Expected $2 in $archive" >&2
  exit 1
fi
test -x "$bundle/fabric"
test -x "$bundle/fabric-dashboard"
test -x "$bundle/fleet-ready.mjs"
test -x "$bundle/fleet-ready-bridge.sh"
cd "$work"
python3 -I - "$tests/dashboard.py" "$bundle/fabric" <<'PY'
from pathlib import Path
import runpy
import sys

# Reuse the authenticated HTTP flow with a fresh HOME and a scripted Codex.
exercise = runpy.run_path(sys.argv[1])["real_fabric"]
for case, capsule in [("local", False), ("preview", True)]:
    root = Path.cwd() / case
    root.mkdir()
    exercise(Path(sys.argv[2]).resolve(), root, capsule=capsule)
PY
