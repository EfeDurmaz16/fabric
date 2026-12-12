import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), "pi-check-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(join(dir, "node_modules/@earendil-works/pi-ai"), { recursive: true });
  mkdirSync(join(dir, "dist"));
  writeFileSync(join(dir, "package.json"), '{"type":"module"}');
  writeFileSync(join(dir, "dist/index.js"),
    "export function openWorkspace() {} export function cleanupWorkspace() {} export function workspaceStatus() {}");
  const env = { PATH: dir, FABRIC_BIN: join(dir, "fabric"), DOCKER_HOST: "unix:///test.sock" };
  writeFileSync(env.FABRIC_BIN, '#!/bin/sh\n[ "$1" = "--version" ]\n', { mode: 0o700 });
  writeFileSync(join(dir, "docker"), `#!/bin/sh
echo "$1" >> calls
case "$1" in
version) echo 25 ;;
image) echo linux ;;
*) exit 1 ;;
esac
`, { mode: 0o700 });
  const run = (args = [], overrides = {}) => spawnSync(process.execPath,
    [join(import.meta.dirname, "run.mjs"), "--check", dir, ...args],
    { cwd: dir, env: { ...env, ...overrides }, encoding: "utf8", timeout: 10000 });
  return { dir, run };
}

test("check only probes Docker and validates the pinned image", t => {
  const { dir, run } = fixture(t);
  const result = run();
  assert.equal(result.status, 0, result.stderr);
  assert.equal(JSON.parse(result.stdout).ready, true);
  assert.equal(readFileSync(join(dir, "calls"), "utf8"), "version\nimage\n");
});

test("refuses mutable image tags, remote Docker and missing tools", t => {
  const { dir, run } = fixture(t);
  for (const [result, reason] of [
    [run(["node:latest"]), /DIGEST/],
    [run([], { DOCKER_HOST: "tcp://example.org" }), /local Docker socket/],
    [run([], { FABRIC_BIN: join(dir, "absent") }), /FABRIC_BIN/],
  ]) {
    assert.equal(result.status, 1);
    assert.match(result.stderr, reason);
  }
  rmSync(join(dir, "dist/index.js"));
  assert.match(run().stderr, /Build @capsule-sdk/);
});
