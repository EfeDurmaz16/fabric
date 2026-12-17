import { fabric } from '../../sdk/typescript/dist/harness.js';

export async function adaptive(jobs, providers, execute) {
  const policy = new Map(jobs.map(job => [job.id, job.requires]));
  if (policy.size !== jobs.length) throw new Error('Duplicate job ID');
  const resolve = fabric({
    providers, maxConcurrency: 4, maxWaitMs: 100, budget: { usd: 0 },
    requirements: id => policy.get(id),
  });
  try {
    const results = await Promise.allSettled(jobs.map(async job => {
      const session = await resolve({ sandboxId: job.id });
      try { await execute(job, session); }
      finally { await resolve.release(job.id); }
    }));
    const errors = results.filter(r => r.status === 'rejected').map(r => r.reason);
    if (errors.length) throw new AggregateError(errors, 'Fabric run failed');
  } finally {
    await resolve.close();
  }
}
