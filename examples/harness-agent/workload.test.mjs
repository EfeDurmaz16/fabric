import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import test from 'node:test';
import { jobs } from './workload.mjs';

test('the report suite has 30 independent programs, 12 restricted to private slots', () => {
  assert.equal(jobs.length, 30);
  assert.equal(new Set(jobs.map(job => job.id)).size, 30);
  assert.equal(jobs.filter(job => job.requires.includes('private')).length, 12);
  for (const job of jobs) {
    assert.ok(Buffer.byteLength(job.source) <= 50000);
    assert.equal(job.source.includes('local-fixture'), job.requires.includes('private'));
    const output = execFileSync(process.execPath, ['--input-type=module', '-e', job.source], {
      timeout: 10000, encoding: 'utf8', env: {},
    });
    assert.equal(output.trim(), job.expected);
  }
});
