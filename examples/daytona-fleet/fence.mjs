import {partitionTrial} from './partition.mjs';
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';
import { resolve } from 'node:path';
import { createModelGateIpc } from '../../scripts/vercel-model-gate/model-gate-ipc.mjs';

// Arm the gate while A is still reachable. Only use for this isolated,
// credential-free fixture. A real model would also need a restricted gateway.
export async function fence({ root, state, job, first, primary, spare, cut, mark, waitFor, cli }) {
  const binding = { job, node: primary.id, operation: first.granted_by, attempt: first.attempt };
  const offered = await waitFor('exact prefetch on spare', () =>
    readFileSync(resolve(root, 'authority/daemon.log'), 'utf8').split('\n').find(line =>
      line.includes('recovery checkpoint prefetched') && line.includes('job=' + job)
      && line.includes('attempt=' + first.attempt) && line.includes('snapshot=' + cut)
      && line.includes('target=' + spare.id)), 8500);
  const prefetch_ms = Number(offered.match(/elapsed_ms=(\d+)/)[1]);
  mark('prefetched', { job, cut, target: spare.id, prefetch_ms });
  const gate = createModelGateIpc({socketPath:resolve(state,'model-gate.sock')});
  const digest = randomBytes(32).toString('hex');
  const probe = () => ({credentialHash:digest, requestId:randomBytes(16).toString('hex')});
  assert.equal(await gate.register({...binding,digest}), true);
  // Leave room for the old runner to submit a real stale result before its
  // next 2 s heartbeat learns of revocation. Report any fixture delay separately.
  const offset = (Date.now() - first.first_running_ms) % 2000;
  if (!primary.crash && !primary.link && offset > 1100) {
    mark('probeSetup', {delay_ms:2100 - offset});
    await sleep(2100 - offset);
  }
  assert.equal(await primary.isolated(), true, 'Missing private, outbound-blocked worker');
  const marker = resolve(state,'capsule-pool.leases',primary.id + '.' + first.granted_by + '.model-gateway-only');
  writeFileSync(marker, job + '\n', {mode:0o600, flag:'wx'});
  // A synthetic model reservation must block takeover even with a complete spare.
  const pending = probe();
  assert.equal(await gate.authorize(pending), true);
  assert.equal(await gate.fence(binding), false);
  assert.equal(await gate.complete(pending), true);
  mark('guarded', {job, pending_blocked:true});
  if (primary.link) {
    return {prefetch_ms,...await partitionTrial({cli,primary,first,job,gate,binding,probe,mark})};
  }
  if (primary.crash) {
    // Even an idle grant cannot be retired through this path while connected.
    assert.equal(await gate.fenceDisconnected(binding), false);
    const lost = recoverOnLoss(primary.disconnected, gate, binding);
    const fault = Date.now();
    const [receipt] = await Promise.all([lost, primary.crash()]);
    assert.ok(receipt.at >= fault, 'connection lost before fault injection');
    assert.equal(await gate.authorize(probe()), false, 'Retired credential admitted');
    mark('disconnected', {job, fault, ...receipt, model_admission_denied:true});
    return { fault, ...receipt, prefetch_ms };
  }
  const fault = Date.now();
  assert.equal(await gate.fence(binding), true, 'Cannot retire this grant');
  const fenced = Date.now();
  assert.equal(await gate.authorize(probe()), false, 'Retired credential admitted');
  mark('fenced', {job, fault, fenced, model_admission_denied:true});
  return { fault, fenced, prefetch_ms };
}

export function confirmCache(phases) {
  assert.ok(Number.isFinite(phases.checkpoint_check) && Number.isFinite(phases.workspace_restore),
    'No recovery phase evidence');
  assert.ok(!('checkpoint_fetch' in phases) && !('checkpoint_data_fetch' in phases),
    'Replacement fetched the checkpoint on demand');
}

// Only the remote transport can wake this path. Never use the injector's
// completion or a timer as evidence that the peer has disconnected.
export async function recoverOnLoss(disconnected, gate, binding) {
  const deadline = new AbortController();
  try {
    const {kind, at} = await Promise.race([
      disconnected,
      sleep(15000, null, { signal:deadline.signal }).then(() => { throw Error('No transport loss'); })
    ]);
    for (const delay of [0, 40, 120]) {
      if (delay) await sleep(delay);
      if (await gate.fenceDisconnected(binding)) return {kind, at, fenced:Date.now()};
    }
    throw Error('Authority refused disconnected fence');
  } finally {
    deadline.abort();
  }
}
