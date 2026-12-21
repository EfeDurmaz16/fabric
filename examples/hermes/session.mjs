import assert from 'node:assert/strict';
import {createHash,randomBytes,randomUUID} from 'node:crypto';
import {gzipSync,gunzipSync} from 'node:zlib';
import {readFile,writeFile,mkdtemp,rm} from 'node:fs/promises';
import {execFile,spawnSync} from 'node:child_process';
import {promisify} from 'node:util';
import {createInterface} from 'node:readline';
import {setTimeout as delay} from 'node:timers/promises';
const {runRecoverable} = await (process.versions.bun
  ? import('../../sdk/typescript/src/recovery.ts')
  : import('../../sdk/typescript/dist/harness.js'));
import {open} from './cloud.mjs';

const [card,run] = process.argv.slice(2);
const mode = process.env.HERMES_PAIR ?? 'fixture';
assert(['fixture','local','live'].includes(mode), 'Unknown Hermes mode');
const fixture = mode === 'fixture';
const live = process.env.HERMES_PAIR === 'live';
const core = await import(process.env.CAPSULE_CORE);
const hash = b => createHash('sha256').update(b).digest('hex');
const sid = randomUUID(), proof = randomBytes(8).toString('hex');
const lines = createInterface({input:process.stdin});
const replies = lines[Symbol.asyncIterator]();
const log = event => console.log(JSON.stringify(event));
async function grant(step) {
  log({grant:step});
  assert.equal((await replies.next()).value,'ok');
}
async function local() {
  const cwd=await mkdtemp('/tmp/hf-local-');
  return {
    async run(cmd){return (await promisify(execFile)('/bin/sh',['-c',cmd],{cwd})).stdout.trim()},
    upload:(name,b)=>writeFile(cwd+'/'+name,b), download:name=>readFile(cwd+'/'+name),
    destroy:()=>rm(cwd,{recursive:true})
  };
}
const archive=live?await readFile(process.env.HERMES_BUNDLE):null;
const attempts = [], start=performance.now();
const ms=()=>Math.round(performance.now()-start);
let deleted,manifest;
const resolver=Object.assign(async ({sandboxId})=>{
  await grant('allocate');
  const name=attempts.length?'daytona':'e2b';
  const box=live?await open(name,10):await local();
  attempts.push({box,name,id:sandboxId});
  return attempts.at(-1);
},{async release(id){
  const acquired=attempts.find(item=>item.id===id);
  if(!acquired)return;
  const {box,name}=acquired;
  await box.destroy();
  if(name==='e2b') deleted=ms();
  log({name,deleted:true,verified404:live,ms:ms()});
}});
async function setup(box) {
  if(live){
    const size=8*1024*1024;
    for(let i=0;i<archive.length;i+=size)
      await box.upload('hf-part'+String(i/size).padStart(3,'0'),archive.subarray(i,i+size));
    assert.equal(await box.run('cat hf-part* | sha256sum | cut -d" " -f1'),hash(archive));
    assert.equal(await box.run('cat hf-part* | tar xzf - 2>hf-unpack.log && test -x python/bin/python3.14 && echo ok'),'ok');
  }
  for(const file of ['guest.py','bridge.py']) await box.upload('hf-'+file,await readFile(file));
  assert.equal(await box.run('cp hf-guest.py guest.py && mkdir -p home && echo ok'),'ok');
}
const python=live?'./python/bin/python3.14':'"'+process.env.PY+'"';
const clean='env -i PATH=/usr/local/bin:/usr/bin:/bin HOME="$PWD/home" PYTHONPATH="$PWD/deps:$PWD/stock" '+python+' -B';
const fixed='def add(a,b):\n    return a+b\n';
async function turn(box,phase){
  await grant('turn');
  const command=clean+' hf-bridge.py '+phase+' '+sid+' >hf-output 2>hf-errors; echo $?';
  let done=false;
  const task=box.run(command).catch(()=> 'failed').finally(()=>{done=true});
  for(let i=0;i<90&&!done;i++){
    if(await box.run('test -s hf-request && echo yes || echo no')==='yes')break;
    await delay(250);
  }
  if(!done){
    const req=await box.download('hf-request');
    assert(req.length<=262144);
    const {messages}=JSON.parse(req);
    const turns=messages.filter(m=>['assistant','user'].includes(m.role));
    assert.deepEqual(turns.map(m=>m.role),phase==='a'?['user']:['user','assistant','user']);
    assert(JSON.stringify(turns[0]).includes(proof));
    if(phase==='b')assert(!JSON.stringify(turns[2]).includes(proof));
    await grant('model');
    const reply=fixture ? {status:0,stdout:JSON.stringify({
      text:phase==='a'?fixed:proof+'\ndef twice(x):\n    return add(x,x)',
      input_tokens:0,output_tokens:0
    })} : spawnSync(process.env.PY,['relay.py'],{input:req,timeout:24000,encoding:'utf8'});
    assert.equal(reply.status,0,reply.stderr);
    const {input_tokens,output_tokens}=JSON.parse(reply.stdout);
    log({phase,input_tokens,output_tokens,ms:ms()});
    await box.upload('hf-response',Buffer.from(reply.stdout));
    await box.run('touch hf-ready');
  }
  const status=await task;
  if(status!=='0')throw Error('guest failed '+status+' '+await box.run('tail -6 hf-errors | cut -c1-155'));
  const record=JSON.parse(await box.run('tail -1 hf-output'));
  assert.equal(record.session,sid);
  assert.equal(record.messages,phase==='a'?2:4);
  log({...record,ms:ms()});
}
try{
  await runRecoverable({resolver,jobId:card,replaySafe:true,async run({attempt,session:{box},save,checkpoint,confirmLoss}){
    await setup(box);
    if(attempt===1){
      await box.upload('hf-nonce',Buffer.from(proof));
      await box.run('mv hf-nonce nonce; printf "def add(a,b):\\n    return a-b\\n" > calc.py');
      await turn(box,'a');
      assert.equal(await box.run('cat calc.py'),fixed.trim());
      await box.run('cp snapshot.db hf-state.db; cp calc.py hf-calc.py');
      const data={};
      const entries=[];
      for(const name of ['state.db','calc.py']){
        const bytes=await box.download('hf-'+name);
        assert(bytes.length && bytes.length<16000000);
        data[name]=bytes.toString('base64');
        entries.push({name,path:name,contentType:'application/octet-stream',sizeBytes:bytes.length,sha256:hash(bytes)});
      }
      manifest=core.createArtifactManifest(entries);
      assert(core.verifyArtifactManifest(manifest).valid);
      const bytes=gzipSync(JSON.stringify({sid,card,run,data}));
      save(bytes,hash(bytes));
      log({card,run,checkpoint:hash(bytes),bytes:bytes.length,ms:ms()});
      confirmLoss();
      return;
    }
    assert(deleted);
    const payload=JSON.parse(gunzipSync(checkpoint));
    assert.deepEqual([payload.sid,payload.card,payload.run],[sid,card,run]);
    await grant('restore');
    for(const {name,sha256} of manifest.entries){
      const data=Buffer.from(payload.data[name],'base64');
      assert.equal(hash(data),sha256);
      await box.upload('hf-'+name,data);
      assert.equal(hash(await box.download('hf-'+name)),sha256);
    }
    assert.equal(await box.run('test ! -e nonce && mv hf-state.db home/state.db && mv hf-calc.py calc.py && echo ok'),'ok');
    log({restoredMs:ms()-deleted});
    await turn(box,'b');
    assert.equal(await box.run(clean+' -c "from calc import add,twice; assert add(3,2)==5 and twice(21)==42; print(42)"'),'42');
  }});
  log({passed:true,fixture,live,card,run,sid,ms:ms()});
}finally{lines.close()}
