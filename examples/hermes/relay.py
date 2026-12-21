"""Host only. Relay a single text request through the Codex subscription."""

import contextlib
import json
import os
import sys
import tempfile
from pathlib import Path

MODEL = "gpt-6.2-sol"
ENDPOINT = "https://chatgpt.com/backend-api/codex"


def parse(request):
    if (
        request.get("model") != MODEL
        or request.get("tools")
        or request.get("functions")
    ):
        raise ValueError("Unexpected model or tools")
    messages = []
    for item in request["messages"]:
        role, content = item["role"], item["content"]
        if role not in ("user", "system", "assistant", "developer") or item.get(
            "tool_calls"
        ):
            raise ValueError("Invalid message")
        if isinstance(content, list):
            if not all(
                part["type"] == "text" and isinstance(part["text"], str)
                for part in content
            ):
                raise ValueError("Expected text")
            content = "".join(part["text"] for part in content)
        if not isinstance(content, str):
            raise TypeError("Expected string")
        messages.append({"role": role, "content": content})
    if not 1 <= len(messages) <= 16 or messages[-1]["role"] != "user":
        raise ValueError("Invalid turn")
    return messages


def run(messages):
    from hermes_cli.auth_codex import (
        _codex_access_token_is_expiring,
        _import_codex_cli_tokens,
        _save_codex_tokens,
        resolve_codex_runtime_credentials,
    )

    tokens = _import_codex_cli_tokens()
    del os.environ["CODEX_HOME"]
    if not tokens or _codex_access_token_is_expiring(tokens["access_token"], 180):
        raise RuntimeError("Login required")
    _save_codex_tokens(tokens)
    credentials = resolve_codex_runtime_credentials(read_only=True)
    if credentials["base_url"].rstrip("/") != ENDPOINT:
        raise RuntimeError("Invalid endpoint")
    from agent.auxiliary_client import CodexAuxiliaryClient, _create_openai_client

    client = _create_openai_client(
        base_url=ENDPOINT, api_key=credentials["api_key"], max_retries=0
    )
    with contextlib.closing(CodexAuxiliaryClient(client, MODEL)) as codex:
        reply = codex.chat.completions.create(
            model=MODEL, messages=messages, timeout=40
        )
        text = reply.choices[0].message.content
        if not text or credentials["api_key"] in text:
            raise ValueError("Invalid answer")
        return {
            "text": text,
            "input_tokens": reply.usage.prompt_tokens,
            "output_tokens": reply.usage.completion_tokens,
        }


if __name__ == "__main__":
    try:
        messages = parse(json.loads(sys.stdin.buffer.read(65537)))
        codex_home = str(
            Path(os.environ.get("CODEX_HOME", Path.home() / ".codex")).resolve()
        )
        os.environ.clear()
        with tempfile.TemporaryDirectory() as root, open(os.devnull, "w") as sink:
            os.environ.update(
                HOME=root,
                HERMES_HOME=root + "/.hermes",
                CODEX_HOME=codex_home,
                PATH=f"{Path(sys.executable).parent}:/usr/bin:/bin",
            )
            os.chdir(root)
            with contextlib.redirect_stdout(sink), contextlib.redirect_stderr(sink):
                result = run(messages)
        print(json.dumps(result))
    except Exception as exc:  # noqa: BLE001 - redact provider responses
        sys.exit("Relay failed: " + type(exc).__name__)
