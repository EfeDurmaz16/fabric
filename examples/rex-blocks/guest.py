"""Boot one short lived worker in a private, network isolated Linux sandbox."""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def configure(config):
    (config / "config.toml").write_text("""
developer_instructions = "Use the fabric_edits MCP tools read_text and replace_once for edits to root files. If command execution is unavailable, report that tests need to run on the host."
model_provider = "fabric"
approval_policy = "never"
web_search = "disabled"
sandbox_mode = "workspace-write"
model_reasoning_effort = "low"
[model_providers.fabric]
name = "Rex session"
base_url = "http://127.0.0.1:19445/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
[mcp_servers.fabric_edits]
command = "/usr/local/bin/python3"
args = ["-I", "/tmp/edits.py"]
enabled_tools = ["read_text", "replace_once"]
tools.read_text.approval_mode = "approve"
tools.replace_once.approval_mode = "approve"
""")


def main(mac):
    os.umask(0o077)
    home = Path(tempfile.mkdtemp(dir="/home/lab"))
    state = home / "state"
    state.mkdir()
    config = home / ".codex"
    config.mkdir()
    configure(config)
    env = {
        "HOME": str(home),
        "FABRIC_HOME": str(state),
        "LANG": "C.UTF-8",
        "PATH": "/usr/local/bin:/usr/bin:/bin:/tmp",
    }
    with (home / "log").open("wb") as log:
        proc = subprocess.Popen(
            [
                "/tmp/fabric",
                "--json",
                "serve",
                "--listen",
                "127.0.0.1:19446",
                "--wire",
                "tcp-tls",
            ],
            cwd=home,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=log,
            start_new_session=True,
        )
        node = json.loads(proc.stdout.readline())["node"]["node"]
        subprocess.run(
            ["/tmp/fabric", "node", "add", mac],
            check=True,
            cwd=home,
            env=env,
            stdout=log,
            stderr=log,
            timeout=5,
        )
        print(node, flush=True)


if __name__ == "__main__":
    main(*sys.argv[1:])
