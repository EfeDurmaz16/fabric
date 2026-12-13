import { test } from 'node:test';
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createServer, connect } from 'node:net';
import { setTimeout as sleep } from 'node:timers/promises';
import { deadline, score, detectSilence, partitionLink } from './partition.mjs';
import { summarizeControls, verifyHeal } from './loss-report.mjs';

test('a stall holds bytes in both directions and heals on the original stream', {timeout:3000}, async t => {
  const server = createServer();
  t.after(()=>server.close());
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  const link = await partitionLink(server.address().port);
  t.after(()=>link.close());
  const accepted = once(server,'connection');
  const client = connect(link.port,'127.0.0.1');
  const [worker] = await accepted;
  t.after(()=>{client.destroy();worker.destroy();});
  link.pause();
  let up = '', down = '';
  worker.on('data',chunk=>{up+=chunk;});
  client.on('data',chunk=>{down+=chunk;});
  client.write('ping');
  worker.write('late');
  await sleep(50);
  assert.equal(up+down,'');
  const delivered = Promise.all([once(client,'data'),once(worker,'data')]);
  const held = link.resume();
  await delivered;
  assert.equal(held.toAuthority,4);
  assert.equal(held.toWorker,4);
  assert.equal(up,'ping');
  assert.equal(down,'late');
  link.check();
});

test('a successful probe resets suspicion, and a failed command is not silence', async () => {
  const pending = new Promise(()=>{});
  const options = {interval:0,budget:8,max:5};
  let probe = 0;
  await assert.rejects(detectSilence(()=>++probe===3 ? Promise.resolve() : pending,options),/No sustained/);
  await assert.rejects(detectSilence(async()=>{ throw Error('CLI failed'); },options),/CLI failed/);
  const stalled = await detectSilence(()=>pending,options);
  assert.equal(stalled.samples.length,3);
});

test('a heartbeat rejection or a changed winner cannot prove late output rejection', () => {
  const run = {job:'J', prev:{attempt:'A'}, next:{attempt:'B',first_running_ms:1,ended_ms:3}};
  const loss = {samples:Array(3).fill({completed:null})};
  const stale = {time:2,attempt:'A'};
  const heal = {at:4,time:6,toAuthority:12,toWorker:8,pongs:[5,5,6],
    refused:'completion report refused job=J attempt=A kind="receipts" reason=Superseded',winner:'B'};
  verifyHeal(run,loss,stale,heal);
  for (const override of [{winner:'A'},{toAuthority:0},{pongs:[1,5,6]},
    {refused:'heartbeat attempt=A reason=Superseded'}, {at:2}]) {
    assert.throws(()=>verifyHeal(run,loss,stale,{...heal,...override}));
  }
});

test('deadlines warm up, adapt, and forget stale latency', () => {
  assert.equal(deadline([]),180);
  assert.equal(deadline(Array(8).fill(80)),110);
  assert.equal(deadline([...Array(30).fill(80),130,130]),230);
  assert.equal(deadline(Array(32).fill(400)),350);
  assert.equal(deadline([...Array(32).fill(400),...Array(32).fill(85)]),110);
});

test('shadow monitor distinguishes isolated jitter from sustained silence', () => {
  const trace = durations=>durations.map((d,i)=>({start:125*i,completed:125*i+d,budget:110}));
  assert.deepEqual(score(trace([140,160,150])),{misses:3,alerts:0});
  assert.deepEqual(score(trace([140,160,150]),180),{misses:0,alerts:0});
  assert.deepEqual(score(trace([500,500,500])),{misses:3,alerts:1});
});

test('a control must cover the same job and reproduce its frozen budget', () => {
  const samples = Array.from({length:10},(_,i)=>({start:i*125,completed:i*125+80,rtt:72,budget:i<8?180:110}));
  const row = {job:'J',index:1,samples,fixed:score(samples,180),adaptive:score(samples)};
  const stall = {job:'J',index:1,budget_ms:110,fault:1300};
  assert.equal(summarizeControls([row],[stall]).probes,10);
  for (const change of [{job:'K'},{budget_ms:180},{fault:800}]) {
    assert.throws(()=>summarizeControls([row],[{...stall,...change}]));
  }
});
