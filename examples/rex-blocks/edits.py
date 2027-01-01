"""Workspace-only stdio tools for Codex inside one disposable worker."""

import json
import os
import re
import stat
import sys
from pathlib import Path


def schema(name, description, fields):
    return {
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": {k: {"type": "string"} for k in fields},
            "required": fields,
            "additionalProperties": False,
        },
    }


TOOLS = [
    schema(
        "read_text",
        "Read an existing text file in the Fabric workspace root.",
        ["file"],
    ),
    schema(
        "replace_once",
        "Replace one exact, unique string in a workspace root text file. Returns updated text.",
        ["file", "old", "new"],
    ),
]


def apply(name, values):
    file = values["file"]
    if name not in ("read_text", "replace_once") or not re.fullmatch(
        r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}", file
    ):
        raise ValueError
    mode = os.O_RDWR if name == "replace_once" else os.O_RDONLY
    with os.fdopen(
        os.open(file, mode | os.O_NOFOLLOW | os.O_NONBLOCK), "r+b" if mode else "rb"
    ) as handle:
        info = os.fstat(handle.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_size > 32000:
            raise ValueError
        text = handle.read(32001).decode()
        if name == "replace_once":
            old = values["old"]
            if not old or text.count(old) != 1:
                raise ValueError
            text = text.replace(old, values["new"])
            if len(text.encode()) > 32000 or "\0" in text:
                raise ValueError
            handle.seek(0)
            handle.write(text.encode())
            handle.truncate()
        return text


def answer(method, params):
    if method == "initialize":
        return {
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fabric_edits", "version": "1.0.0"},
        }
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "ping":
        return {}
    if method != "tools/call":
        return None
    try:
        text = apply(params["name"], params["arguments"])
        failed = False
    except (OSError, ValueError, KeyError, TypeError):
        text = "Expected an existing root text file and one exact match."
        failed = True
    return {"isError": failed, "content": [{"type": "text", "text": text}]}


if __name__ == "__main__":
    here = Path.cwd()
    if (
        here.name != "work"
        or here.parent.parent != Path.home() / "fabric/jobs"
        or not re.fullmatch("[0-9A-Z]{26}", here.parent.name)
    ):
        sys.exit("Not a Fabric job workspace")
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        result = answer(message["method"], message.get("params", {}))
        reply = {"jsonrpc": "2.0", "id": message["id"]}
        if result is None:
            reply["error"] = {"code": -32601, "message": "Unknown method"}
        else:
            reply["result"] = result
        print(json.dumps(reply), flush=True)
