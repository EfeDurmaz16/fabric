// Run the same partition and late completion checks on three loopback nodes.
// The scripted harness has a private HOME and no provider or model credentials.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { constants, existsSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { partitionLink } from './partition.mjs';
import { bootstrap, fixture, processNode, recover, waitFor } from './recover.mjs';

process.umask(0o077);
const binary = realpathSync(process.argv[2] ?? resolve(process.env.CARGO_TARGET_DIR ?? 'target','debug/fabric'));
const root = realpathSync(mkdtempSync('/tmp/fab-'));
const workers = [];
let link;

async function start(role, authority) {
  const home = join(root, role);
  const runner = processNode(binary, home, home + ':/usr/bin:/bin');
  workers.push(runner);
  writeFileSync(join(home,'codex'),fixture,{mode:0o700});
  if (role === 'A') {
    writeFileSync(join(home,'primary'),'');
    writeFileSync(join(home,'probe-stale'),'');
  } else {
    writeFileSync(join(runner.state,'checkpoint-prefetch-from'),authority+'\n',{mode:0o600});
  }
  const {node,listen} = await runner.start();
  const port = Number(listen.split(':').at(-1));
  if (role === 'A') link = await partitionLink(port);
  const work = () => readFileSync(join(home,'work'),'utf8').trim();
  return {
    id:node, port:role==='A' ? link.port : port,
    link:role==='A' ? link : undefined, history:[], phase:80,
    pair:key=>runner.cli('node','add',key),
    // Synthetic isolation signal only for the bundled local fixture.
    isolated:async()=>readFileSync(join(home,'codex')).equals(fixture),
    dirty:async()=>writeFileSync(join(work(),'after-cut'),'not checkpointed'),
    async lateResult() {
      writeFileSync(join(home,'release'),'release\n',{flag:constants.O_WRONLY | constants.O_NONBLOCK});
      const result = join(work(),'result.bin');
      await waitFor('late result on A',()=>existsSync(result) && readFileSync(result,'utf8')==='stale',3000);
    },
    async proof(final) {
      if (!existsSync(join(home,'work'))) return null;
      assert.ok(!existsSync(join(work(),'after-cut')));
      const file = join(work(),final ? 'result.bin' : 'protected.bin');
      return createHash('sha256').update(readFileSync(file)).digest('hex');
    },
    async phases() {
      const log = readFileSync(join(home,'daemon.log'),'utf8');
      const matches = log.matchAll(/generation=2 .*?phase="?([a-z_]+)"? elapsed_us=(\d+)/g);
      return Object.fromEntries([...matches].map(m=>[m[1],Number(m[2])]));
    }
  };
}

try {
  const prefetchFrom = await bootstrap(root,binary);
  const primary = await start('A',prefetchFrom);
  const spare = await start('B',prefetchFrom);
  const events = {
    prefetched:'B cached the checkpoint.',
    silent:'A stopped responding. Fabric revoked its grant.',
    staleResult:'B resumed. A is still alive and produced a conflicting file.',
    healed:'A reconnected. Fabric rejected its late result and verified B again.'
  };
  const result = await recover({root,binary,primary,spare,prefetchFrom,mark:event=>{
    if (events[event]) console.error(events[event]);
  }});
  console.log(JSON.stringify({mode:'local-scripted',job:result.job,checkpoint:result.cut,
    winner:result.next.node,sha256:result.digest,local_recovery_ms:result.fault_to_running_ms},null,2));
} finally {
  link?.close();
  await Promise.all(workers.map(worker=>worker.stop()));
  rmSync(root,{recursive:true,force:true});
}
