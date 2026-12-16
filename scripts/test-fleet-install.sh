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
if [ -f install-fleet.sh ]; then
  # Reject a different commit and altered archive even if the sidecar is replaced.
  if HOME=$work sh install-fleet.sh wrong 2>/dev/null; then exit 1; fi
  mkdir "$work/corrupt"
  cp install-fleet.sh "$work/corrupt/"
  (cd "$work/corrupt" && echo corrupt > "$archive" && shasum -a 256 "$archive" > "$archive.sha256")
  if HOME=$work sh "$work/corrupt/install-fleet.sh" "$2" 2>/dev/null; then exit 1; fi
  bundle=$(HOME=$work sh install-fleet.sh "$2")
  # Pair real local nodes using the packaged bridge and guest. No credentials.
  (
    export HOME="$work"
    git init -q "$work/route"
    cd "$work/route"
    git -c user.name=Test -c user.email=test@example.invalid commit -qm fixture --allow-empty
    env -i PATH="$PATH" HOME="$work" FABRIC_HOME="$work/authority" \
      FABRIC_CODEX_VERSION=1.2.3 FABRIC_DASHBOARD_CAPSULE_MODEL=fixture \
      VERCEL_ORG_ID=team_fixture VERCEL_PROJECT_ID=prj_fixture \
      "$bundle/fleet-ready.mjs" --setup
    test -s "$work/authority/workers.json"
  )
  python3 -B "$bundle/fleet_forecast.py" --help >/dev/null
  node "$bundle/fleet-workspace-smoke.mjs"
elif [ "${2%-dev}" != "$2" ] || [ "${FLEET_LOCAL_ONLY:-0}" = 1 ]; then
  tar -xzf "$archive" -C "$work"
  bundle=$work/${archive%.tar.gz}
else
  echo "Expected the assembled installer" >&2
  exit 1
fi
if [ "$(cat "$bundle/REVISION")" != "$2" ]; then
  echo "Expected $2 in $archive" >&2
  exit 1
fi
test -x "$bundle/fabric"
test -x "$bundle/fabric-dashboard"
test -x "$bundle/fleet-ready.mjs"
test -x "$bundle/fleet-ready-bridge.sh"
test -s "$bundle/capsule_vercel_auth.mjs"
test -s "$bundle/fleet_identity.mjs"
test -s "$bundle/fleet_schedule.py"
if python3 -c 'import tomllib' 2>/dev/null; then
  python3 -B "$bundle/fleet_schedule.py" --help >/dev/null
fi
for tool in image cache context events activity; do
  python3 -B "$bundle/fleet_$tool.py" --help >/dev/null
done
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
