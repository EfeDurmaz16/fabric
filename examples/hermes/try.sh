#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
mode=${1:-fixture}
case "$mode" in fixture|local|live|build) ;; *) exit 2 ;; esac
export HERMES_PAIR="$mode"
tools=(git uv bun)
if [[ "$mode" == live ]]; then
  tools+=(node pnpm)
  test "${PI_FREE_CONFIRMED:-}" = yes && test -r "${PI_PROVIDER_FILE:?}" && test -s "${HERMES_BUNDLE:?}" || exit 2
fi
for tool in "${tools[@]}"; do
  command -v "$tool" >/dev/null || { echo "Install $tool first." >&2; exit 1; }
done
root=${HERMES_PILOT_DIR:-"${XDG_CACHE_HOME:-$HOME/.cache}/fabric-hermes"}
mkdir -p "$root"
root=$(cd "$root" && pwd)
checkout() {
  if ! git -C "$root/$1" rev-parse --verify HEAD >/dev/null 2>&1; then
    git init -q "$root/$1"
    git -C "$root/$1" fetch --depth=1 "https://github.com/$2.git" "$3"
    git -C "$root/$1" checkout -q --detach FETCH_HEAD
  fi
  test "$(git -C "$root/$1" rev-parse HEAD)" = "$3"
}
checkout hermes NousResearch/hermes-agent db230aed6d41b1bd3e48133980a7b491474c0bee
if [[ "$mode" == build ]]; then exec bash build-linux.sh "$root/hermes"; fi
checkout capsule EfeDurmaz16/capsule 8e823ef0c0563224eb2f03cc8b373582d8e3971f
(cd "$root/hermes" && UV_PROJECT_ENVIRONMENT=.venv314 uv sync --frozen --python 3.14 --no-dev)
if [[ "$mode" != live ]]; then
  export CAPSULE_CORE="$root/capsule/packages/core/src/artifact-manifest.ts"
else
(cd "$root/capsule" && pnpm --filter @capsule-sdk/core --filter @capsule-sdk/e2b --filter @capsule-sdk/daytona install --frozen-lockfile --ignore-scripts && pnpm --filter @capsule-sdk/core build)
(cd ../../sdk/typescript && bun install --frozen-lockfile && bun run build)
export CAPSULE_CORE="$root/capsule/packages/core/dist/index.js"
export CAPSULE_PI_DIR="$root/capsule/node_modules/.pnpm"
fi
exec "$root/hermes/.venv314/bin/python" session.py
