// Explicitly paid proof. No provider key is sent to either guest or the local Fabric daemon.
import { partitionLink } from './partition.mjs';
import assert from 'node:assert/strict';
import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { randomUUID, createHash } from 'node:crypto';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { openDaytonaBridge } from '../../scripts/capsule_daytona_transport.mjs';
import { workerDir } from '../../scripts/daytona_snapshot.mjs';
import { bootstrap, fixture, recover, verifyReleasedWorker, waitFor } from './recover.mjs';

process.umask(0o077);
const [flag, capsule, binaryPath, snapshotPath, out] = process.argv.slice(2);
const history = flag === '--live-two-adaptive' ? [] : undefined;
const partition = !!history || flag === '--live-two-partition';
const loss = flag === '--live-two-loss';
const early = partition || loss || flag === '--live-two-fenced';
assert.ok((early || flag === '--live-two') && out && process.env.DAYTONA_API_KEY,
  'Expected --live-two CAPSULE_DIR FABRIC_BIN SNAPSHOT_JSON NEW_RUN_DIR and DAYTONA_API_KEY');
const root = resolve(out);
const snapshot = JSON.parse(readFileSync(snapshotPath));
const binary = resolve(binaryPath);
const apiKey = process.env.DAYTONA_API_KEY;
delete process.env.DAYTONA_API_KEY;
assert.match(snapshot.name, /^fabric-worker-[a-f0-9]{24}$/);
assert.equal(snapshot.regionId, 'eu');
for (const key of ['sha256','relay']) assert.match(snapshot[key], /^[a-f0-9]{64}$/);
assert.equal(snapshot.relay, createHash('sha256').update(
  readFileSync(new URL('../../scripts/capsule_vercel_guest.mjs', import.meta.url))).digest('hex'));
const load = name => import(pathToFileURL(resolve(capsule,'packages',name,'dist/index.js')));
const {daytonaWorkerClient} = await load('daytona');
const {daytonaWorkerPool} = await load('bridge-worker');
const client = daytonaWorkerClient({apiKey, target:'eu', ttlMinutes:10, autoStopInterval:5,...(early && {networkBlockAll:true})});
mkdirSync(root, {mode:0o700});
const pool = daytonaWorkerPool({owner:'fabric-recovery', statePath:resolve(root,'pool.sqlite'),client});
const cleanup = [];
function mark(event, data) {
  const line = JSON.stringify({event,time:Date.now(), ...data});
  appendFileSync(resolve(root,'events.jsonl'), line+'\n');
  console.log(line);
}
function reason(e) {
  return String(e.message).replaceAll(apiKey,'[secret]').replace(/https?:\/\/\S+/g,'[url]').slice(0,250);
}

