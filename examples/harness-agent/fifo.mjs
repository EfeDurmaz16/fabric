// Fixed batch, one loop per slot. Providers are passed in tie-break order.
export async function fifo(jobs, providers, execute) {
  const pending = [...jobs];
  const errors = [];
  const eligible = (provider, job) => job.requires.every(cap => provider.capabilities.includes(cap));
  if (new Set(jobs.map(job => job.id)).size !== jobs.length) throw new Error('Duplicate job ID');
  if (jobs.some(job => !providers.some(p => eligible(p, job)))) throw new Error('No eligible provider');

  async function slot(provider) {
    while (!errors.length) {
      const index = pending.findIndex(job => eligible(provider, job));
      if (index < 0) return;
      const [job] = pending.splice(index, 1);
      let session;
      try {
        session = await provider.getSandboxSession({ sandboxId: job.id });
        if (!errors.length) await execute(job, session);
      } catch (error) {
        errors.push(error);
      } finally {
        if (session) {
          try { await provider.release(job.id); } catch (error) { errors.push(error); }
        }
      }
    }
  }

  await Promise.all(providers.flatMap(p => Array.from({ length: p.capacity }, () => slot(p))));
  if (errors.length === 1) throw errors[0];
  if (errors.length) throw new AggregateError(errors, 'FIFO run failed');
}
