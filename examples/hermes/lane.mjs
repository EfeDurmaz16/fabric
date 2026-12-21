import { fabric } from '../../sdk/typescript/dist/harness.js';
import { trial } from './cloud.mjs';
import { createInterface } from 'node:readline/promises';
import assert from 'node:assert/strict';

const input = createInterface({input: process.stdin});
const lines = input[Symbol.asyncIterator]();
async function read() {
  const line = await lines.next();
  assert(!line.done);
  return JSON.parse(line.value);
}
const {source, warm, jobs} = await read();
const providers = ['local', 'overflow'].map((name) => ({
  name, capacity: 1, costMicros: 0, capabilities: ['python'],
  async getSandboxSession({sandboxId}) { return {id: sandboxId, name}; },
  async release() {}, async close() {}
}));
const pick = fabric({
  providers: source ? providers : providers.slice(0,1),
  maxConcurrency: 2, requirements: () => ['python']
});
try {
  const leases = await Promise.all(jobs.map(sandboxId => pick({sandboxId})));
  console.log(JSON.stringify(leases));
  const command = await read();
  if (command.run) {
    assert.equal(leases[1]?.name, 'overflow');
    assert.equal(command.id, leases[1].id);
    const metrics = await trial({source, warm, code:command.code, async onCheckpoint() {
      console.log(JSON.stringify({checkpoint:command.id}));
      assert.equal((await read()).grant, command.id);
    }, async beforeRestore() {
      console.log(JSON.stringify({restore:command.id}));
      assert.equal((await read()).grant, command.id);
    }});
    console.log(JSON.stringify(metrics));
  }
} finally {
  await pick.close();
  input.close();
}
