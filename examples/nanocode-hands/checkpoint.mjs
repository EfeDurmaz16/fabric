import { createHash } from "node:crypto";

const maxBytes = 4 * 1024 * 1024;
const hash = (value) => createHash("sha256").update(value).digest("hex");
const sensitive = /(^|[._-])(secrets?|credentials?|tokens?|passwords?|id_rsa|id_ed25519|pem|key|p12|pfx|env)([._-]|$)/i;

function check(ok) {
  if (!ok) throw new Error("Invalid Hand checkpoint");
}

// The host must choose known public outputs and confine file access to regular
// files under the workspace. A name filter cannot detect secrets in content.
function allowlist(session, epoch, paths) {
  check(typeof session === "string" && session.length > 0 && session.length <= 256);
  check(Number.isSafeInteger(epoch) && epoch >= 0);
  check(Array.isArray(paths) && paths.length > 0 && paths.length <= 32);
  const names = [];
  for (const path of paths) {
    check(typeof path === "string" && path.length <= 240);
    for (const part of path.split("/")) {
      check(/^[a-zA-Z0-9_][a-zA-Z0-9._-]*$/.test(part) && !part.endsWith("."));
      check(!sensitive.test(part) && !/^(con|nul|aux|prn|com\d|lpt\d)(\.|$)/i.test(part));
    }
    const name = path.toLowerCase();
    check(!names.some((old) => old === name || old.startsWith(name + "/") || name.startsWith(old + "/")));
    names.push(name);
  }
  return [...paths].sort();
}

export async function capture({ session, epoch, paths, get }) {
  const files = [];
  let remaining = maxBytes;
  for (const path of allowlist(session, epoch, paths)) {
    const value = await get(path);
    check(value instanceof Uint8Array && value.byteLength <= remaining);
    const bytes = Buffer.from(value);
    remaining -= bytes.length;
    files.push({ path, sha256: hash(bytes), data: bytes.toString("base64") });
  }
  const checkpoint = { version: 1, session, epoch, files };
  return { checkpoint, digest: hash(JSON.stringify(checkpoint)) };
}

// The coordinator supplies the trusted digest, session, source epoch and paths
// independently. Discard the fresh target on any failed write or revocation.
export async function restore({ checkpoint, session, epoch, digest, paths, authorize, put }) {
  const expected = allowlist(session, epoch, paths);
  check(checkpoint?.version === 1 && checkpoint.session === session && checkpoint.epoch === epoch);
  check(Object.keys(checkpoint).length === 4 && Array.isArray(checkpoint.files));
  check(checkpoint.files.length === expected.length);
  const files = [];
  let remaining = maxBytes;
  const writes = expected.map((path, i) => {
    const file = checkpoint.files[i];
    check(file?.path === path && Object.keys(file).length === 3);
    const { data, sha256 } = file;
    check(typeof data === "string" && data.length <= 4 * Math.ceil(remaining / 3));
    const bytes = Buffer.from(data, "base64");
    check(bytes.length <= remaining && bytes.toString("base64") === data && hash(bytes) === sha256);
    remaining -= bytes.length;
    files.push({ path, sha256, data });
    return { path, bytes };
  });
  check(hash(JSON.stringify({ version: 1, session, epoch, files })) === digest);
  for (const { path, bytes } of writes) {
    if (await authorize() !== true) throw new Error("Hand restore denied");
    await put(path, bytes);
  }
}
