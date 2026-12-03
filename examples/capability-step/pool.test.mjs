import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { promisify } from "node:util";
import { chooseWorker } from "./pool.mjs";

const authority = "fab1" + "a".repeat(52);
const workers = ["b", "c"].map((letter) => "fab1" + letter.repeat(51) + "a");
const inventory = { authority, workers, capability: "fixture-echo", observedAtMs: 2000 };
const req = { parent: "01J00000000000000000000001", capability: "fixture-echo", input: "blue jay", output: "status-only" };

test("concurrent processes persist one binding; refresh accepts the same set only", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "fabric-pool-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const path = join(dir, "bindings.sqlite");
  const module = new URL("./pool.mjs", import.meta.url).href;
  const script = 'const {chooseWorker}=await import(process.argv[1]);console.log(chooseWorker(...JSON.parse(process.argv[2])))';
  const run = promisify(execFile);
  const results = await Promise.all([workers, workers.toReversed(), workers].map((order) =>
    run(process.execPath, ["--input-type=module", "-e", script, module,
      JSON.stringify([path, authority, { ...inventory, workers: order }, req, 2010])])));
  const worker = results[0].stdout.trim();
  assert.ok(workers.includes(worker));
  assert.ok(results.every((r) => r.stdout.trim() === worker));
  assert.equal(chooseWorker(path, authority, { ...inventory, observedAtMs: 3000 }, req, 3001), worker);
  assert.throws(() => chooseWorker(path, authority, { ...inventory, workers: workers.filter(w => w !== worker) }, req, 2010), /refusing to repin/);
  for (const now of [1999, 62000]) {
    assert.throws(() => chooseWorker(path, authority, inventory, req, now), /stale/);
  }
});

test("replay requires a durable binding database", () => {
  for (const path of ["", ":memory:", "file::memory:"]) {
    assert.throws(() => chooseWorker(path, authority, inventory, req, 2010), /persistent filesystem path/);
  }
});
