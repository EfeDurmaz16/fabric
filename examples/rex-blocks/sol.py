"""A single private worker can stream Sol via the signed-in Mac during one batch."""

import contextlib
import http.client
import http.server
import json
import socket
import socketserver
import threading
import time


def login():
    from hermes_cli.auth_codex import (
        _codex_access_token_is_expiring,
        _import_codex_cli_tokens,
    )

    tokens = _import_codex_cli_tokens()
    if not tokens or _codex_access_token_is_expiring(tokens["access_token"], 600):
        raise ValueError("Refresh Codex login on the Mac")
    return tokens["access_token"]


@contextlib.contextmanager
def relay(access, model, path):
    deadline = time.monotonic() + 480
    events = []
    stopped = threading.Event()
    active = {}

    def stop():
        stopped.set()
        for sock in list(active.values()):
            with contextlib.suppress(OSError):
                sock.shutdown(socket.SHUT_RDWR)

    def expired():
        return stopped.is_set() or time.monotonic() >= deadline

    class Handler(http.server.BaseHTTPRequestHandler):
        timeout = 10

        def handle(self):
            active["guest"] = self.connection
            try:
                if not expired():
                    super().handle()
            finally:
                active.clear()

        def log_message(self, *args):
            pass

        def do_POST(self):
            if (
                self.path != "/v1/responses"
                or self.headers.get("Authorization")
                or self.headers.get("Transfer-Encoding")
                or self.headers.get("Content-Encoding")
                or len(events) >= 8
                or expired()
            ):
                return self.send_error(403)
            size = self.headers.get("Content-Length", "")
            if not size.isdigit() or not 0 < int(size) <= 512000:
                return self.send_error(413)
            try:
                body = json.loads(self.rfile.read(int(size)))
            except ValueError:
                return self.send_error(400)
            if (
                not isinstance(body, dict)
                or body.get("model") != model
                or body.get("stream") is not True
                or any(
                    k in body
                    for k in ("previous_response_id", "conversation", "background")
                )
                or not isinstance(body.get("tools", []), list)
                or any(
                    not isinstance(t, dict)
                    or t.get("type")
                    not in ("function", "custom", "namespace", "tool_search")
                    for t in body.get("tools", [])
                )
            ):
                return self.send_error(403)
            body["store"] = False
            body.setdefault(
                "instructions",
                "You are Codex. Work only on the requested project task.",
            )
            event = {"sent": time.time(), "http": None}
            # Store counts only. No prompts, model replies or tool output.
            items = body.get("input", [])
            if isinstance(items, list):
                event["tool_outputs"] = sum(
                    str(item.get("type", "")).endswith("call_output")
                    for item in items
                    if isinstance(item, dict)
                )
                event["sandbox_error"] = any(
                    "bwrap:" in str(item.get("output", ""))
                    for item in items
                    if isinstance(item, dict)
                )
            if expired():
                return self.send_error(403)
            upstream = http.client.HTTPSConnection("chatgpt.com", timeout=60)
            try:
                upstream.connect()
                active["upstream"] = upstream.sock
                if expired():
                    return self.send_error(403)
                events.append(event)
                upstream.request(
                    "POST",
                    "/backend-api/codex/responses",
                    body=json.dumps(body).encode(),
                    headers={
                        "Content-Type": "application/json",
                        "Accept": "text/event-stream",
                        "Authorization": "Bearer " + access,
                        "originator": "codex_cli_rs",
                    },
                )
                res = upstream.getresponse()
                event["http"] = res.status
                if res.status != 200:
                    return self.send_error(502)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                while not expired() and (chunk := res.read1(16384)):
                    self.wfile.write(chunk)
            except (OSError, http.client.HTTPException):
                if not expired() and event["http"] is None:
                    self.send_error(502)
            finally:
                event["end"] = time.time()
                upstream.close()

    with socketserver.UnixStreamServer(str(path), Handler) as server:
        # Keep request counting serial. Shutdown must not wait for DNS or TLS.
        server.timeout = 0.1

        def serve():
            while not expired():
                server.handle_request()

        timer = threading.Timer(deadline - time.monotonic(), stop)
        timer.daemon = True
        timer.start()
        thread = threading.Thread(target=serve, daemon=True)
        thread.start()
        try:
            yield events
        finally:
            timer.cancel()
            stop()
            thread.join(timeout=1)
            path.unlink(missing_ok=True)
