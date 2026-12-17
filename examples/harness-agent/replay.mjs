// Fixed-output orchestration baseline, with no SDK or model call.
import { compare } from './compare.mjs';
import { tasks } from './job.mjs';
const samples = [];
for (let i = 0; i < 10; i++) {
  const arms = i % 2 ? ['fabric', 'direct'] : ['direct', 'fabric'];
  samples.push(...await compare({ arms, signal: AbortSignal.timeout(30000),
    execute: async prompt => tasks.find(t => t.prompt === prompt).expected }));
}
const median = values => {
  const sorted = values.toSorted((a, b) => a - b);
  return (sorted[4] + sorted[5]) / 2;
};
const direct = samples.filter(s => s.arm === 'direct');
const fabric = samples.filter(s => s.arm === 'fabric');
console.log(JSON.stringify({
  directMs: median(direct.map(s => s.elapsedMs)), fabricMs: median(fabric.map(s => s.elapsedMs)),
  deltaMs: median(fabric.map((s, i) => s.elapsedMs - direct[i].elapsedMs)),
  setupMs: median(fabric.map(s => s.fabric.setupMs)),
  runMs: median(fabric.map(s => s.fabric.runMs)),
  acceptMs: median(fabric.map(s => s.fabric.acceptMs)),
}));
