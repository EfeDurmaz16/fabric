// The coordinator holds the Gateway token. Only the fixed test transcript may
// leave this process. Validate Code Mode input before handing it to Nanocode.
import assert from "node:assert/strict";

export const model = "openai/gpt-5.4-nano";
const task = [
  "Use native to build the answer module.",
  "Use native to verify the restored module.",
];
const code = "text(await tools.native({}));";
const idPattern = /^[A-Za-z0-9_-]{1,200}$/;

function prompt(text) {
  return { role: "user", content: [{ type: "text", text }] };
}

// Exact message order and fields, including the original provider tool IDs.
// Never construct a missing tool result from the host's copy of the file.
export function checkTranscript(messages, proof, phase, useTool) {
  const count = (phase === "a" ? 0 : 1) + Number(!useTool);
  assert.equal(messages.length, count * 4 + (useTool ? 1 : -1));
  for (let i = 0; i < count; i++) {
    const pair = proof.calls[i];
    assert.deepEqual(messages[i * 4], prompt(task[i]));
    assert.deepEqual(messages[i * 4 + 1], {
      role: "assistant",
      content: [pair],
    });
    const result = messages[i * 4 + 2];
    const [header, line] = result.content[0].content;
    assert.match(
      header.text,
      /^Script completed\nWall time [0-9.]+ seconds\nOutput:\n$/,
    );
    assert.match(proof.marker, /^[0-9a-f]{32}$/);
    const output =
      i === 0 ? "built " + proof.marker : "verified " + proof.marker + " 42";
    assert.equal(line.text, output);
    assert.deepEqual(result, {
      role: "user",
      content: [
        {
          type: "tool_result",
          tool_use_id: pair.id,
          content: [
            { type: "text", text: header.text },
            { type: "text", text: output },
          ],
        },
      ],
    });
    if (i * 4 + 3 < messages.length)
      assert.deepEqual(messages[i * 4 + 3], {
        role: "assistant",
        content: [{ type: "text", text: proof.firstText }],
      });
  }
  if (useTool) assert.deepEqual(messages.at(-1), prompt(task[count]));
}

export function validateReply(reply, proof, phase, useTool) {
  assert.ok(reply.type === "message" && reply.role === "assistant");
  assert.match(reply.id, idPattern);
  assert.ok(
    /^(?:openai\/)?gpt-5\.4-nano(?:-\d{4}-\d{2}-\d{2})?$/.test(reply.model),
    "Unexpected provider model",
  );
  assert.equal(reply.content.length, 1);
  const [block] = reply.content;
  if (useTool) {
    assert.equal(reply.stop_reason, "tool_use");
    assert.match(block.id, idPattern);
    assert.ok(!proof.calls.some((t) => t.id === block.id));
    assert.equal(block.type, "tool_use");
    assert.equal(block.name, "exec");
    const source = block.input.code;
    assert.deepEqual(Object.keys(block.input).sort(), [
      "code",
      "yield_time_ms",
    ]);
    assert.equal(block.input.yield_time_ms, 120000);
    const match =
      /^text\(\s*await tools\.native\(\s*\{\s*\}\s*\)\s*\)\s*;?\s*(?:\/\/\s*([a-f0-9]{32}))?\s*$/.exec(
        source,
      );
    assert.ok(match, "Unexpected Code Mode program");
    if (phase === "b") {
      assert.match(proof.marker, /^[a-f0-9]{32}$/);
      assert.ok(
        match[1] === proof.marker && proof.gone,
        "Missing original marker",
      );
    } else assert.equal(match[1], undefined);
  } else {
    assert.equal(reply.stop_reason, "end_turn");
    assert.ok(
      block.type === "text" &&
        typeof block.text === "string" &&
        block.text.trim().length > 0 &&
        block.text.length <= 4096,
      "Unexpected final model text",
    );
  }
}

export function gateway(token) {
  assert.ok(token, "Set VERCEL_OIDC_TOKEN");
  let remaining = 4;
  return async ({ phase, proof, messages, useTool }) => {
    proof.calls ??= [];
    checkTranscript(messages, proof, phase, useTool);
    const tool = {
      name: "exec",
      description: "Execute the single fixed Code Mode call for this task.",
      input_schema: {
        type: "object",
        properties: {
          code: {
            type: "string",
            description:
              phase === "a"
                ? "Exactly " + code
                : "Exactly " +
                  code +
                  " // followed by the 32 lowercase hex digits from the prior built output. No other text.",
          },
          yield_time_ms: { type: "integer", enum: [120000] },
        },
        required: ["code", "yield_time_ms"],
        additionalProperties: false,
      },
    };
    assert.ok(remaining-- > 0);
    const start = performance.now();
    const res = await fetch("https://ai-gateway.vercel.sh/v1/messages", {
      method: "POST",
      redirect: "error",
      signal: AbortSignal.timeout(30000),
      headers: {
        "Content-Type": "application/json",
        "anthropic-version": "2023-06-01",
        Authorization: "Bearer " + token,
      },
      body: JSON.stringify({
        model,
        messages,
        max_tokens: 512,
        system:
          "You are running a small test. For each new user task use exec once. Its code is exactly " +
          code +
          " For the verify task only, append a space, // and a space and then the original 32 hex digits from the earlier built tool result as a JavaScript comment. Always set yield_time_ms to 120000. After a successful tool result briefly describe what passed in one sentence.",
        tools: [tool],
        tool_choice: useTool
          ? { type: "tool", name: "exec", disable_parallel_tool_use: true }
          : { type: "none" },
      }),
    });
    if (!res.ok) {
      const body = await res.json().catch(() => null);
      const type = body?.error?.type;
      const category =
        typeof type === "string" && /^[a-z_]{1,42}$/.test(type)
          ? type
          : "unknown";
      throw Error("Gateway HTTP " + res.status + " " + category);
    }
    const reply = await res.json();
    const { input_tokens: input, output_tokens: output } = reply.usage;
    console.log(
      phase,
      reply.model,
      reply.stop_reason,
      "tokens",
      input,
      output,
      "ms",
      Math.round(performance.now() - start),
    );
    validateReply(reply, proof, phase, useTool);
    if (useTool) {
      proof.calls.push(reply.content[0]);
      if (phase === "b")
        console.log(
          "Model recalled the source marker before target allocation",
        );
    }
    if (!useTool && phase === "a") proof.firstText = reply.content[0].text;
    return reply;
  };
}
