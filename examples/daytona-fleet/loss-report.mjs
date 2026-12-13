// Recompute timings from the operator clock and Fabric authority on the same host.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

export function distribution(values) {
  assert.ok(values.length && values.every(x => Number.isSafeInteger(x) && x >= 0));
  const sorted = [...values].sort((a,b)=>a-b);
  const rank = p => sorted[Math.ceil(p * sorted.length) - 1];
  return {p50:rank(0.50), p95:rank(0.95), max:sorted.at(-1)};
}

const fields = ['detection_ms', 'signal_to_fence_ms', 'fence_to_grant_ms', 'grant_to_running_ms',
  'signal_to_running_ms', 'fault_to_running_ms', 'prefetch_ms', 'cut_to_ack_ms'];

export function summarize(events) {
  assert.ok(!events.some(e=>['error','cleanupError'].includes(e.event)), 'Run failed');
  const rows = name => events.filter(e=>e.event===name);
  const attempts = rows('round');
  const results = rows('verified');
  assert.equal(attempts.length,31);
  assert.equal(results.length,31);
  for (const key of ['job','cut','digest','index']) {
    assert.equal(new Set(results.map(r=>r[key])).size,31, 'Duplicate ' + key);
  }
  for (const [i,r] of results.entries()) {
    assert.equal(r.index,i+1);
    assert.equal(r.mode,i===30 ? 'sandbox' : 'process');
    assert.equal(r.index, attempts[i].index);
    assert.equal(r.mode,attempts[i].mode);
    assert.equal(r.loss_signal === 'guest_eof' || r.loss_signal === 'pty_closed',true);
    assert.ok(Number.isFinite(r.phases_us.checkpoint_check) && Number.isFinite(r.phases_us.workspace_restore));
    assert.ok(!('checkpoint_fetch' in r.phases_us) && !('checkpoint_data_fetch' in r.phases_us));
    const one = name => {
      const matches = rows(name).filter(e=>e.index===r.index && e.job===r.job);
      assert.equal(matches.length,1,name);
      return matches[0];
    };
    const loss = one('disconnected');
    assert.ok(one('guarded').pending_blocked && loss.model_admission_denied);
    assert.equal(r.prev.status,'superseded');
    assert.equal(r.next.status,'succeeded');
    assert.equal(r.next.generation,2);
    assert.equal(r.prev.task,r.next.task);
    assert.notEqual(r.prev.node,r.next.node);
    assert.equal(r.cut,one('ack').snapshot);
    assert.equal(r.cut,one('prefetched').cut);
    assert.equal(one('prefetched').target,r.next.node);
    assert.equal(r.cut,r.next.initial_checkpoint);
    assert.equal(r.digest,one('ack').digest);
    assert.equal(r.loss_signal,loss.kind);
    assert.ok(one('prefetched').time <= loss.fault && loss.fault <= loss.at && loss.at <= loss.fenced);
    assert.ok(loss.fenced <= r.next.granted_ms && r.next.granted_ms <= r.next.first_running_ms);
    assert.equal(r.detection_ms,loss.at-loss.fault);
    assert.equal(r.signal_to_fence_ms,loss.fenced-loss.at);
    assert.equal(r.fence_to_grant_ms,r.next.granted_ms-loss.fenced);
    assert.equal(r.grant_to_running_ms,r.next.first_running_ms-r.next.granted_ms);
    assert.equal(r.signal_to_running_ms,r.next.first_running_ms-loss.at);
    assert.equal(r.fault_to_running_ms,r.next.first_running_ms-loss.fault);
  }
  const workers = rows('started');
  assert.equal(workers.length,2);
  assert.notEqual(workers[0].id,workers[1].id);
  for (const worker of workers) {
    assert.ok(rows('deleted').some(e=>e.id===worker.id && e.proof==='exact ID 404'));
    assert.ok(rows('cleanup').some(e=>e.role===worker.role && e.remaining===0));
  }
  const processLoss = results.slice(0,30);
  return {
    method:'nearest rank', samples:processLoss.length,
    subsecond:processLoss.filter(r=>r.fault_to_running_ms<1000).length,
    process:Object.fromEntries(fields.map(k=>[k,distribution(processLoss.map(r=>r[k]))])),
    sandbox:Object.fromEntries(fields.map(k=>[k,results.at(-1)[k]]))
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const events = readFileSync(process.argv[2],'utf8').trim().split('\n').map(JSON.parse);
  console.log(JSON.stringify(summarize(events), null, 2));
}
