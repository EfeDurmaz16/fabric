import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createServer, connect } from 'node:net';
import { setTimeout as sleep } from 'node:timers/promises';

// A short stall on the encrypted stream. Hold both directions so recovery
// cannot be triggered by TCP EOF, broken framing, a redial or a corrupt MAC.
export async function partitionLink(port) {
  let held = false, broken = false, count = 0;
  const buffered = [];
  const bytes = {toWorker:0, toAuthority:0};
  const sockets = new Set();
  const server = createServer(left => {
    if (++count !== 1) { broken = true; left.destroy(); return; }
    const right = connect(port,'127.0.0.1');
    for (const [src,dst,key] of [[left,right,'toWorker'],[right,left,'toAuthority']]) {
      sockets.add(src);
      src.setNoDelay(true);
      src.on('error',()=>src.destroy());
      src.on('close',()=>{ broken = true; dst.destroy(); });
      src.on('data',chunk=>{
        if (!held) return void dst.write(chunk);
        bytes[key] += chunk.length;
        if (bytes[key] > 1024*1024) return src.destroy();
        buffered.push([dst,chunk]);
      });
    }
  });
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  function check() {
    assert.ok(!broken && count === 1, 'Partition lost the original session');
  }
  return {
    port:server.address().port,
    check,
    pause() {
      check();
      assert.ok(!held);
      held = true;
      return Date.now();
    },
    resume() {
      check();
      assert.ok(held);
      held = false;
      const at = Date.now();
      for (const [socket,chunk] of buffered.splice(0)) socket.write(chunk);
      return {at,...bytes};
    },
    close() {
      for (const socket of sockets) socket.destroy();
      server.close();
    }
  };
}

// This monitor has no reference to the injector or relay. Keep overdue
// RPCs alive so healing must deliver valid replies on the original session.
export async function detectSilence(ping, {budget=180, interval=125, max=16}={}) {
  let late = [];
  const samples = [];
  for (let n=0; n<max; n++) {
    const start = Date.now();
    const probe = ping().then(()=>{ late = []; return Date.now(); });
    const completed = await Promise.race([probe,sleep(budget,null)]);
    samples.push({start,completed});
    if (completed === null) {
      late.push(probe);
      if (late.length === 3) return {at:Date.now(),late,samples};
    } else late = [];
    await sleep(Math.max(0,interval-(Date.now()-start)));
  }
  throw Error('No sustained silence');
}

// The deadline includes CLI startup and the relay, so learn the duration
// the monitor actually sees. Never mix injected stalls into this window.
export function deadline(history) {
  if (history.length < 8) return 180;
  const values = history.slice(-32).sort((a,b)=>a-b);
  const rank = p => values[Math.ceil(p * values.length)-1];
  return Math.min(350,Math.max(110,rank(.95) + Math.max(15,2*(rank(.95)-rank(.5)))));
}

// Replay both policies on identical healthy traffic. A valid pong clears
// suspicion even when late. No authority changes during this control.
export function score(samples, fixed) {
  const events = [];
  for (const {start,completed,budget} of samples) {
    const due = start + (fixed ?? budget);
    if (completed > due) events.push([due,1]);
    events.push([completed,0]);
  }
  let misses=0, streak=0, alerts=0;
  for (const [,miss] of events.sort(([a,x],[b,y])=>a-b || x-y)) {
    misses += miss;
    streak = miss ? streak+1 : 0;
    if (streak === 3) alerts++;
  }
  return {misses,alerts};
}

async function control(ping, history) {
  const probes = [];
  for (let i=0; i<10; i++) {
    if (i) await sleep(125);
    const start = Date.now(), budget = deadline(history);
    probes.push(ping().then(rtt=>{
      const completed = Date.now();
      history.push(completed-start);
      if (history.length>32) history.shift();
      return {start,completed,budget,rtt};
    },error=>({error})));
  }
  const samples = await Promise.all(probes);
  for (const sample of samples) if ('error' in sample) throw sample.error;
  return {samples,fixed:score(samples,180),adaptive:score(samples)};
}

// The separate management plane injects the fault and inspects the guest.
// An unanswered probe is only suspicion. The operator must durably fence
// the idle, isolated grant before the scheduler can launch anything else.
export async function partitionTrial({cli, primary, first, job, gate, binding, probe, mark}) {
  async function ping() {
    const reply = await cli('node','ping',primary.id);
    assert.equal(reply.node.node,primary.id);
    return reply.node.rtt_ms;
  }
  assert.equal(await gate.fenceDisconnected(binding),false);
  if (primary.history) mark('control',{job,...await control(ping,primary.history)});
  const budget = primary.history ? deadline(primary.history) : 180;
  // Keep the completion submission ahead of the next heartbeat in the
  // delayed stream, without changing Fabric's actual heartbeat settings.
  const offset = (Date.now()-first.first_running_ms)%2000;
  if (offset > 350) await sleep(2120-offset);
  await ping();
  const watch = detectSilence(ping,{budget});
  await sleep(primary.phase);
  const fault = primary.link.pause();
  const {at,late,samples} = await watch;
  assert.ok(at >= fault && late.length === 3);
  assert.equal(await gate.fence(binding),true,'Authority refused the isolated grant');
  const fenced = Date.now();
  assert.equal(await gate.authorize(probe()),false);
  mark('silent',{job, budget_ms:budget, fault, at, fenced, phase_ms:primary.phase, samples, model_admission_denied:true});
  return {fault,at,fenced,late,kind:'silent'};
}
