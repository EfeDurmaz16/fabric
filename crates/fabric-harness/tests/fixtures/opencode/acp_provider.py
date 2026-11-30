"""Loopback chat-completions fixture for the OpenCode ACP cancellation test."""

import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Event, Thread


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v1/chat/completions" or "Authorization" in self.headers:
            self.send_error(400, "expected an unauthenticated chat-completions request")
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if body.get("model") != "local" or not body.get("stream"):
            self.send_error(400, "expected the local streaming fixture model")
            return

        hold = any(
            message["role"] == "user" and "Hold this fixture turn open." in str(message["content"])
            for message in body["messages"]
        )
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if hold:
            self.chunk({"role": "assistant", "content": "fixture-stream-open"})
            # Only the Rust test can release this stream by closing our stdin.
            release.wait()
            return

        self.chunk({"role": "assistant", "content": "fixture-completed"})
        self.chunk({}, finish="stop")
        self.wfile.write(b"data: [DONE]\n\n")

    def chunk(self, delta, finish=None):
        payload = {
            "id": "fixture",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "local",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        self.wfile.write(f"data: {json.dumps(payload)}\n\n".encode())
        self.wfile.flush()

    def log_message(self, *_):
        pass


release = Event()
with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
    Thread(target=server.serve_forever, daemon=True).start()
    print(server.server_port, flush=True)
    sys.stdin.buffer.read()
    release.set()
    server.shutdown()
