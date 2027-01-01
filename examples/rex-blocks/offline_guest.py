"""Run only in a fresh disposable offline container with Codex and its helpers."""

import http.server
import json
import os
import subprocess
import threading
from pathlib import Path

import guest


class Mock(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def event(data):
            self.wfile.write(
                (
                    "event: " + data["type"] + "\ndata: " + json.dumps(data) + "\n\n"
                ).encode()
            )

        index = self.server.i
        self.server.i += 1
        assert (
            self.headers.get("Authorization") is None and body["model"] == "gpt-6.2-sol"
        )
        event({"type": "response.created", "response": {"id": "r" + str(index)}})
        if index == 0:
            item = {
                "type": "custom_tool_call",
                "name": "exec",
                "namespace": "functions",
                "input": 'text(await tools.mcp__fabric_edits__replace_once({file:"demo.py",old:"world",new:"test"}))',
                "call_id": "call_1",
                "id": "ctc_1",
            }
        else:
            item = {
                "type": "message",
                "role": "assistant",
                "id": "msg_1",
                "content": [{"type": "output_text", "text": "done"}],
            }
        event({"type": "response.output_item.added", "item": item, "output_index": 0})
        event({"type": "response.output_item.done", "item": item, "output_index": 0})
        event(
            {
                "type": "response.completed",
                "response": {"id": "r" + str(index), "output": []},
            }
        )


root = Path("/home/lab")
config = root / ".codex"
config.mkdir()
guest.configure(config)
env = {"HOME": str(root), "PATH": "/usr/local/bin:/usr/bin:/bin:/tmp"}
work = os.path.join(env["HOME"], "fabric/jobs/00000000000000000000000001/work")
os.makedirs(work)
os.chdir(work)
Path("demo.py").write_text("hello world")
with http.server.HTTPServer(("127.0.0.1", 19445), Mock) as srv:
    srv.i = 0
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    subprocess.run(
        [
            "/tmp/codex",
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            "workspace-write",
            "-m",
            "gpt-6.2-sol",
            "test",
        ],
        env=env,
        capture_output=True,
        check=True,
        timeout=45,
    )

    assert Path("demo.py").read_text() == "hello test"
    print("Real Linux Codex + scripted Responses: guest edit passed")
