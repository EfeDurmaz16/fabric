import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { capture, restore } from "./checkpoint.mjs";

const source = { session: "demo:one", epoch: 2, paths: ["b", "a"], get: async (p) => Buffer.from(p) };

test("native build output survives source deletion and links in a fresh workspace", async (t) => {
  const workspace = async () => {
    const dir = await mkdtemp(join(tmpdir(), "hand-"));
    t.after(() => rm(dir, { recursive: true, force: true }));
    return dir;
  };
  const a = await workspace();
  await writeFile(join(a, "sum.c"), "int sum(int a, int b) { return a + b; }\n");
  execFileSync("cc", ["-c", "sum.c", "-o", "sum.o"], { cwd: a });
  const meta = { session: "build", epoch: 1, paths: ["sum.o"] };
  const receipt = await capture({ ...meta, get: (path) => readFile(join(a, path)) });
  await rm(a, { recursive: true });
  const b = await workspace();
  await restore({
    ...meta,
    ...JSON.parse(JSON.stringify(receipt)),
    authorize: async () => true,
    put: (path, bytes) => writeFile(join(b, path), bytes, { flag: "wx" }),
  });
  await writeFile(join(b, "test.c"), "int sum(int,int); int main(void) { return sum(5,3) != 8; }\n");
  execFileSync("cc", ["test.c", "sum.o", "-o", "check"], { cwd: b });
  execFileSync(join(b, "check"));
});

test("reject unsafe, ambiguous and sensitive names before any reads", async () => {
  for (const paths of [
    [], ["a", "a"], ["a", "A"], ["a", "a/b"], ["a", "../x"], ["/x"], ["x\\y"],
    [".env"], ["env.local"], ["private.key"], ["keys/id_ed25519"], ["db/credentials.json"],
    ["a/.git/config"], ["aux.txt"], ["x\0"], Array.from({ length: 33 }, (_, i) => String(i)),
  ]) {
    await assert.rejects(capture({ ...source, paths, get: assert.fail }), /Invalid/);
  }
  await assert.rejects(capture({ ...source, get: () => Buffer.alloc(2 ** 21 + 1) }), /Invalid/);
});

test("invalid last file, receipt, identity or allowlist prevents even the first write", async () => {
  const saved = await capture(source);
  const forged = await capture({ ...source, get: () => Buffer.from("changed") });
  const damaged = structuredClone(saved.checkpoint);
  damaged.files[1].data += "!";
  for (const change of [
    { checkpoint: damaged }, { checkpoint: forged.checkpoint }, { epoch: 3 }, { session: "other" },
    { paths: ["a"] }, { paths: ["a", "c"] }, { digest: undefined },
  ]) {
    await assert.rejects(restore({ ...source, ...saved, ...change, authorize: assert.fail, put: assert.fail }), /Invalid/);
  }
});

test("revalidate grants before every write and ignore mutations after verification", async () => {
  const saved = await capture(source);
  const writes = [];
  const options = { ...source, ...saved, put: (p) => writes.push(p) };
  await assert.rejects(restore({ ...options, authorize: async () => "true" }), /denied/);
  assert.deepEqual(writes, []);
  await assert.rejects(restore({ ...options, authorize: () => writes.length === 0 }), /denied/);
  assert.deepEqual(writes, ["a"]);
  await restore({
    ...options,
    authorize: () => {
      saved.checkpoint.files[1].path = "../escape";
      saved.checkpoint.files[1].data = "AA==";
      return true;
    },
    put: (path, bytes) => assert.equal(bytes.toString(), path),
  });
});
