const terminalTypes = new Set(["response.completed", "response.failed", "response.incomplete"]);

// A static HTTP EOF is insufficient for POST Responses. Decode only bounded
// SSE frames and also require a recognized terminal event. No content is
// returned to the gate or written to the diagnostic log.
export function terminalSse(maxFrameBytes = 262_144) {
  let line = [];
  let lineBytes = 0;
  let data = [];
  let frameBytes = 0;
  let pendingLf = false;
  let invalid = false;
  let terminal = false;
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false });

  function add(part) {
    lineBytes += part.length;
    if (lineBytes + frameBytes > maxFrameBytes) {
      invalid = true;
      line = [];
      data = [];
    } else if (part.length) {
      line.push(Buffer.from(part));
    }
  }

  function finishLine() {
    try {
      const text = decoder.decode(Buffer.concat(line, lineBytes));
      if (text === "") {
        if (data.length) {
          const event = data.join("\n");
          if (event !== "[DONE]" && terminalTypes.has(JSON.parse(event)?.type)) terminal = true;
        }
        data = [];
        frameBytes = 0;
      } else {
        frameBytes += lineBytes + 1;
        if (frameBytes > maxFrameBytes) invalid = true;
        if (text.startsWith("data:")) data.push(text.slice(text[5] === " " ? 6 : 5));
      }
    } catch {
      invalid = true;
      data = [];
    }
    line = [];
    lineBytes = 0;
  }

  return {
    push(chunk) {
      if (invalid) return;
      let start = 0;
      for (let index = 0; index < chunk.length; index++) {
        const value = chunk[index];
        if (pendingLf) {
          pendingLf = false;
          if (value === 10) {
            start = index + 1;
            continue;
          }
        }
        if (value !== 10 && value !== 13) continue;
        add(chunk.subarray(start, index));
        if (!invalid) finishLine();
        if (invalid) return;
        pendingLf = value === 13;
        start = index + 1;
      }
      add(chunk.subarray(start));
    },
    complete() { return terminal && !invalid && lineBytes === 0 && frameBytes === 0; },
  };
}
