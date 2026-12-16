#!/bin/sh
# Build the native CLI and dashboard from one checkout for a fleet preview.
set -eu
if [ "$#" -ne 1 ]; then
  echo "usage: $0 OUTPUT_DIRECTORY" >&2
  exit 2
fi
mkdir -p "$1"
out=$(cd "$1" && pwd -P)
cd "$(git rev-parse --show-toplevel)"
revision=$(git rev-parse HEAD)
profile=release
dir=release
if [ "${FLEET_DEV:-0}" = 1 ]; then
  profile=dev
  dir=debug
  revision=$revision-dev
else
  git diff --quiet HEAD -- || { echo 'Build from a clean checkout.' >&2; exit 1; }
fi

host=$(rustc -vV | sed -n 's/^host: //p')
case "$host" in
  aarch64-apple-darwin|x86_64-apple-darwin|x86_64-unknown-linux-gnu) ;;
  *) echo "Unsupported fleet preview host: $host" >&2; exit 1 ;;
esac
name=fabric-fleet-$host
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
bundle=$work/$name
mkdir -m 755 "$bundle"

cli=${CARGO_TARGET_DIR:-$PWD/target}
dash=${DASHBOARD_TARGET_DIR:-$PWD/dashboard/target}
cargo build --locked --profile "$profile" --target-dir "$cli" -p fabric --bin fabric
(
  cd dashboard
  bun install --frozen-lockfile
  bun run build
)
cargo "+${DASHBOARD_TOOLCHAIN:-stable}" build --manifest-path dashboard/Cargo.toml \
  --locked --profile "$profile" --target-dir "$dash" --bin fabric-dashboard
install -m 755 "$cli/$dir/fabric" "$bundle/fabric"
install -m 755 "$dash/$dir/fabric-dashboard" "$bundle/fabric-dashboard"
cp LICENSE "$bundle/"
mkdir "$bundle/licenses"
cp dashboard/licenses/efe-mono.txt dashboard/licenses/efe-sans.txt dashboard/licenses/efe-serif.txt "$bundle/licenses/"
install -m 755 scripts/fleet-ready.mjs "$bundle/fleet-ready.mjs"
install -m 755 scripts/fleet-ready-bridge.sh "$bundle/fleet-ready-bridge.sh"
cp scripts/fleet_forecast.py scripts/fleet_capacity.py scripts/fleet_usage.py "$bundle/"
cp scripts/fleet-workspace-smoke.mjs scripts/fleet_identity.mjs scripts/psf_check.py "$bundle/"
for tool in image cache schedule context events activity; do
  cp "scripts/fleet_$tool.py" "$bundle/"
done
for part in auth worker guest transport stop_cadence stop_webhook; do
  cp "scripts/capsule_vercel_$part.mjs" "$bundle/"
done
printf '%s\n' "$revision" > "$bundle/REVISION"
if [ "$profile" = release ]; then
  test "$(git rev-parse HEAD)" = "$revision"
  git diff --quiet HEAD --
fi
COPYFILE_DISABLE=1 tar -czf "$out/$name.tar.gz" -C "$work" "$name"
(cd "$out" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")

# Build the portable runtime once on the same Linux runner as the guest.
if [ -n "${FLEET_CAPSULE_CHECKOUT:-}" ]; then
  [ "$host" = x86_64-unknown-linux-gnu ]
  runtime=$work/runtime
  mkdir -p "$runtime/linux"
  cp "$bundle/fabric" "$bundle/REVISION" "$runtime/linux/"
  shasum -a 256 < "$runtime/linux/fabric" | cut -d ' ' -f1 > "$runtime/linux/fabric.sha256"
  sh scripts/package-fleet-bridge.sh "$FLEET_CAPSULE_CHECKOUT" "$runtime/capsule"
  mkdir "$out/runtime"
  tar -czf "$out/runtime/fleet-runtime.tar.gz" -C "$runtime" linux capsule
  (cd "$out/runtime" && shasum -a 256 fleet-runtime.tar.gz > fleet-runtime.tar.gz.sha256)
fi
