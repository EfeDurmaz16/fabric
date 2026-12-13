import {test} from 'node:test';
import assert from 'node:assert/strict';
import {verifyReleasedWorker} from './recover.mjs';
import {describeWorker} from '../../scripts/daytona_snapshot.mjs';
import {createHash} from 'node:crypto';
import {mkdtempSync, rmSync, writeFileSync} from 'node:fs';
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
