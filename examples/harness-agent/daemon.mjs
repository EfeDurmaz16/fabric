import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { daemonFabric, SpillHistory } from '../../sdk/typescript/dist/daemon-harness.js';
import { startBroker } from './lease-broker.mjs';
import { cluster } from './cluster.mjs';

export async function startDaemon({ resident = false } = {}) {
  const broker = await startBroker();
  const clusterState = await cluster({ sockets: broker.sockets, resident }).catch(async error => {
    await broker.close();
    throw error;
  });
  const { client, nodes } = clusterState;

  function resolver(providers, requirements, timings = new Map()) {
    const measured = {
      async managedSubmit(key, spec) {
        const trace = { start: performance.now() };
        timings.set(key, trace);
        const reply = await client.managedSubmit(key, spec);
        trace.ack = performance.now();
        return reply;
      },
      managedInspect: client.managedInspect.bind(client),
      managedCancel: client.managedCancel.bind(client),
    };
    const get = daemonFabric({ client: measured, requirements,
      runners: providers.map(provider => ({ node: nodes[provider.name], provider })),
    });
    broker.bind((name, key, signal) => {
      const t = timings.get(key);
      if (t) t.callback = performance.now();
      return get.claim(nodes[name], key, signal);
    });
    return get;
  }

  async function verify({ job, node }, expected = 'succeeded') {
    const deadline = performance.now() + 10_000;
    do {
      const state = await client.managedInspect(job);
      assert.equal(state.job.attempts.length, 1);
      const [attempt] = state.job.attempts;
      assert.equal(state.placements.at(-1)?.chosen, node);
      assert.equal(attempt.assigned_runner, node);
      if (attempt.status === expected) return;
      assert.ok(['granted', 'running'].includes(attempt.status), attempt.status);
      await delay(50);
    } while (performance.now() < deadline);
    throw new Error('No final daemon receipt');
  }

  async function rust(jobs, providers, execute) {
    const policy = new Map(jobs.map(job => [job.id, job.requires]));
    assert.equal(policy.size, jobs.length);
    const timings = new Map();
    const resolve = resolver(providers, id => policy.get(id), timings);
    const grants = new Set();
    const stop = new AbortController();
    const receipts = [];
    async function run(job) {
      try {
        const session = await resolve({ sandboxId: job.id, abortSignal: stop.signal });
        const assignment = resolve.assignment(job.id);
        assert.equal(assignment.node, nodes[session.name]);
        assert.ok(!grants.has(assignment.job));
        grants.add(assignment.job);
        await execute(job, session);
        await resolve.release(job.id);
        receipts.push(assignment);
      } catch (error) {
        stop.abort(error);
        await resolve.fail(job.id);
        throw error;
      }
    }
    try {
      const results = await Promise.allSettled(jobs.map(run));
      const failure = results.find(r => r.status === 'rejected');
      if (failure) throw failure.reason;
      assert.equal(grants.size, jobs.length);
      await Promise.all(receipts.map(grant => verify(grant)));
      const trace = [...timings.values()];
      assert.equal(trace.length, jobs.length);
      assert.ok(trace.every(t => Number.isFinite(t.callback) && Number.isFinite(t.ack)));
      const median = samples => Math.round(samples.sort((a,b) => a-b)[Math.ceil(samples.length / 2)-1] * 100) / 100;
      return { verifiedGrants: grants.size, submitAckP50Ms: median(trace.map(t => t.ack - t.start)),
        submitToCallbackP50Ms: median(trace.map(t => t.callback - t.start)) };
    } finally { await resolve.close(); }
  }
  function batched(learn = false) {
    // A cold history per batch. No telemetry from other arms or later checks.
    return async function run(jobs, providers, execute) {
      const inputs = new Map(jobs.map(job => [job.id, job]));
      const resolve = resolver(providers, id => inputs.get(id).requires);
      const history = learn ? new SpillHistory() : undefined;
      try {
        const grants = await resolve.runBatch({
          ids: jobs.map(job => job.id), local: nodes.local, history,
          async execute(id, session, signal) {
            assert.equal(resolve.assignment(session.id)?.node, nodes[session.name]);
            await execute(inputs.get(id), session, signal);
          },
        });
        assert.equal(grants.length, 4);
        assert.deepEqual(grants.flatMap(g => g.checks).sort(), [...inputs.keys()].sort());
        await Promise.all(grants.map(grant => verify(grant)));
        return { verifiedGrants: grants.length, lanes: grants.map(g => ({
          provider: providers.find(p => nodes[p.name] === g.node).name,
          checks: g.checks, declined: g.declined,
        })) };
      } finally { await resolve.close(); }
    };
  }
  return {
    rust, resolver, verify, batched,
    async close() {
      try { await clusterState.close(); }
      finally { await broker.close(); }
    },
  };
}
