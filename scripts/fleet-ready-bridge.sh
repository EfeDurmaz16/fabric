#!/bin/sh
# Resolve the existing, trusted Capsule build without installing any package.
set -eu
test "$#" = 1 || { echo "usage: $0 BUILT_CAPSULE_CHECKOUT" >&2; exit 2; }
cd "$1"
pin=2de4a789614fd95c87a20404857ca8dfae684bb0
if [ "$(git rev-parse HEAD)" != "$pin" ] || ! git diff --quiet HEAD --; then
  echo "Expected clean Capsule revision $pin" >&2
  exit 1
fi
cd packages/bridge-worker
env -i PATH="$PATH" node --input-type=module <<'JS'
import { fileURLToPath } from 'node:url';
try {
  const bridge = import.meta.resolve('./dist/index.js');
  const sdk = import.meta.resolve('@vercel/sandbox');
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
