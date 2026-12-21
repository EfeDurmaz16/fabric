"""One isolated Hermes turn. No tool or credential leaves the host."""

import json
import os
import re
import sqlite3
import sys
from pathlib import Path

if not __debug__:
    raise RuntimeError("Guest validation requires Python assertions")

home = Path.cwd() / "home"
home.mkdir(exist_ok=True)
(home / "config.yaml").write_text(
    "auxiliary:\n  title_generation:\n    enabled: false\n"
)
os.environ.update(HERMES_HOME=str(home), HOME=str(home), NO_PROXY="127.0.0.1")

from hermes_state import SessionDB
from run_agent import AIAgent

phase, sid = sys.argv[1:]
path = Path("calc.py")
good = "def add(a,b):\n    return a+b\n"
db = SessionDB()
history = db.get_messages_as_conversation(sid)
if phase == "a":
    nonce = Path("nonce").read_text().strip()
    assert not history and re.fullmatch("[a-f0-9]{12,32}", nonce)
    assert path.read_text() == good.replace("+", "-")
    prompt = (
        f"Remember this receipt for later: {nonce}. "
        "Fix the subtraction bug. Return only the corrected Python source, "
        "preserving whitespace. No markdown.\n" + path.read_text()
    )
    expected = good
else:
    assert phase == "b" and path.read_text() == good
    assert [m["role"] for m in history] == ["user", "assistant"]
    nonce = re.search(r"receipt for later: ([a-f0-9]+)", history[0]["content"])[1]
    prompt = (
        "Return only three lines. First, the receipt from my previous message "
        "as plain text. Then exactly these two Python lines without markdown:\n"
        "def twice(x):\n    return add(x,x)"
    )
    expected = "def twice(x):\n    return add(x,x)\n"

agent = AIAgent(
    model="gpt-6.2-sol",
    provider="custom",
    api_mode="chat_completions",
    base_url=f"http://127.0.0.1:{int(os.environ['HF_BRIDGE_PORT'])}/v1",
    api_key="local-placeholder",
    session_id=sid,
    session_db=db,
    enabled_toolsets=[],
    skip_context_files=True,
    skip_memory=True,
    skip_background_review=True,
    quiet_mode=True,
    max_iterations=1,
)
assert not agent.tools and not agent.valid_tool_names and agent.session_id == sid
result = agent.run_conversation(prompt, conversation_history=history)
assert not result.get("failed")
answer = (
    result["final_response"]
    .strip()
    .removeprefix("```python\n")
    .removesuffix("```")
    .strip()
)
if phase == "b":
    receipt, answer = answer.split("\n", 1)
    assert receipt.strip() == nonce
assert answer.strip() + "\n" == expected
agent.close()
db.close()
db = SessionDB()
saved = db.get_messages_as_conversation(sid)
assert len(saved) == len(history) + 2
db.close()
if phase == "a":
    with (
        sqlite3.connect(home / "state.db") as conn,
        sqlite3.connect("snapshot.db") as backup,
    ):
        conn.backup(backup)
path.write_text((good if phase == "b" else "") + expected)
print(json.dumps({"session": sid, "messages": len(saved), "phase": phase}))
