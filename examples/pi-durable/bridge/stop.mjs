import { verify } from "node:crypto";
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

const [root, pub, ...lease] = process.argv.slice(2);
assert.equal(lease.length, 5);
assert.equal(process.env.FABRIC_CAPSULE_DRAIN, "0");
const bytes = Buffer.from(JSON.stringify(lease));
const proof = join(root, "proof");
writeFileSync(join(root, "lease"), bytes, { flag: "wx", mode: 0o600 });
let drain = false;
process.stdin
  .on("end", () => {
    drain = true;
  })
  .resume();
function current() {
  const start = Number(lease[3]),
    ttl = Number(lease[4]),
    now = Date.now();
  return (
    !drain &&
    Number.isSafeInteger(start) &&
    ttl === 300000 &&
    start <= now &&
    now < start + ttl
  );
}
while (!existsSync(proof)) {
  if (!current()) process.exit(1);
  await delay(10);
}
assert(verify(null, bytes, pub, readFileSync(proof)));
assert(current());
if (process.env.FABRIC_CAPSULE_VERIFIED_STOP === "1") process.exit(42);
while (!drain) await delay(25);
