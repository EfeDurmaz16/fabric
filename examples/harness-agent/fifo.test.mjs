import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fifo } from './fifo.mjs';

const job = (id, ...requires) => ({ id, requires });
function provider(name, capacity = 1, capabilities = []) {
  return {
    name, capacity, capabilities, active: new Set(), released: [],
    async getSandboxSession({ sandboxId }) {
      assert.ok(this.active.size < this.capacity);
      this.active.add(sandboxId);
      return { name, id: sandboxId };
    },
    async release(id) {
      assert.ok(this.active.delete(id));
      this.released.push(id);
    },
  };
}

test('FIFO fills slots in provider order, skips incompatible work and reuses a freed slot', async () => {
  const providers = [provider('local', 2, ['private']), provider('vercel'), provider('daytona')];
  const jobs = [job('a'), job('b'), job('c', 'private'), job('d'), job('e'), job('f')];
  const started = [];
  const unblock = Promise.withResolvers();
  await fifo(jobs, providers, async ({ id }, session) => {
    assert.equal(id, session.id);
    started.push([id, session.name]);
    if (id === 'f') unblock.resolve();
    else if (id !== 'e') await unblock.promise;
  });
  assert.deepEqual(started, [
    ['a', 'local'], ['b', 'local'], ['d', 'vercel'], ['e', 'daytona'], ['f', 'daytona'], ['c', 'local'],
  ]);
  assert.deepEqual(providers.flatMap(p => p.released).sort(), jobs.map(j => j.id));
});

test('failure stops admission before release finishes and drains outstanding jobs', async () => {
  const p = provider('local', 2);
  const opened = Promise.withResolvers();
  const draining = Promise.withResolvers();
  const release = p.release.bind(p);
  p.release = async id => {
    if (id === 'a') await draining.promise;
    else draining.resolve();
    await release(id);
  };
  const calls = [];
  await assert.rejects(fifo([job('a'), job('b'), job('c')], [p], async ({ id }) => {
    calls.push(id);
    if (id === 'a') { await opened.promise; throw new Error('job failed'); }
    opened.resolve();
    await new Promise(resolve => setImmediate(resolve));
  }), /job failed/);
  assert.deepEqual(calls, ['a', 'b']);
  assert.deepEqual(p.released.sort(), ['a', 'b']);
});

test('acquisition and release errors stop the next job', async () => {
  for (const method of ['getSandboxSession', 'release']) {
    const p = provider('local');
    p[method] = async () => { throw new Error(method); };
    const calls = [];
    await assert.rejects(fifo([job('a'), job('b')], [p], async j => calls.push(j.id)), new RegExp(method));
    assert.deepEqual(calls, method === 'release' ? ['a'] : []);
  }
});

test('rejects duplicate IDs and impossible requests before allocation', async () => {
  const p = provider('local');
  await assert.rejects(fifo([job('a'), job('a')], [p], assert.fail), /Duplicate/);
  await assert.rejects(fifo([job('a'), job('b', 'private')], [p], assert.fail), /No eligible/);
  assert.deepEqual(p.released, []);
});
