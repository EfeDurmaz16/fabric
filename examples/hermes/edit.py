"""One fixed, tool-free Hermes inference. Use the pinned stock Python environment."""

import contextlib
import json
import os
import sys
import tempfile
import time
from pathlib import Path

MODEL = "gpt-6.2-sol"
EXPECTED = "def add(a,b):\n    return a+b\n"


def infer(metrics):
    from hermes_cli.auth_codex import (
        _codex_access_token_is_expiring,
        _import_codex_cli_tokens,
        _save_codex_tokens,
        resolve_codex_runtime_credentials,
    )

    tokens = _import_codex_cli_tokens()
    del os.environ["CODEX_HOME"]
    if not tokens or _codex_access_token_is_expiring(tokens["access_token"], 1800):
        raise RuntimeError("login required")
    _save_codex_tokens(tokens)
    credentials = resolve_codex_runtime_credentials(read_only=True)
    if credentials["base_url"].rstrip("/") != "https://chatgpt.com/backend-api/codex":
        raise RuntimeError("unexpected endpoint")
    from run_agent import AIAgent

    metrics["stage"] = "agent"
    agent = AIAgent(
        model=MODEL,
        provider="openai-codex",
        api_mode="codex_responses",
        base_url=credentials["base_url"],
        api_key=credentials["api_key"],
        enabled_toolsets=[],
        skip_context_files=True,
        skip_memory=True,
        skip_background_review=True,
        quiet_mode=True,
        max_iterations=1,
    )
    if agent.tools or agent.valid_tool_names:
        metrics["tool_count"] = len(agent.tools)
        raise RuntimeError("unexpected tools")
    metrics["stage"] = "inference"
    start = time.monotonic()
    result = agent.run_conversation(
        "Fix calc.py so add(3,2) equals 5. Change only the minus sign to a plus. "
        "Return just the two lines of Python without markdown. Preserve whitespace.\n"
        "def add(a,b):\n    return a-b\n"
    )
    metrics["inference_ms"] = round(1000 * (time.monotonic() - start))
    for key in ("session_input_tokens", "session_output_tokens"):
        value = getattr(agent, key, None)
        if isinstance(value, int):
            metrics[key] = value
    answer = (result.get("final_response") or "").rstrip("\n") + "\n"
    if result.get("failed") or answer != EXPECTED:
        text = str(result).lower()
        metrics["signals"] = [
            k
            for k in (
                "unsupported",
                "rate limit",
                "unauthorized",
                "quota",
                "401",
                "403",
                "429",
                "400",
                "timeout",
                "not supported",
                "invalid model",
                "python",
            )
            if k in text
        ]
        raise RuntimeError("invalid response")
    metrics["stage"] = "verified"
    return answer


if __name__ == "__main__":
    metrics = {"stage": "auth", "model": MODEL}
    codex = str(Path(os.environ.get("CODEX_HOME", Path.home() / ".codex")).resolve())
    os.environ.clear()
    try:
        with tempfile.TemporaryDirectory() as root, open(os.devnull, "w") as sink:
            os.environ.update(
                HOME=root,
                HERMES_HOME=root + "/.hermes",
                CODEX_HOME=codex,
                PATH=f"{Path(sys.executable).parent}:/usr/bin:/bin",
            )
            os.chdir(root)
            with contextlib.redirect_stdout(sink), contextlib.redirect_stderr(sink):
                answer = infer(metrics)
    except Exception as exc:  # noqa: BLE001 - redact all provider errors
        metrics["error"] = type(exc).__name__
        sys.exit(1)
    finally:
        print(json.dumps(metrics), file=sys.stderr)
    sys.stdout.write(answer)
