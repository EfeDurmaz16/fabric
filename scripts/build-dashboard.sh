#!/bin/sh
# Build the dashboard that ships beside the CLI: its UI with Bun, then the
# server that embeds it. The release archives, scripts/package-fleet.sh and a
# local `dist build` use it. The result is
# dashboard/target/<profile>/fabric-dashboard, which crates/fabric/Cargo.toml
# includes in the archive.
#
# Usage: scripts/build-dashboard.sh [release|dev]
set -eu
cd "$(git rev-parse --show-toplevel)"
(
  cd dashboard
  bun install --frozen-lockfile
  bun run build
)
cargo "+${DASHBOARD_TOOLCHAIN:-stable}" build --manifest-path dashboard/Cargo.toml \
  --locked --profile "${1:-release}" \
  --target-dir "${DASHBOARD_TARGET_DIR:-$PWD/dashboard/target}" --bin fabric-dashboard
