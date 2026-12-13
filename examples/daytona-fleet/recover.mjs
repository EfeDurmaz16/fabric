// One manifest, one live checkpoint and a prewarmed replacement.
// This is a fault experiment. The operator owns the two prepared worker leases.
import { fence, confirmCache } from './fence.mjs';
import assert from 'node:assert/strict';
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { closeSync, mkdirSync, openSync, readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { promisify } from 'node:util';

const exec = promisify(execFile);
// A direct sandbox GET can return 404 before a filtered list drops the record.
// Only wait on the exact released worker. Never delete by label.
export async function verifyReleasedWorker(client, worker, delay = sleep) {
  const key = worker.labels['fabric.lease'];
  assert.match(key, /^[a-f0-9]{64}$/);
  for (let poll = 1; poll <= 10; poll++) {
    const rows = await client.list({'fabric.lease': key});
    if (rows.length === 0) {
      assert.equal(await client.get(worker.id), null, 'Sandbox still present');
      return poll;
    }
    assert.ok(rows.length === 1 && rows[0].id === worker.id, 'Unexpected sandbox for lease');
    if (poll < 10) await delay(Math.min(200 * poll, 1500));
  }
  throw Error('Daytona lease still listed after deletion');
}

export const fixture = readFileSync(new URL('./turn.sh', import.meta.url));
export async function waitFor(label, get, timeout = 30000) {
  const until = Date.now() + timeout;
  do {
    const value = await get();
    if (value) return value;
    await sleep(100);
  } while (Date.now() < until);
  throw Error('Timeout waiting for ' + label);
}

export function processNode(binary, home, path = '/usr/bin:/bin') {
  const state = resolve(home, 'state');
  mkdirSync(state, { recursive: true, mode: 0o700 });
  const env = { PATH: path, HOME: home, FABRIC_HOME: state, FABRIC_LOG: 'info' };
  let daemon;
  async function cli(...args) {
    const res = await exec(binary, ['--json', ...args], { env, timeout: 20000, maxBuffer: 4096 * 1024 });
    return JSON.parse(res.stdout);
  }
  async function stop() {
    if (!daemon || daemon.exitCode !== null || daemon.signalCode) return;
    const ended = once(daemon, 'exit');
    daemon.kill();
    await ended;
  }
  async function start() {
    const log = openSync(resolve(home, 'daemon.log'), 'a', 0o600);
    daemon = spawn(binary, ['serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'],
      { env, stdio: ['ignore', log, log] });
    closeSync(log);
    return waitFor('node id', async () => {
      if (daemon.exitCode !== null) throw Error('Fabric daemon startup failed');
      try { return (await cli('node', 'id')).node; } catch { return null; }
    }, 8000);
  }
  return { cli, start, stop, state };
}

export async function bootstrap(root, binary) {
  const auth = processNode(binary, resolve(root, 'authority'));
  try { return (await auth.start()).node; } finally { await auth.stop(); }
}

export async function recover({ root, binary, primary, spare, mark, prefetchFrom }) {
  const auth = processNode(binary, resolve(root, 'authority'));
  const {cli, state} = auth;
  const file = name => resolve(root, name);
  try {
    const [a, b] = [primary.id, spare.id];
    assert.notEqual(a, b);
    for (const id of [a, b]) assert.match(id, /^fab1[a-z2-7]{52}$/);
    // The authority observes exit 42 only after the driver's exact-ID absence checks.
    const command = [process.execPath, file('stop-proof.cjs'), root, a];
    writeFileSync(file('stop-proof.cjs'), `const fs = require('node:fs');
const [root, expected, runner, job] = process.argv.slice(2);
if (runner !== expected || process.env.FABRIC_CAPSULE_VERIFIED_STOP !== '1') process.exit(1);
fs.writeFileSync(root + '/watching', job);
process.stdin.on('end', () => process.exit(1)).resume();
setInterval(() => {
  if (fs.existsSync(root + '/absent') && fs.readFileSync(root + '/absent','utf8') === job) process.exit(42);
}, 10);`);
    writeFileSync(resolve(state, 'authority.toml'), '[runner_slots]\n"' + a + '" = 1\n"' + b + '" = 1\n');
    writeFileSync(resolve(state, 'capsule-pool.toml'), 'command = ' + JSON.stringify(command)
      + '\nttl_ms = 360000\nverified_provider_stop = true\nprewarmed_replacements = ["' + b + '"]\n'
      + (prefetchFrom ? 'prefetch_checkpoints = true\nprestop_model_fence = true\n' : '')
      + '[routes]\n"' + a + '" = "' + b + '"\n');
    const me = await auth.start();
    if (prefetchFrom) assert.equal(me.node, prefetchFrom);
    for (const peer of [primary, spare]) {
      await peer.pair(me.node);
      await cli('node', 'add', peer.id, '127.0.0.1:' + peer.port);
      const t = Date.now();
      const pong = (await cli('node', 'ping', peer.id)).node;
      assert.equal(pong.node, peer.id);
      assert.equal(pong.wire, 'tcp_tls');
      mark('paired', { ...pong, dial_and_ping_ms: Date.now() - t });
    }
    mkdirSync(file('input'));
    writeFileSync(file('input/base.txt'), 'daytona');
    const base = (await cli('managed', 'import', file('input'))).snapshot.snapshot;
    writeFileSync(file('fleet.toml'), 'version = 1\noperation_key = "daytona-test"\nbase = "' + base +
      '"\nharness = "codex"\ngoals = ["proof"]\n[[capsule]]\ngoal_index = 0\nprimary = "' + a + '"\nreplay_safe = true\n');
    const submitted = Date.now();
    const {jobs} = await cli('run', file('fleet.toml'));
    assert.equal(jobs.length, 1);
    const job = jobs[0];
    mark('submitted', {job, base});
    const attempts = async () => (await cli('inspect', job)).inspection.attempts;
    const first = await waitFor('running on A', async () => {
      const [one] = await attempts();
      return one?.status === 'running' && one;
    });
    assert.equal(first.node, a);
    assert.equal(first.initial_checkpoint, base);
    assert.equal(readFileSync(file('watching'), 'utf8'), job);
    const digest = await waitFor('protected file on A', () => primary.proof(false));
    assert.match(digest, /^[a-f0-9]{64}$/);
    const requested = Date.now();
    await cli('managed', 'checkpoint', job, '--operation-key', 'one-cut');
    const ack = await waitFor('checkpoint acceptance', async () =>
      (await cli('audit','export')).records.find(r => r.job === job && r.kind === 'checkpoint_acknowledged'));
    const cut = await waitFor('matching acknowledgement in authority log', () => {
      const line = readFileSync(file('authority/daemon.log'), 'utf8').split('\n').find(row =>
        row.includes('acknowledged a checkpoint') && row.includes('job=' + job) && row.includes('attempt=' + first.attempt));
      return line?.match(/snapshot=([a-f0-9]{64})/)?.[1];
    });
    assert.match(cut, /^[a-f0-9]{64}$/);
    assert.notEqual(cut, base);
    mark('ack', {job, snapshot:cut, digest, at_ms:ack.at_ms, requested, bytes:262144});
    await primary.dirty();
    const early = prefetchFrom && await fence({root,state,job,first,primary,spare,cut,mark,waitFor,cli});
    const fault = early?.fault ?? Date.now();
    const release = async () => {
      mark('releaseStarted', {job});
      await primary.release();
      const verified = Date.now();
      writeFileSync(file('absent'), job, {flag:'wx'});
      mark('absent', {verified});
      return verified;
    };
    let verified;
    if (primary.link) {
      const active = await waitFor('replacement running before healing', async () => {
        const second = (await attempts())[1];
        return second?.first_running_ms && second;
      },5000);
      assert.equal(active.node,b);
      assert.equal(active.initial_checkpoint,cut);
      await primary.lateResult();
      mark('staleResult',{job,attempt:first.attempt,running_ms:active.first_running_ms});
    } else if (primary.crash) {
      assert.ok(early?.kind, 'No confirmed disconnect');
    } else if (early) {
      await primary.stale();
      const running = await waitFor('B running while A is alive', async () => {
        const second = (await attempts())[1];
        return second?.first_running_ms && second;
      });
      assert.equal(running.node,b);
      assert.equal(running.initial_checkpoint,cut);
      assert.equal(await primary.isolated(),true);
      mark('overlap',{job, primary_alive:true, replacement_running_ms:running.first_running_ms});
      const rejected = await primary.refusal(first.attempt);
      mark('lateWrite', {job, rejected});
      verified = await release();
      assert.ok(rejected, 'No explicit old-grant refusal');
    } else {
      mark('fault', {fault});
      verified = await release();
    }
    const [prev, next] = await waitFor('completed replacement', async () => {
      const rows = await attempts();
      if (rows[1] && ['failed','cancelled','unknown'].includes(rows[1].status)) throw Error('B ' + rows[1].status);
      return rows[1]?.status === 'succeeded' && rows;
    }, 75000);
    mark('attempts', {prev, next});
    assert.equal(prev.status, 'superseded');
    assert.equal(next.node, b);
    assert.equal(next.generation, 2);
    assert.notEqual(prev.attempt, next.attempt);
    assert.equal(next.initial_checkpoint, cut);
    assert.equal(await spare.proof(true), digest);
    if (primary.link) {
      const healed = primary.link.resume();
      assert.ok(healed.toWorker && healed.toAuthority && next.ended_ms <= healed.at);
      const pongs = await Promise.all(early.late);
      assert.ok(pongs.every(ms=>ms >= healed.at));
      const refused = await waitFor('specific completion refused on A',() =>
        readFileSync(file('authority/daemon.log'),'utf8').split('\n').find(line =>
          line.includes('completion report refused') && line.includes('job='+job)
          && line.includes('attempt='+first.attempt) && line.includes('reason=Superseded')),4000);
      primary.link.check();
      assert.deepEqual(await attempts(),[prev,next]);
      assert.equal(await spare.proof(true),digest);
      mark('healed',{job,...healed,pongs,refused,winner:next.attempt});
    }
    const phases = await spare.phases();
    if (early) {
      assert.ok(next.granted_ms >= fault);
      if (primary.crash || primary.link) assert.ok(next.granted_ms >= early.at);
      else assert.ok(next.first_running_ms < verified);
      confirmCache(phases);
    } else assert.ok(next.first_running_ms >= verified && next.granted_ms >= verified);
    const result = { job, base, cut, digest, prev, next, phases_us: phases,
      submit_to_running_ms: first.first_running_ms - submitted,
      cut_to_ack_ms: ack.at_ms - requested,
      ...(primary.crash || primary.link ? { prefetch_ms:early.prefetch_ms, loss_signal:early.kind,
        detection_ms:early.at - fault, signal_to_fence_ms:early.fenced - early.at,
        fence_to_grant_ms:next.granted_ms - early.fenced, signal_to_running_ms:next.first_running_ms - early.at }
        : early ? { prefetch_ms:early.prefetch_ms, fence_ms:early.fenced - fault,
        fault_to_grant_ms:next.granted_ms - fault, running_before_absence_ms:verified - next.first_running_ms }
        : {deletion_check_ms:verified - fault, verified_to_grant_ms:next.granted_ms - verified,
          verified_to_running_ms:next.first_running_ms - verified}),
      grant_to_running_ms: next.first_running_ms - next.granted_ms,
      fault_to_running_ms: next.first_running_ms - fault };
    mark('verified', result);
    return result;
  } finally {
    await auth.stop();
  }
}
