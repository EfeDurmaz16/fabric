#!/bin/sh
# Resolve the existing, trusted Capsule build without installing any package.
set -eu
pin=d3faa485eb1df174724aa6959818b0a4305005da
case "$#" in
  0)
    cd "$(dirname "$0")/capsule"
    test "$(cat REVISION)" = "$pin" || { echo "Expected bundled Capsule revision $pin" >&2; exit 1; }
    ;;
  1)
    cd "$1"
    if [ "$(git rev-parse HEAD)" != "$pin" ] || ! git diff --quiet HEAD --; then
      echo "Expected clean Capsule revision $pin" >&2
      exit 1
    fi
    cd packages/bridge-worker
    ;;
  *) echo "usage: $0 [BUILT_CAPSULE_CHECKOUT]" >&2; exit 2 ;;
esac
env -i PATH="$PATH" ARG_COUNT="$#" node --input-type=module <<'JS'
import { fileURLToPath } from 'node:url';
try {
  const bridge = import.meta.resolve('./dist/index.js');
  const sdk = import.meta.resolve('@vercel/sandbox');
  if (process.env.ARG_COUNT === '0' && !fileURLToPath(sdk).startsWith(process.cwd() + '/node_modules/')) throw Error();
  if (typeof (await import(bridge)).vercelWorkerPool !== 'function'
      || typeof (await import(sdk)).Sandbox !== 'function') throw Error();
  console.log(JSON.stringify({
    capsuleBridgeEntry: fileURLToPath(bridge),
    sandboxSdkEntry: fileURLToPath(sdk),
  }));
} catch {
  console.error('Check the built Capsule bridge and its pinned Sandbox SDK.');
  process.exitCode = 1;
}
JS
