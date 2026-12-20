const test = require("node:test");
const assert = require("node:assert/strict");
const { format } = require("./image.cjs");
const connect = require("./connect.cjs");

test("accept only generated snapshot names", () => {
  assert.match("herdr-" + "f".repeat(24), format);
  for (const name of ["", "other", "herdr-../bad", "herdr-" + "x".repeat(24)])
    assert.doesNotMatch(name, format);
});

test("a stale binary fails before upload or admission", async () => {
  const commands = [];
  const box = {
    process: {
      async executeCommand(command) {
        commands.push(command);
        return commands.length === 1
          ? { exitCode: 0, result: "Linux x86_64\n1000" }
          : { exitCode: 1, result: "" };
      },
    },
  };
  await assert.rejects(
    connect({
      box,
      log() {},
      snapshot: "herdr-" + "f".repeat(24),
      files: { hc: __filename },
    }),
    /^Error: hc$/,
  );
  assert.equal(commands.length, 2);
  assert.match(commands[1], /sha256sum -c -/);
});
