import assert from "node:assert/strict";
import test from "node:test";
import { validateReply, checkTranscript } from "./gateway.mjs";
const code = "text(await tools.native({}));";
const marker = "1234567890abcdef".repeat(2);
const call = {
  type: "tool_use",
  name: "exec",
  id: "use_1",
  input: { code, yield_time_ms: 120000 },
};
const proof = {
  calls: [call],
  marker,
  gone: true,
  firstText: "The build passed.",
};
const reply = (src) => ({
  type: "message",
  role: "assistant",
  id: "msg_2",
  model: "gpt-5.4-nano",
  stop_reason: "tool_use",
  content: [{ ...call, id: "use_2", input: { ...call.input, code: src } }],
});
test("admit only the fixed operation with the original marker on the second turn", () => {
  const good = code + " // " + marker;
  validateReply(reply(good), proof, "b", true);
  for (const src of [
    code,
    good + "x",
    good.replace(marker, "a".repeat(32)),
    'fetch("bad");' + good,
    good + "\n" + code,
  ]) {
    assert.throws(() => validateReply(reply(src), proof, "b", true));
  }
  assert.throws(() =>
    validateReply(reply(good), { ...proof, gone: false }, "b", true),
  );
});
test("bind the history to actual tool ids and reject unrelated context before inference", () => {
  const user = (text) => ({ role: "user", content: [{ type: "text", text }] });
  const messages = [
    user("Use native to build the answer module."),
    { role: "assistant", content: [call] },
    {
      role: "user",
      content: [
        {
          type: "tool_result",
          tool_use_id: call.id,
          content: [
            {
              type: "text",
              text: "Script completed\nWall time 1.1 seconds\nOutput:\n",
            },
            { type: "text", text: "built " + marker },
          ],
        },
      ],
    },
    { role: "assistant", content: [{ type: "text", text: proof.firstText }] },
    user("Use native to verify the restored module."),
  ];
  checkTranscript(messages, proof, "b", true);
  assert.throws(() =>
    checkTranscript([...messages, user(marker)], proof, "b", true),
  );
  assert.throws(() =>
    checkTranscript(
      messages,
      { ...proof, firstText: "substituted" },
      "b",
      true,
    ),
  );
  messages[2].content[0].tool_use_id = "other";
  assert.throws(() => checkTranscript(messages, proof, "b", true));
});
test("keep a natural final answer but reject a missing or unfinished response", () => {
  const final = {
    ...reply(code),
    stop_reason: "end_turn",
    content: [{ type: "text", text: proof.firstText }],
  };
  validateReply(final, proof, "a", false);
  assert.throws(() =>
    validateReply({ ...final, stop_reason: "max_tokens" }, proof, "a", false),
  );
  assert.throws(() =>
    validateReply(
      { ...final, content: [{ type: "text", text: " " }] },
      proof,
      "a",
      false,
    ),
  );
});
