#!/bin/sh
# Copy the production closure of the pinned, already built pnpm checkout.
# No registry reads, install scripts, pnpm store links or workspace sources.
set -eu
test "$#" = 2 || { echo "usage: $0 BUILT_CAPSULE_CHECKOUT NEW_OUTPUT_DIRECTORY" >&2; exit 2; }
script=$(cd "$(dirname "$0")" && pwd -P)
"$script/fleet-ready-bridge.sh" "$1" >/dev/null
mkdir "$2"
out=$(cd "$2" && pwd -P)
cd "$1"
node --input-type=module - "$out" <<'JS'
import { cpSync, lstatSync, mkdirSync, readFileSync, realpathSync } from 'node:fs';
import { basename, dirname, join, relative } from 'node:path';

const output = process.argv[2];
const root = process.cwd();
const sources = new Map();
function install(source, target, name) {
  sources.set(target, source);
  const metadata = JSON.parse(readFileSync(join(source, 'package.json')));
  if (metadata.name !== name || Object.keys(metadata.optionalDependencies ?? {}).length
    || Object.keys(metadata.peerDependencies ?? {}).some(key => !metadata.peerDependenciesMeta?.[key]?.optional)) {
    throw Error('Review the dependency closure for ' + name);
  }
  const workspace = name.startsWith('@capsule-sdk/');
  const parent = workspace ? 'packages/' : 'node_modules/.pnpm/';
  if (!relative(root, source).startsWith(parent)) throw Error('Unexpected pnpm layout for ' + name);
  mkdirSync(target, { recursive: true });
  cpSync(source, target, {
    recursive: true,
    filter(file) {
      if (file === source) return true;
      if (basename(file) === 'node_modules') return false;
      if (workspace && !['package.json', 'dist', 'LICENSE'].includes(relative(source, file).split('/')[0])) return false;
      const entry = lstatSync(file);
      if (!entry.isDirectory() && !entry.isFile()) throw Error('Unexpected link or special file in ' + name);
      return true;
    },
  });
  // pnpm maps workspace dependencies inside the package and registry
  // dependencies alongside it in its virtual store. Keep different versions
  // nested so Node resolves each import with the original package version.
  const modules = workspace ? join(source, 'node_modules')
    : name.startsWith('@') ? dirname(dirname(source)) : dirname(source);
  const pending = [];
  for (const dep of Object.keys(metadata.dependencies ?? {}).sort()) {
    if (!/^(?:@[\w.-]+\/)?[\w-][\w.-]*$/.test(dep)) throw Error('Unexpected package name');
    const child = realpathSync(join(modules, dep));
    const top = join(output, 'node_modules', dep);
    // Resolve against directories already reserved by this package's
    // ancestors. A nested version can mask the top level one.
    let nearest;
    for (let dir = target; !nearest && dir !== dirname(output); dir = dirname(dir)) {
      nearest = sources.get(join(dir, 'node_modules', dep));
    }
    if (nearest === child) continue;
    const dest = nearest ? join(target, 'node_modules', dep) : top;
    sources.set(dest, child);
    pending.push([child, dest, dep]);
  }
  for (const entry of pending) install(...entry);
}
install(join(root, 'packages/bridge-worker'), output, '@capsule-sdk/bridge-worker');
JS
git rev-parse HEAD > "$out/REVISION"
