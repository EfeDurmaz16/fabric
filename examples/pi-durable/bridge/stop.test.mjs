import assert from "node:assert/strict";
import { test } from "node:test";
import { generateKeyPairSync, sign } from "node:crypto";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync, writeFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
const { publicKey, privateKey } = generateKeyPairSync("ed25519");
const pem = publicKey.export({ type: "spki", format: "pem" });
for (const scenario of [
  "valid",
  "wrong signer",
  "wrong node",
  "wrong job",
  "wrong operation",
  "expired",
  "draining",
  "silence",
]) {
  test(scenario, async () => {
    const dir = mkdtempSync(join(tmpdir(), "pi-stop-"));
    const lease = [
      "node",
      "job",
      "operation",
      String(Date.now() - (scenario === "expired" ? 301000 : 0)),
      "300000",
    ];
    const signed = lease.slice();
    const index = ["wrong node", "wrong job", "wrong operation"].indexOf(
      scenario,
    );
    if (index >= 0) signed[index] = "another";
    const key =
      scenario === "wrong signer"
        ? generateKeyPairSync("ed25519").privateKey
        : privateKey;
    if (scenario !== "silence")
      writeFileSync(
        join(dir, "proof"),
        sign(null, Buffer.from(JSON.stringify(signed)), key),
      );
    const child = spawn(
      process.execPath,
      [join(import.meta.dirname, "stop.mjs"), dir, pem, ...lease],
      {
        env: {
          FABRIC_CAPSULE_DRAIN: scenario === "draining" ? "1" : "0",
          FABRIC_CAPSULE_VERIFIED_STOP: "1",
        },
        timeout: 3000,
      },
    );
    const done = once(child, "exit");
    try {
      if (scenario === "silence") {
        for (let i = 0; i < 100 && !existsSync(join(dir, "lease")); i++)
          await delay(10);
        assert(existsSync(join(dir, "lease")));
        await delay(150);
        assert.equal(child.exitCode, null);
        child.stdin.end();
      }
      const [code, signal] = await done;
      assert.equal(signal, null);
      assert.equal(code, scenario === "valid" ? 42 : 1);
    } finally {
      if (child.exitCode === null) child.kill();
      rmSync(dir, { recursive: true, force: true });
    }
  });
}
