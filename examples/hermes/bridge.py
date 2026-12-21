"""Single-use guest loopback bridge. No network listener outside the guest."""

import json
import os
import runpy
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        size = int(self.headers["Content-Length"])
        if self.path != "/v1/chat/completions" or not 0 < size <= 262144:
            return self.send_error(400)
        body = json.loads(self.rfile.read(size))
        if (
            not body.get("messages")
            or body.get("tools")
            or body.get("model") != "gpt-6.2-sol"
        ):
            return self.send_error(403)
        tmp = Path("hf-tmp")
        tmp.write_text(
            json.dumps({"messages": body["messages"], "model": body["model"]})
        )
        tmp.replace("hf-request")
        for _ in range(300):
            if Path("hf-ready").exists():
                break
            time.sleep(0.1)
        else:
            return self.send_error(504)
        result = json.loads(Path("hf-response").read_text())
        data = {
            "id": "chatcmpl-pilot",
            "created": int(time.time()),
            "model": body["model"],
            "usage": {
                "prompt_tokens": result["input_tokens"],
                "completion_tokens": result["output_tokens"],
                "total_tokens": result["input_tokens"] + result["output_tokens"],
            },
        }
        msg = {"role": "assistant", "content": result["text"]}

        def encode(key, value, reason):
            return json.dumps(
                {
                    **data,
                    "object": "chat.completion" + (".chunk" if key == "delta" else ""),
                    "choices": [{"index": 0, key: value, "finish_reason": reason}],
                }
            ).encode()

        self.send_response(200)
        if body.get("stream"):
            self.send_header("Content-Type", "text/event-stream")
            raw = (
                b"data: "
                + encode("delta", msg, None)
                + b"\n\ndata: "
                + encode("delta", {}, "stop")
                + b"\n\ndata: [DONE]\n\n"
            )
        else:
            self.send_header("Content-Type", "application/json")
            raw = encode("message", msg, "stop")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


if __name__ == "__main__":
    os.umask(0o077)
    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        os.environ["HF_BRIDGE_PORT"] = str(server.server_port)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        sys.argv[0] = "guest.py"
        runpy.run_path("guest.py", run_name="__main__")
