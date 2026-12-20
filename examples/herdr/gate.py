"""A single job, one provider and a short lived, bounded local capability."""
import contextlib
import http.client
import http.server
import json
import secrets
import threading
import time

MODEL = "openai/gpt-5.4-nano"


@contextlib.contextmanager
def gateway(token, intervals=None):
    secret = secrets.token_hex(32)

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            if (self.path != "/v1/responses" or
                    self.headers.get("Authorization") != "Bearer " + secret or
                    self.headers.get("Transfer-Encoding") or
                    self.headers.get("Content-Encoding") or self.server.remaining <= 0):
                return self.send_error(403)
            size = self.headers.get("Content-Length", "")
            if not size.isdigit() or not 0 < int(size) <= 512000:
                return self.send_error(413)
            data = self.rfile.read(int(size))
            if json.loads(data).get("model") != MODEL:
                return self.send_error(403)
            self.server.remaining -= 1
            started = time.monotonic()
            upstream = http.client.HTTPSConnection("ai-gateway.vercel.sh", timeout=60)
            try:
                upstream.request("POST", "/codex/v1/responses", body=data, headers={
                    "Content-Type": "application/json", "Accept": "text/event-stream",
                    "Authorization": "Bearer " + token})
                res = upstream.getresponse()
                print("Gateway HTTP", res.status, flush=True)
                if res.status != 200:
                    self.server.remaining = 0
                    return self.send_error(502)
                self.send_response(200)
                self.send_header("Content-Type", res.getheader("Content-Type"))
                self.end_headers()
                while chunk := res.read1(16384):
                    self.wfile.write(chunk)
                if intervals is not None:
                    intervals.append((started, time.monotonic()))
            finally:
                upstream.close()

    class Server(http.server.HTTPServer):
        def get_request(self):
            sock, addr = super().get_request()
            sock.settimeout(8)
            return sock, addr

    with Server(("127.0.0.1", 0), Handler) as server:
        server.remaining = 4
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield server.server_port, secret
        finally:
            server.shutdown()
