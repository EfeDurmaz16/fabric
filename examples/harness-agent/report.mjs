import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

// Concurrent Codex spans overlap. Count the enclosing wall clock window
// once, including any gap, and keep all time outside that window separate.
export function summarize(events) {
  const batches = [];
  let jobs = [];
  let timing;
  for (const event of events) {
    const keys = ['codexMs', 'turnMs'].filter(key => key in event);
    if (keys.length) {
      timing ??= keys[0];
      if (keys.length !== 1 || timing !== keys[0]) throw new Error('Mixed timing boundaries');
      jobs.push(event);
    }
    if (!event.arm) continue;
    if (event.verified !== 2 || jobs.length !== 2 || new Set(jobs.map(j => j.file)).size !== 2)
      throw new Error('Expected two verified jobs per batch');
    const first = Math.min(...jobs.map(j => j.startedMs));
    const last = Math.max(...jobs.map(j => j.startedMs + j[timing]));
    const before = first - event.startMs;
    const after = event.startMs + event.elapsedMs - last;
    if (![before, after, ...jobs.map(j => j[timing])].every(t => Number.isFinite(t) && t >= 0))
      throw new Error('Invalid job timestamps');
    batches.push({ arm: event.arm, elapsedMs: event.elapsedMs, before, codexWindow: last - first,
      after, outsideCodex: before + after });
    jobs = [];
  }
  if (jobs.length || batches.map(b => b.arm).join() !== 'fabric,direct,fabric,fabric,direct')
    throw new Error('Expected smoke and both complete crossover pairs');
  const mean = (arm, key) => batches.slice(1).filter(b => b.arm === arm)
    .reduce((sum, row) => sum + row[key], 0) / 2;
  const delta = key => mean('fabric', key) - mean('direct', key);
  return { timing, batches, directMs: mean('direct', 'elapsedMs'), fabricMs: mean('fabric', 'elapsedMs'),
    deltaMs: delta('elapsedMs'), outsideDeltaMs: delta('outsideCodex') };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href)
  console.log(JSON.stringify(summarize(readFileSync(process.argv[2], 'utf8').trim().split('\n').map(s => JSON.parse(s))), null, 2));
