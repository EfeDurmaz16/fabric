import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const base = 'node:24-bookworm@sha256:2d5b39aa633d9bf2eab1c6fcff0d76f19f9780a26a51b2619f7c7c65abbacb3d';
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
export const workerDir = '/opt/fabric';
export function describeWorker(linuxBinary, expected) {
  assert.match(expected, /^[a-f0-9]{64}$/);
  const binary = readFileSync(linuxBinary);
  assert.equal(hash(binary), expected, 'Unexpected worker binary');
  assert.ok(binary.subarray(0, 6).equals(Buffer.from('7f454c460201', 'hex')) &&
    binary.readUInt16LE(18) === 62, 'Expected Linux amd64');
  const guest = readFileSync(new URL('./capsule_vercel_guest.mjs', import.meta.url));
  const relay = hash(guest);
  const recipe = hash(JSON.stringify([base, expected, relay, 'v1']));
  return { binary, guest, relay, sha256: expected, name: 'fabric-worker-' + recipe.slice(0, 24) };
}

export async function buildSnapshot({ capsule, linuxBinary, expected, apiKey, target = 'eu' }) {
  assert.ok(apiKey);
  const worker = describeWorker(linuxBinary, expected);
  const { Daytona, Image } = createRequire(resolve(capsule, 'packages/daytona/package.json'))('@daytona/sdk');
  const day = new Daytona({ apiUrl: 'https://app.daytona.io/api', apiKey, target, requestTimeoutMs: 30000 });
  const spec = { name: worker.name, regionId: target, resources: { cpu: 1, memory: 1, disk: 5 } };
  const dir = mkdtempSync(resolve(tmpdir(), 'fabric-image-'));
  const cwd = process.cwd();
  try {
    // The SDK uses the file path as its COPY source. Never upload a checkout.
    process.chdir(dir);
    writeFileSync('fabric', worker.binary);
    writeFileSync('relay.mjs', worker.guest);
    const image = Image.base(base)
      .addLocalFile('fabric', workerDir + '/fabric')
      .addLocalFile('relay.mjs', workerDir + '/relay.mjs')
      .runCommands('cd ' + workerDir + ' && chmod 755 fabric && chmod 644 relay.mjs && ' +
        "echo '" + expected + "  fabric' | sha256sum -c - && echo '" + worker.relay +
        "  relay.mjs' | sha256sum -c - && ./fabric --version && node --version && git --version")
      .entrypoint(['/bin/sleep', 'infinity']);
    const started = performance.now();
    const result = await day.snapshot.create({ ...spec, image }, { timeout: 240 });
    const check = await day.snapshot.get(result.id);
    assert.equal(check.id, result.id);
    assert.equal(check.name, worker.name);
    assert.equal(check.state, 'active');
    return { ...spec, id: check.id, state: check.state, sha256: expected, relay: worker.relay,
      base, build_ms: Math.round(performance.now() - started) };
  } finally {
    process.chdir(cwd);
    rmSync(dir, { recursive: true, force: true });
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [capsule, linuxBinary, expected] = process.argv.slice(2);
  buildSnapshot({ capsule, linuxBinary, expected, apiKey: process.env.DAYTONA_API_KEY })
    .then(result => console.log(JSON.stringify(result)))
    .catch(error => {
      console.error(String(error.message).replaceAll(process.env.DAYTONA_API_KEY || 'N/A', '[secret]')
        .replace(/https?:\/\/\S+/g, '[url]').slice(0, 350));
      process.exitCode = 1;
    });
}