async function lease(role) {
  const request = {lease:randomUUID(),snapshot:snapshot.name,target:'eu',requestedAtMs:Date.now(),ttlMs:600000};
  writeFileSync(resolve(root, role+'.json'), JSON.stringify(request), {flag:'wx'});
  let link, bridge, released = false, worker;
  async function release() {
    if (released) return;
    const t = Date.now();
    const status = await pool.release(request);
    assert.equal(status.status,'absent');
    if (worker) assert.equal(status.id, worker.id);
    assert.equal(await client.get(status.id), null);
    released = true;
    mark('deleted',{role,id:status.id,proof:'exact ID 404',elapsed_ms:Date.now()-t});
  }
  cleanup.push(async () => {
    try {
      await release();
      if (worker) {
        const polls = await verifyReleasedWorker(client,worker);
        mark('cleanup',{role,remaining:0,polls,stats:bridge?.stats});
      }
    } finally { link?.close(); await bridge?.close(); }
  });
  const start = Date.now();
  worker = await pool.ensure(request);
  mark('started',{role,id:worker.id,snapshot:worker.snapshot,region:worker.target,private:worker.public===false,
    elapsed_ms:Date.now()-start,expires:worker.autoDestroyAt});
  assert.equal(worker.target,'eu');
  assert.equal(worker.public,false);
  assert.equal(worker.snapshot,snapshot.name);
  assert.equal(worker.autoDeleteInterval,0);
  assert.ok(Date.parse(worker.autoDestroyAt) <= Date.now()+610000);
  const sandbox = await client.sandbox(worker.id,snapshot.name);
  const p = sandbox.process;
  const dir = '/tmp/fabric-' + request.lease;
  async function shell(command) {
    const r = await p.executeCommand(command,undefined,undefined,15);
    if(r.exitCode !== 0) throw Error(role + ' guest command exited ' + r.exitCode + ': ' + r.result.slice(0,120));
    return r.result.trim();
  }
  const check = await shell('cd ' + workerDir + ' && echo "' + snapshot.sha256 +
    '  fabric" | sha256sum -c - && echo "' + snapshot.relay +
    '  relay.mjs" | sha256sum -c - && ./fabric --version && mkdir -m 700 ' + dir);
  assert.ok(check.includes('fabric: OK') && check.includes('relay.mjs: OK'));
  mark('verifiedImage',{role,check});
  // The fixture lives outside the snapshot. No job data is staged in B.
  await sandbox.fs.uploadFile(fixture, dir + '/codex', 15);
  const base = dir;
  return async function prepare(index, prefetchFrom, dropSandbox) {
    const roundStart = Date.now();
    const dir = base + '/r' + index;
    const pre = 'cd ' + dir + ' && export FABRIC_LOG=info FABRIC_HOME=' + dir + '/state HOME=' + dir +
      ' PATH=' + dir + ':' + workerDir + ':/usr/local/bin:/usr/bin:/bin && ';
    await shell('mkdir -m 700 '+dir+' && cp '+base+'/codex '+dir+'/codex && '+
      pre+'chmod 700 codex && mkdir -m 700 state' + (role==='A' ? ' && touch primary' : ''));
    if (early && !loss && role === 'A') await shell(pre+'touch probe-stale');
    if (early && role === 'B') {
      assert.match(prefetchFrom, /^fab1[a-z2-7]{52}$/);
      await shell(pre+'umask 077 && echo ' + prefetchFrom + ' > state/checkpoint-prefetch-from');
    }
    const session = 'run' + role + index;
    await p.createSession(session);
    await p.executeSessionCommand(session,{command:pre+
      "sh -c 'echo $$ > pid && exec fabric serve --listen 127.0.0.1:0 --wire tcp-tls >daemon.log 2>&1'",runAsync:true});
    const remote = await waitFor('guest ready',async () => {
      const info = await shell(pre+'if test -S state/fabric.sock; then fabric --json node id; fi');
      return info && JSON.parse(info).node;
    },12000);
    assert.match(remote.listen,/^127\.0\.0\.1:\d+$/);
    bridge = await openDaytonaBridge({sandbox,guestScript:workerDir+'/relay.mjs',guestPort:Number(remote.listen.split(':')[1])});
    mark('workerReady',{role,node:remote.node,elapsed_ms:Date.now()-(loss || partition ? roundStart : start)});
    if (partition && role === 'A') link = await partitionLink(bridge.port);
    const signal = sig => shell(pre + 'pid=$(cat pid) && test "$pid" -gt 1 && ' +
      'test "$(readlink /proc/$pid/exe)" = ' + workerDir + '/fabric && ' +
      'test "$(readlink /proc/$pid/cwd)" = ' + dir + ' && kill -' + sig + ' "$pid"');
    return {
      link, history, phase:(index * 47) % 125,
      disconnected:bridge.disconnected,
      ...(loss && role === 'A' && {crash:dropSandbox ? release : () => signal('KILL')}),
      async finish() {
        link?.close();
        await bridge.close();
        if (partition || role === 'B') await signal('TERM');
        else if (!dropSandbox) await shell(pre +
          'task=$(cat task-pid) && test "$task" -gt 1 && ' +
          'if kill -0 "$task" 2>/dev/null; then ' +
          'test "$(readlink /proc/$task/exe)" = "$(readlink -f /bin/sleep)" && ' +
          'test "$(readlink /proc/$task/cwd)" = "$(cat work)" && kill -TERM "$task"; fi');
      },
      id:remote.node, sandbox:worker.id, port:link?.port ?? bridge.port, release,
      pair:key=>shell(pre+'fabric node add '+key),
      async proof(final) {
        const name = final ? 'result.bin' : 'protected.bin';
        return shell(pre+'if test -f work; then cd "$(cat work)" && test ! -e after-cut && sha256sum ' + name +
          " | cut -d ' ' -f1; fi");
      },
      dirty:()=>shell(pre+'cd "$(cat work)" && printf lost > after-cut && test -s after-cut'),
      async isolated() {
        const current = await client.get(worker.id);
        const blocked = current?.state === 'started' && current.networkBlockAll === true
          && current.public === false && current.name === worker.name
          && current.labels['capsule.worker-lease'] === worker.labels['capsule.worker-lease'];
        mark('isolationReadback',{role,blocked});
        return blocked;
      },
      async lateResult() {
        await shell(pre+'kill -0 "$(cat pid)" && timeout 1 sh -c \'echo release > release\'');
        await waitFor('stale output on A',()=>shell(pre+
          'cd "$(cat work)" && if test -f result.bin && test "$(cat result.bin)" = stale; then echo stale; fi'),3000);
      },
      stale:()=>shell(pre+"timeout 1 sh -c 'echo release > release'"),
      async refusal(attempt) {
        assert.match(attempt,/^[0-9A-Z]{26}$/);
        const message = await waitFor('superseded report',()=>shell(pre+
          "grep -F 'a report was refused attempt="+attempt+" reason=Superseded' daemon.log | tail -1"),5000);
        mark('runnerRefusal',{role,attempt,message});
        return true;
      },
      async phases() {
        const lines = await shell(pre+"grep 'managed runner phase' daemon.log | tail -30");
        const result = {};
        for (const line of lines.split('\n')) {
          const match = line.match(/generation=2 .*?phase="?([a-z_]+)"? elapsed_us=(\d+)/);
          if (match) result[match[1]] = Number(match[2]);
        }
        return result;
      }
    };
  };
}

