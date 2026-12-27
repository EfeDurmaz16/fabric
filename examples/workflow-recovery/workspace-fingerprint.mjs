import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { lstat, readlink } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

function git(workspace, ...args) {
  return execFileSync("git", ["-C", workspace, ...args], {
    env: {
      PATH: process.env.PATH,
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_CONFIG_GLOBAL: "/dev/null",
    },
    maxBuffer: 32 * 1024 * 1024,
  });
}

function pathList(bytes) {
  const paths = [];
  let start = 0;
  for (let end = bytes.indexOf(0, start); end >= 0; end = bytes.indexOf(0, start)) {
    paths.push(bytes.subarray(start, end));
    start = end + 1;
  }
  if (start !== bytes.length) throw new Error("Git returned an unterminated path");
  return paths.sort(Buffer.compare);
}

async function statIfPresent(path) {
  try {
    return await lstat(path);
  } catch (error) {
    if (error.code === "ENOENT") return undefined;
    throw error;
  }
}

async function entryAt(root, name) {
  const components = [];
  let start = 0;
  for (let end = name.indexOf(47, start); end >= 0; end = name.indexOf(47, start)) {
    components.push(name.subarray(start, end));
    start = end + 1;
  }
  components.push(name.subarray(start));

  let path = Buffer.from(root);
  for (const [index, component] of components.entries()) {
    if (component.length === 0 || component.equals(Buffer.from(".")) ||
        component.equals(Buffer.from(".."))) {
      throw new Error("Git returned an invalid workspace path");
    }
    path = Buffer.concat([path, Buffer.from("/"), component]);
    const stat = await statIfPresent(path);
    if (!stat) return { kind: "missing" };
    if (index < components.length - 1) {
      if (!stat.isDirectory()) return { kind: "missing" };
      continue;
    }
    if (stat.isSymbolicLink()) return { kind: "symlink", target: await readlink(path, { encoding: "buffer" }) };
    if (!stat.isFile()) throw new Error("Unsupported workspace file kind");
    const digest = createHash("sha256");
    for await (const chunk of createReadStream(path)) digest.update(chunk);
    return { kind: stat.mode & 0o111 ? "executable" : "file", digest: digest.digest() };
  }
  throw new Error("Git returned an empty workspace path");
}

/**
 * Measure a Git workspace independently of checkout location and file timestamps.
 * Stop writes before measuring. The native snapshot verifier checks the artifact separately.
 */
export async function workspaceFingerprint(workspace) {
  const root = resolve(workspace);
  if (git(root, "rev-parse", "--show-prefix").toString() !== "\n") {
    throw new Error("Fingerprint requires the Git worktree root");
  }
  const fingerprint = createHash("sha256");
  function add(value) {
    const bytes = Buffer.from(value);
    fingerprint.update(`${bytes.length}:`).update(bytes);
  }
  add("fabric-git-worktree-v1");
  add(git(root, "rev-parse", "--verify", "HEAD"));
  add(git(root, "ls-files", "--stage", "-z"));
  const paths = pathList(git(root, "ls-files", "--cached", "--others", "--exclude-standard", "-z"));
  let previous;
  for (const name of paths) {
    if (previous?.equals(name)) continue;
    previous = name;
    const entry = await entryAt(root, name);
    add(name);
    add(entry.kind);
    if (entry.digest) add(entry.digest);
    if (entry.target) add(entry.target);
  }
  return fingerprint.digest("hex");
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  if (process.argv.length !== 3) {
    console.error("Usage: node workspace-fingerprint.mjs WORKTREE");
    process.exitCode = 2;
  } else {
    console.log(await workspaceFingerprint(process.argv[2]));
  }
}
