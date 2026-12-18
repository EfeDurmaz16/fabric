// Host policy supplies the tools and the provider inventory. Agent input only
// selects a registered tool. Never parse arbitrary shell text into capabilities.
import { randomUUID } from 'node:crypto';
import { fabric } from '../../sdk/typescript/dist/harness.js';

export function handPool({ name, provider, hands, size }) {
  const leases = new Map();
  return {
    name,
    capacity: provider.capacity,
    capabilities: provider.capabilities,
    costMicros: provider.costMicros,
    async getSandboxSession({ sandboxId, abortSignal }) {
      abortSignal.throwIfAborted();
      const hand = await hands.start(size).catch(error => {
        // Preserve only the ID issued by this trusted adapter for this call.
        // Never infer ownership from the order of concurrent allocations.
        if (error?.code === 'uncertain' && error.handId) leases.set(sandboxId, error.handId);
        throw error;
      });
      leases.set(sandboxId, hand.id);
      abortSignal.throwIfAborted();
      return { id: sandboxId, name, handId: hand.id, workspace: hands.session(hand.id) };
    },
    async release(id) {
      const hand = leases.get(id);
      if (hand !== undefined) {
        await hands.stop(hand);
        leases.delete(id);
      }
    },
    async close() {
      await hands.close();
      leases.clear();
    },
  };
}

export function router({ tools, providers, maxConcurrency, budget, authorize }) {
  const requirements = new Map();
  const resolve = fabric({
    providers, maxConcurrency, budget,
    requirements(id) {
      if (!requirements.has(id)) throw new Error('Unknown lease');
      return requirements.get(id);
    },
  });
  let closed = false;
  async function run(tool, input) {
    const spec = tools.get(tool);
    if (closed || !spec || await authorize(tool) !== true || closed) throw new Error('Tool denied');
    // No fallback on execution failure. Even a timed out tool may have written.
    if (spec.wasm) return spec.wasm(input);
    if (!spec.requires?.length) throw new Error('Missing native policy');
    const sandboxId = randomUUID();
    requirements.set(sandboxId, [...spec.requires]);
    try {
      const lease = await resolve({ sandboxId });
      if (closed || await authorize(tool, lease.name) !== true || closed) throw new Error('Tool denied');
      return await spec.native(lease, input);
    } finally {
      try { await resolve.release(sandboxId); }
      finally { requirements.delete(sandboxId); }
    }
  }
  return { run, async close() { closed = true; await resolve.close(); } };
}