let failed = false;
try {
  const limit = Date.now() + 480000;
  const getA = await lease('A');
  const getB = await lease('B');
  const count = partition ? 30 : loss ? 31 : 1;
  for (let index = 1; index <= count; index++) {
    assert.ok(Date.now() < limit, 'Reserve time for cleanup');
    const drop = loss && index === count;
    const run = loss || partition ? resolve(root,'r' + index) : root;
    const mode = partition ? 'partition' : drop ? 'sandbox' : loss ? 'process' : flag;
    const log = (event,data) => mark(event,{index,mode,...data});
    log('round',{});
    const prefetchFrom = early && await bootstrap(run,binary);
    const primary = await getA(index,prefetchFrom,drop);
    const spare = await getB(index,prefetchFrom,false);
    assert.notEqual(primary.sandbox,spare.sandbox);
    await recover({root:run,binary,primary,spare,mark:log,prefetchFrom});
    if (loss || partition) await Promise.all([primary.finish(),spare.finish()]);
  }
} catch(e) {
  mark('error',{message:reason(e),where:e.stack?.split('\n').find(s=>s.includes('.mjs:'))?.trim()});
  failed=true;
} finally {
  for(const cleanupWorker of cleanup) {
    try { await cleanupWorker(); }
    catch(e) { failed=true; mark('cleanupError',{message:reason(e)}); }
  }
  pool.close();
}
process.exit(failed ? 1 : 0);
