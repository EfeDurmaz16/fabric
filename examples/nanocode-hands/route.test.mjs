import assert from 'node:assert/strict';
import test from 'node:test';
import { handPool, router } from './route.mjs';

function setup(t, authorize, native) {
  const calls = [];
  const providers = ['local', 'linux'].map(name => handPool({
    name, size: 'default', provider: { capabilities: [name], capacity: 1, costMicros: 0 },
    hands: {
      async start() { calls.push('start ' + name); return { id: name }; },
      session(id) { return id; },
      async stop(id) { calls.push('stop ' + id); },
      async close() {},
    },
  }));
  const tools = new Map([
    ['sum', { wasm: (x) => x + 1 }],
    ['build', { requires: ['linux'], native }],
    ['private', { requires: ['private'], native }],
  ]);
  const route = router({ tools, providers, authorize, maxConcurrency: 1 });
  t.after(() => route.close());
  return { calls, run: route.run };
}

test('workspace work opens no Hands, native work needs every capability', async t => {
  const { calls, run } = setup(t, () => true, lease => lease.workspace);
  assert.equal(await run('sum', 2), 3);
  await assert.rejects(run('unknown'), /denied/);
  await assert.rejects(run('private'), /compatible/);
  assert.deepEqual(calls, []);
  assert.equal(await run('build'), 'linux');
  assert.deepEqual(calls, ['start linux', 'stop linux']);
});

test('grant removed during acquisition prevents execution and releases the Hand', async t => {
  const { calls, run } = setup(t, (_, name) => !name, () => assert.fail());
  await assert.rejects(run('build'), /denied/);
  assert.deepEqual(calls, ['start linux', 'stop linux']);
});

test('uncertain execution is never retried elsewhere', async t => {
  const { calls, run } = setup(t, () => true, () => { throw new Error('unknown outcome'); });
  await assert.rejects(run('build'), /unknown outcome/);
  assert.deepEqual(calls, ['start linux', 'stop linux']);
});

test('reconcile the exact lost lease before reusing a slot', async t => {
  const stopped = [];
  let first = true;
  const hands = {
    async start() {
      if (first) {
        first = false;
        throw Object.assign(new Error('lost reply'), { code: 'uncertain', handId: 'missing' });
      }
      return { id: 'next' };
    },
    session(id) { return id; },
    async stop(id) { stopped.push(id); },
    async close() {},
  };
  const provider = { capabilities: ['linux'], capacity: 1, costMicros: 0 };
  const route = router({
    tools: new Map([['build', { requires: ['linux'], native: lease => lease.workspace }]]),
    providers: [handPool({ name: 'linux', provider, hands, size: 'default' })],
    authorize: () => true, maxConcurrency: 1,
  });
  t.after(() => route.close());
  await assert.rejects(route.run('build'), /lost reply/);
  assert.deepEqual(stopped, ['missing']);
  assert.equal(await route.run('build'), 'next');
  assert.deepEqual(stopped, ['missing', 'next']);
});
