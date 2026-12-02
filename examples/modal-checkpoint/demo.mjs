import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { access, constants, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { ModalClient } from "modal";

const [environment, helperPath] = process.argv.slice(2);
assert(environment && helperPath, "usage: node demo.mjs MODAL_ENV CHECKPOINT_BINARY");
const helper = resolve(helperPath);
await access(helper, constants.X_OK);
const client = new ModalClient();
const app = await client.apps.fromName("fabric-checkpoint-demo", {
  environment,
  createIfMissing: true,
});
const image = client.images.fromRegistry("buildpack-deps:bookworm-scm");
const work = await mkdtemp(join(tmpdir(), "fabric-modal-checkpoint-"));

const observe = "git rev-parse HEAD; git ls-files --stage; git status --porcelain=v1; sha256sum staged unstaged untracked";

async function run(sandbox, script) {
  const command = await sandbox.exec(["sh", "-eu", "-c", script]);
  const [exit, stdout, stderr] = await Promise.all([
    command.wait(),
    command.stdout.readText(),
    command.stderr.readText(),
  ]);
  assert.equal(exit, 0, stderr);
  return stdout;
}

async function withVm(label, action) {
  const vm = await client.sandboxes.create(app, image, {
    runtime: "vm",
    timeoutMs: 120_000,
    blockNetwork: true,
  });
  console.log(`VM ${label}: ${vm.sandboxId}`);
  try {
    return await action(vm);
  } finally {
    await vm.terminate({ wait: true });
    console.log(`VM ${label} stopped`);
  }
}

try {
  const source = join(work, "source");
  const target = join(work, "restored");
  const archive = join(work, "workspace.tgz");
  await mkdir(source);

  const before = await withVm("A", async (vm) => {
    const git = await run(vm, `
      mkdir /tmp/workspace
      cd /tmp/workspace
      git init -q
      printf 'base\\n' > staged
      cp staged unstaged
      git add staged unstaged
      git -c user.name=Fabric -c user.email=fabric@example.invalid commit -qm base
      printf 'staged\\n' > staged
      git add staged
      printf 'unstaged\\n' > unstaged
      printf 'untracked\\n' > untracked
      touch /tmp/only-on-a
      tar czf /tmp/workspace.tgz .
      ${observe}
    `);
    await writeFile(archive, await vm.filesystem.readBytes("/tmp/workspace.tgz"));
    return { id: vm.sandboxId, git };
  });

  execFileSync("tar", ["xzf", archive, "-C", source, "--no-same-owner"]);
  const snapshot = execFileSync(helper, [source, target, join(work, "store")], {
    encoding: "utf8",
  }).trim();
  console.log(`Fabric checkpoint: ${snapshot}`);
  execFileSync("tar", ["czf", archive, "-C", target, "."]);

  await withVm("B", async (vm) => {
    assert.notEqual(vm.sandboxId, before.id);
    await vm.filesystem.writeBytes(await readFile(archive), "/tmp/workspace.tgz");
    const after = await run(vm, `
      test ! -e /tmp/only-on-a
      mkdir /tmp/workspace
      cd /tmp/workspace
      tar --no-same-owner -xzf /tmp/workspace.tgz
      ${observe}
    `);
    assert.equal(after, before.git, "restored workspace differs from VM A");
    console.log(after.trim());
  });
  console.log("Verified HEAD, index, dirty paths and file bytes on VM B.");
} finally {
  await rm(work, { recursive: true, force: true });
}
