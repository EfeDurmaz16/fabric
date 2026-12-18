import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";

// Only the model endpoint is scripted. Nanocode owns the actual tool
// calls, session persistence and history reconstruction.
export async function listen(phase, proof) {
  let calls = 0;
  let error;
  const server = createServer(async (req, res) => {
    try {
      assert.equal(req.method, "POST");
      assert.equal(req.url.split("?")[0], "/messages");
      let raw = "";
      for await (const chunk of req) {
        raw += chunk;
        assert.ok(raw.length < 2 ** 20);
      }
      const { model, messages, tools } = JSON.parse(raw);
      assert.ok(++calls <= 2);
      const useTool = calls === 1;
      const results = messages
        .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
        .filter((c) => c.type === "tool_result");
      if (phase === "b") {
        assert.ok(
          results.some(
            (r) =>
              r.tool_use_id === "toolu_a" &&
              JSON.stringify(r.content).includes("built " + proof.marker),
          ),
          "Missing turn A in restored history",
        );
        if (useTool) console.log("History verified before second tool call");
      }
      if (useTool) {
        assert.ok(
          tools.some((t) => t.name === "exec"),
          "Missing Code Mode tool",
        );
      } else {
        const expected =
          phase === "a"
            ? "built " + proof.marker
            : "verified " + proof.marker + " 42";
        assert.ok(
          results.some(
            (r) =>
              !r.is_error &&
              r.tool_use_id === "toolu_" + phase &&
              JSON.stringify(r.content).includes(expected),
          ),
          "Missing current tool result",
        );
      }
      res.writeHead(200, {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-store",
      });
      const emit = (type, data) =>
        res.write(
          "event: " +
            type +
            "\ndata: " +
            JSON.stringify({ type, ...data }) +
            "\n\n",
        );
      emit("message_start", {
        message: {
          type: "message",
          id: "msg_" + phase + calls,
          role: "assistant",
          model,
          content: [],
          stop_reason: null,
          stop_sequence: null,
          usage: { input_tokens: 1, output_tokens: 0 },
        },
      });
      emit("content_block_start", {
        index: 0,
        content_block: useTool
          ? { type: "tool_use", id: "toolu_" + phase, name: "exec", input: {} }
          : { type: "text", text: "" },
      });
      emit("content_block_delta", {
        index: 0,
        delta: useTool
          ? {
              type: "input_json_delta",
              partial_json: JSON.stringify({
                code: "text(await tools.native({}));",
                yield_time_ms: 120000,
              }),
            }
          : { type: "text_delta", text: "done" },
      });
      emit("content_block_stop", { index: 0 });
      emit("message_delta", {
        delta: {
          stop_reason: useTool ? "tool_use" : "end_turn",
          stop_sequence: null,
        },
        usage: { output_tokens: 8 },
      });
      emit("message_stop", {});
      res.end();
    } catch (e) {
      error ??= e;
      res.writeHead(400).end();
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    port: String(server.address().port),
    close() {
      server.close();
      server.closeAllConnections();
      if (error) throw error;
    },
    check() {
      assert.equal(calls, 2);
    },
  };
}
