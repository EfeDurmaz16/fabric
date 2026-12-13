import assert from 'node:assert/strict';
import { test } from 'node:test';
import { startEmulator } from './emulator.mjs';

async function fixture(t) {
  const api = await startEmulator();
  t.after(() => api.close());
  const call = (path, method = 'GET', spec) => fetch(api.origin + '/api/sandbox' + path, {
    method, headers: { authorization: 'Bearer local-emulator-key' }, body: JSON.stringify(spec),
  });
  const create = (name, lease) => call('', 'POST', {
    name, labels: { lease }, target: 'eu', snapshot: 'test-image',
  });
  return { api, call, create };
}

test('stopped is present, only exact resource absence returns 404', async t => {
  const { api, call, create } = await fixture(t);
  const { id } = await (await create('runner', 'one')).json();
  assert.equal((await call('/' + id + '/stop', 'POST')).status, 200);
  assert.equal(api.events.at(-1).state, 'stopped');
  assert.equal((await (await call('/' + id)).json()).state, 'stopped');
  assert.equal(api.count(), 1);
  assert.equal((await call('/' + id + '/toolbox')).status, 405);
  assert.equal((await fetch(api.origin + '/api/sandbox/' + id)).status, 401);
  assert.equal((await call('/' + id)).status, 200);
  api.remove(id);
  assert.equal((await call('/' + id)).status, 404);
  assert.equal(api.count(), 0);
  assert.throws(() => api.stop(id), /Unknown/);
});

test('labels, unique names, cursor and cleanup match the local worker contract', async t => {
  const { api, call, create } = await fixture(t);
  const first = await (await create('a', 'one')).json();
  assert.equal((await create('a', 'two')).status, 409);
  const second = await (await create('b', 'two')).json();
  const list = async query => (await call('?' + new URLSearchParams(query))).json();
  const page = await list({ limit: '1' });
  assert.deepEqual(page.items, [first]);
  assert.deepEqual((await list({ cursor: page.nextCursor })).items, [second]);
  assert.deepEqual((await list({ labels: JSON.stringify({ lease: 'one' }) })).items, [first]);
  for (const { id } of [first, second]) assert.equal((await call('/' + id, 'DELETE')).status, 204);
  assert.equal(api.count(), 0);
});
