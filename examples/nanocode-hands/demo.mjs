// Trusted fixture only. No caller-supplied programs, images or paths.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtemp, readFile, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { capture, restore } from './checkpoint.mjs';
import { handPool, router } from './route.mjs';

const { local, createHandProvider } = await import(process.env.CAPSULE_PROVIDERS
  ? pathToFileURL(process.env.CAPSULE_PROVIDERS).href : '@capsule-sdk/ai/fleet');

// (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)
const moduleBytes = Buffer.from(
  '0061736d0100000001070160027f7f017f030201000707010361646400000a09010700200020016a0b', 'hex');
const file = 'add.wasm.br';
const receipt = { session: 'demo:build', epoch: 1, paths: [file] };
const created = [];
const removed = [];
const docker = (args, input) => execFileSync('docker', args, { input, timeout: 15000 }).toString().trim();

function pool(name, capability, open) {
  const provider = local({ capacity: 1, capabilities: [capability], async create({ sandboxId }) {
    const handle = await open();
    created.push(name);
    return { ...handle, id: sandboxId, async destroy() {
      await handle.destroy();
      removed.push(name);
    } };
  } });
  const size = 'default';
  const hands = createHandProvider({ provider, size, nanoUsdPerHour: 0 });
  return handPool({ name, provider, hands, size });
}

const host = pool('host', 'pack', async () => {
  const cwd = await mkdtemp(join(tmpdir(), 'fabric-pack-'));
  return {
    async pack(bytes) {
      execFileSync(process.execPath, ['-e', `
        const fs = require('node:fs');
        const data = require('node:zlib').brotliCompressSync(fs.readFileSync(0));
        fs.writeFileSync('add.wasm.br', data, { flag: 'wx' });
      `], { cwd, input: bytes, env: {}, timeout: 5000 });
      return capture({ ...receipt, get: path => readFile(join(cwd, path)) });
    },
    async destroy() {
      await rm(cwd, { recursive: true });
      await assert.rejects(stat(cwd), { code: 'ENOENT' });
    },
  };
});

const linux = pool('isolated', 'linux-offline', async () => {
  const id = docker(['run', '--pull=never', '--detach', '--network=none', '--read-only',
    '--user=65534:65534', '--cap-drop=ALL', '--security-opt=no-new-privileges',
    '--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=8m', '--pids-limit=64', '--memory=128m',
    '--rm', 'node:22-alpine', 'sleep', '60']);
  assert.match(id, /^[0-9a-f]{64}$/);
  const run = (script, input) => docker(['exec', '-i', id, 'node', '-e', script], input);
  return {
    put(path, bytes) {
      assert.equal(path, file);
      run("const fs=require('node:fs'); fs.writeFileSync('/tmp/add.wasm.br',fs.readFileSync(0),{flag:'wx'})", bytes);
    },
    verify() {
      return run(`
        const bytes = require('node:zlib').brotliDecompressSync(require('node:fs').readFileSync('/tmp/add.wasm.br'));
        const {add} = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports;
        console.log(process.platform, add(20,22));
      `);
    },
    async destroy() {
      docker(['rm', '-f', id]);
      assert.equal(docker(['ps','-aq','--no-trunc','--filter','id='+id]), '');
    },
  };
});

const allowed = new Set(['add', 'package', 'verify']);
const tools = new Map([
  ['add', { wasm: async () => (await WebAssembly.instantiate(moduleBytes)).instance.exports.add(20, 22) }],
  ['package', { requires: ['pack'], native: lease => lease.workspace.pack(moduleBytes) }],
  ['verify', { requires: ['linux-offline'], async native({ workspace }, saved) {
    await restore({ ...receipt, checkpoint: saved.checkpoint, digest: saved.digest,
      authorize: () => allowed.has('verify'), put: workspace.put });
    return workspace.verify();
  } }],
]);
const route = router({ tools, providers: [linux, host], maxConcurrency: 1, authorize: name => allowed.has(name) });
try {
  assert.equal(await route.run('add'), 42);
  assert.deepEqual(created, []);
  console.log('WASM returned 42 without starting a Hand');
  const saved = await route.run('package');
  assert.deepEqual(removed, ['host']);
  console.log('Native package saved, source removed', saved.digest);
  assert.equal(await route.run('verify', saved), 'linux 42');
  assert.deepEqual(created, ['host', 'isolated']);
  assert.deepEqual(removed, created);
  console.log('Verified the restored module in offline Linux, both Hands released');
} finally {
  await route.close();
}
