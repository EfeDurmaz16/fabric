import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { test } from 'node:test';
import { decodeStop, stopReceiver, watchStop } from './capsule_vercel_stop_webhook.mjs';

const secret = 'test secret';
const scope = { account: 'team_A', project: 'prj_A' };
const binding = { ...scope, name: 'capsule-worker-' + 'a'.repeat(40), session: 'session_A' };
const event = {
  type: 'sandbox.session.stopped',
  payload: {
    team: { id: binding.account },
    project: { id: binding.project },
    sandbox: { name: binding.name, currentSessionId: binding.session, status: 'stopped' },
    session: { id: binding.session, status: 'stopped', stoppedAt: 100 },
  },
};
const sign = body => createHmac('sha1', secret).update(body).digest('hex');

test('stop hints require a valid signature and the exact project and session', () => {
  const body = JSON.stringify(event);
  assert.deepEqual(decodeStop(body, sign(body), secret, scope), { ...binding, stoppedAt: 100 });
  assert.equal(decodeStop(body, '0'.repeat(40), secret, scope), null);
  assert.equal(decodeStop(body, sign(body), secret, { ...scope, project: 'prj_B' }), null);
  const stale = JSON.stringify({
    ...event,
    payload: { ...event.payload, session: { ...event.payload.session, id: 'session_B' } },
  });
  assert.equal(decodeStop(stale, sign(stale), secret, scope), null);
});

test('signed delivery wakes only the matching worker and is deduplicated', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'fabric-stop-webhook-'));
  const server = stopReceiver({ directory, ...scope, secret });
  const current = watchStop(directory, binding);
  const unrelated = watchStop(directory, { ...binding, session: 'replacement' });
  try {
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    const url = 'http://127.0.0.1:' + server.address().port + '/sandbox-stop';
    const body = JSON.stringify(event);
    const send = signature => fetch(url, {
      method: 'POST', body, headers: { 'x-vercel-signature': signature },
    });
    assert.equal((await send('bad')).status, 403);
    assert.equal((await send(sign(body))).status, 204);
    assert.equal(await Promise.race([current.promise, sleep(500, false)]), true);
    assert.equal(await Promise.race([unrelated.promise, sleep(50, false)]), false);
    assert.equal((await send(sign(body))).status, 204);
    assert.equal((await readdir(directory)).length, 1);
    const restarted = watchStop(directory, binding);
    try {
      assert.equal(await Promise.race([restarted.promise, sleep(500, false)]), true);
    } finally {
      restarted.close();
    }
  } finally {
    current.close();
    unrelated.close();
    server.close();
    await rm(directory, { recursive: true, force: true });
  }
});
