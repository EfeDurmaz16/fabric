import {distribution, summarize} from './loss-report.mjs';
import {confirmCache, fence, recoverOnLoss} from './fence.mjs';
import {test} from 'node:test';
import assert from 'node:assert/strict';
import {verifyReleasedWorker} from './recover.mjs';
import {describeWorker} from '../../scripts/daytona_snapshot.mjs';
import {createHash} from 'node:crypto';
import {mkdirSync, mkdtempSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';

const worker = {id:'owned',labels:{'fabric.lease':'a'.repeat(64)}};
const immediate = async () => {};
test('Daytona list can lag exact ID deletion, requiring read-only reconciliation', async () => {
  let count = 0;
  const client = {
    list:async query => {
      assert.deepEqual(query,worker.labels);
      return ++count <= 2 ? [worker] : [];
    },
    get:async id => { assert.equal(id,worker.id); return null; }
  };
  assert.equal(await verifyReleasedWorker(client,worker,immediate),3);
});
test('never accept a foreign worker, persistent listing or a conflicting exact ID', async () => {
  for (const [rows, record, error] of [
    [[{id:'other'}],null,/Unexpected/], [[worker],null,/still listed/], [[],worker,/still present/]
  ]) {
    await assert.rejects(verifyReleasedWorker({list:async()=>rows,get:async()=>record},worker,immediate),error);
  }
});
test('worker build rejects a wrong binary digest or architecture before upload', () => {
  const dir = mkdtempSync(join(tmpdir(),'fabric-snapshot-'));
  try {
    const path = join(dir,'fabric');
    const data = Buffer.alloc(32);
    writeFileSync(path,data);
    assert.throws(()=>describeWorker(path,'0'.repeat(64)),/Unexpected/);
    assert.throws(()=>describeWorker(path,createHash('sha256').update(data).digest('hex')),/amd64/);
  } finally { rmSync(dir,{recursive:true,force:true}); }
});

test('cache hit needs positive restore evidence and no on-demand fetch', () => {
  const hit = {checkpoint_check:282, workspace_restore:3294};
  confirmCache(hit);
  assert.throws(()=>confirmCache({}), /No recovery/);
  for (const key of ['checkpoint_fetch', 'checkpoint_data_fetch']) {
    assert.throws(()=>confirmCache({...hit, [key]:0}), /on demand/);
  }
});

test('an old cut or wrong spare cannot authorize the fenced experiment', async () => {
  const root = mkdtempSync(join(tmpdir(),'fabric-prefetch-'));
  try {
    mkdirSync(join(root,'authority'));
    const line = 'recovery checkpoint prefetched job=job attempt=first elapsed_ms=7 ';
    writeFileSync(join(root,'authority/daemon.log'), line + 'snapshot=old target=B\n'
      + line + 'snapshot=current target=C\n');
    await assert.rejects(fence({
      root, job:'job', first:{attempt:'first'}, primary:{id:'A'}, spare:{id:'B'}, cut:'current',
      mark:()=>assert.fail('no prefetch should be accepted'),
      waitFor:(_label,check)=>{assert.equal(check(),undefined); throw Error('no exact prefetch');}
    }), /no exact prefetch/);
  } finally { rmSync(root,{recursive:true,force:true}); }
});

test('loss requires a transport event and retries only the restricted operation', async () => {
  const signal = Promise.withResolvers();
  const binding = {job:'job', attempt:'first', operation:'placement', node:'A'};
  let calls = 0;
  const gate = {fenceDisconnected: async actual => {
    assert.deepEqual(actual,binding);
    return ++calls === 2;
  }};
  const receipt = recoverOnLoss(signal.promise,gate,binding);
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(calls,0);
  signal.resolve({kind:'guest_eof',at:100});
  assert.equal((await receipt).at,100);
  assert.equal(calls,2);
  await assert.rejects(recoverOnLoss(signal.promise,gate,binding),/Authority refused/);
});

test('report uses nearest rank and rejects partial and errored runs', () => {
  assert.deepEqual(distribution(Array.from({length:30},(_,i)=>30-i)), {p50:15,p95:29,max:30});
  assert.throws(()=>distribution([]));
  assert.throws(()=>distribution([-2]));
  assert.throws(()=>summarize([]));
  assert.throws(()=>summarize([{event:'error'}]), /Run failed/);
});
