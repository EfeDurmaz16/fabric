// Recompute timings from the operator clock and Fabric authority on the same host.
import { deadline, score } from './partition.mjs';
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
  const partition = attempts[0]?.mode === 'partition';
  const count = partition ? 30 : 31;
  assert.equal(attempts.length,count);
  assert.equal(results.length,count);
  for (const key of ['job','cut','digest','index']) {
    assert.equal(new Set(results.map(r=>r[key])).size,count, 'Duplicate ' + key);
  }
  for (const [i,r] of results.entries()) {
    assert.equal(r.index,i+1);
    assert.equal(r.mode,partition ? 'partition' : i===30 ? 'sandbox' : 'process');
    assert.equal(r.index, attempts[i].index);
    assert.equal(r.mode,attempts[i].mode);
    if (!partition) assert.ok(['guest_eof','pty_closed'].includes(r.loss_signal));
    assert.ok(Number.isFinite(r.phases_us.checkpoint_check) && Number.isFinite(r.phases_us.workspace_restore));
    assert.ok(!('checkpoint_fetch' in r.phases_us) && !('checkpoint_data_fetch' in r.phases_us));
    const one = name => {
      const matches = rows(name).filter(e=>e.index===r.index && e.job===r.job);
      assert.equal(matches.length,1,name);
      return matches[0];
    };
    const loss = one(partition ? 'silent' : 'disconnected');
    if (partition) verifyHeal(r,loss,one('staleResult'),one('healed'));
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
    assert.equal(r.loss_signal,partition ? 'silent' : loss.kind);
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
  const repeated = results.slice(0,30);
  const metrics = Object.fromEntries(fields.map(k=>[k,distribution(repeated.map(r=>r[k]))]));
  const common = {method:'nearest rank', samples:repeated.length,
    subsecond:repeated.filter(r=>r.fault_to_running_ms<1000).length};
  if (rows('control').length) {
    assert.ok(partition);
    common.control = summarizeControls(rows('control'),rows('silent'));
  }
  if (partition) return {...common,partition:metrics,stale_refusals:rows('healed').length};
  return {...common,process:metrics,sandbox:Object.fromEntries(fields.map(k=>[k,results.at(-1)[k]]))};
}

export function summarizeControls(controls, stalls) {
  assert.equal(controls.length,stalls.length);
  const history = [], wire = [];
  for (const [i,window] of controls.entries()) {
    const stall = stalls[i];
    assert.equal(window.job,stall.job);
    assert.equal(window.index,stall.index);
    assert.equal(window.samples.length,10);
    assert.deepEqual(score(window.samples,180),window.fixed);
    assert.deepEqual(score(window.samples),window.adaptive);
    const byCompletion = [...window.samples].sort((a,b)=>a.completed-b.completed);
    for (const sample of byCompletion) {
      assert.ok(sample.completed <= stall.fault);
      history.push(sample.completed-sample.start);
      wire.push(sample.rtt);
    }
    assert.equal(deadline(history),stall.budget_ms);
  }
  const totals = key=>({
    misses:controls.reduce((n,c)=>n+c[key].misses,0),
    windows_with_alerts:controls.filter(c=>c[key].alerts>0).length
  });
  return {windows:controls.length, probes:history.length, fixed:totals('fixed'),
    adaptive:totals('adaptive'), rtt_ms:distribution(wire), elapsed_ms:distribution(history),
    stall_budget_ms:distribution(stalls.map(s=>s.budget_ms))};
}

export function verifyHeal(r,loss,stale,heal) {
  assert.ok(loss.samples.length>=3);
  assert.ok(loss.samples.slice(-3).every(p=>p.completed===null));
  assert.equal(stale.attempt,r.prev.attempt);
  assert.ok(stale.time >= r.next.first_running_ms && stale.time < heal.at);
  assert.ok(heal.toAuthority>0 && heal.toWorker>0);
  assert.ok(heal.at>=r.next.ended_ms);
  assert.equal(heal.pongs.length,3);
  assert.ok(heal.pongs.every(t=>t>=heal.at && t<=heal.time));
  assert.ok(heal.refused.includes('completion report refused job='+r.job+' attempt='+r.prev.attempt+' '));
  assert.ok(heal.refused.includes('reason=Superseded'));
  assert.equal(heal.winner,r.next.attempt);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const events = readFileSync(process.argv[2],'utf8').trim().split('\n').map(JSON.parse);
  console.log(JSON.stringify(summarize(events), null, 2));
}
