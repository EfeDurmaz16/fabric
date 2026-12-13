"""Exercise the authenticated HTTP boundary on an ephemeral loopback port."""

from http.client import HTTPConnection
import json
import os
from pathlib import Path
import subprocess
import tempfile
import runpy
import signal
import sys
import time
from urllib.parse import urlsplit


PRIMARY = "fab1aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaq"


def test(exe, home, project=None, environ=None, fab=None, capsule=False):
    writable = project is not None
    env = {**(environ or os.environ), "FABRIC_HOME": str(home), "FABRIC_BIN": str(exe)}
    env.pop("FABRIC_DASHBOARD_PORT", None)
    env.pop("FABRIC_PROJECT", None)
    env.pop("FABRIC_DASHBOARD_CAPSULE_PRIMARY", None)
    env.pop("FABRIC_DASHBOARD_CAPSULE_MODEL", None)
    if capsule:
        env["FABRIC_DASHBOARD_CAPSULE_PRIMARY"] = PRIMARY
        env["FABRIC_DASHBOARD_CAPSULE_MODEL"] = "cloud"
    if writable:
        env["FABRIC_PROJECT"] = str(project)
    binary = (
        Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/fabric-dashboard"
    )
    proc = subprocess.Popen([binary], env=env, text=True, stdout=subprocess.PIPE)
    try:
        entry = urlsplit(proc.stdout.readline().strip())
        assert entry.hostname == "127.0.0.1"
        origin = "http://" + entry.netloc

        def request(route, status, headers=None, post=None):
            conn = HTTPConnection(entry.hostname, entry.port, timeout=10)
            try:
                conn.request("POST" if post else "GET", route, post, headers or {})
                reply = conn.getresponse()
                body = reply.read()
                assert reply.status == status, (route, reply.status, body[:120])
                assert reply.getheader("cache-control") == "no-store"
                return reply, body
            finally:
                conn.close()

        request("/open", 200)
        request("/api/fleet", 403)
        request("/session", 403, {"Origin": "https://invalid.example"}, entry.fragment)
        login, session = request("/session", 200, {"Origin": origin}, entry.fragment)
        request("/session", 403, {"Origin": origin}, entry.fragment)
        cookie = {"Cookie": login.getheader("set-cookie").split(";")[0]}
        token = json.loads(session)["token"]
        assert (
            len(token) == 64
            and token != entry.fragment
            and token not in cookie["Cookie"]
        )
        auth = {**cookie, "X-Fabric-Token": token}
        for path in ["/api/fleet", "/api/batches/" + "a" * 64 + "/diff"]:
            request(path, 403, cookie)
            request(path, 403, {"X-Fabric-Token": token})
            request(path, 403, {**cookie, "X-Fabric-Token": entry.fragment})
        request("/", 403, {**cookie, "Host": "bad.example"})
        request("/", 403, {**cookie, "Sec-Fetch-Site": "cross-site"})
        _, page = request("/", 200, cookie)
        assert b"Dashboard" in page and b"/app.js" in page, page[:200]
        _, response = request("/", 200, {**cookie, "X-Inertia": "true"})
        inertia = json.loads(response)
        assert inertia["component"] == "Dashboard"
        assert "capsule" not in inertia["props"]
        assert not inertia["props"]["writable"]
        assert not inertia["props"]["project"]
        assert not inertia["props"]["fleet"]["jobs"]
        assert token.encode() not in page and token.encode() not in response
        action = {
            **auth,
            "Origin": origin,
            "Content-Type": "application/json",
            "X-Fabric-Action": "1",
        }
        for route in ["/api/plan", "/api/run", "/api/preview", "/api/accept"]:
            for key in action:
                incomplete = action.copy()
                del incomplete[key]
                request(route, 403, incomplete, "{}")
            request(route, 403, {**action, "Content-Type": "text/plain"}, "{}")
            request(route, 403, {**action, "Origin": "http://127.0.0.1:1"}, "{}")
            request(route, 400 if writable else 403, action, "{}")
        if writable:
            _, failure = request(
                "/api/run", 409, action, json.dumps({"digest": "1" * 64})
            )
            assert "Preview" in json.loads(failure)["error"]
            _, failure = request(
                "/api/accept",
                409,
                action,
                json.dumps({"batch": "a" * 64, "jobs": ["0" * 26], "digest": "2" * 64}),
            )
            assert "Preview" in json.loads(failure)["error"]
        request("/api/arbitrary", 403, action, "{}")
        request("/api/plan", 413, action, "x" * 16385)
        for path in ["/app.css", "/app.js"]:
            _, data = request(path, 200, cookie)
            assert data, path
        for font in ["sans", "medium", "mono", "serif"]:
            _, data = request("/assets/" + font + ".woff2", 200, cookie)
            assert data.startswith(b"wOF2")
        _, data = request("/api/fleet", 200, auth)
        fleet = json.loads(data)
        assert fleet["error"] is None and fleet["writable"] == writable
        if writable:
            assert fleet["project"] == project.name
            _, reply = request(
                "/api/plan",
                200 if capsule else 400,
                action,
                json.dumps({"objective": "test", "agents": 2, "capsule": True}),
            )
            if capsule:
                assert fleet["capsule"] == {"primary": PRIMARY, "model": "cloud"}
                preview = json.loads(reply)
                assert preview["capsule"] == {
                    **fleet["capsule"], "goal_index": 1, "replay_safe": True,
                }
                assert not preview["submitted"]
                approval = {"digest": preview["digest"]}
                request("/api/run", 409, action, json.dumps(approval))
                for consent, expected in [(False, 409), ("true", 400), (True, 200)]:
                    request(
                        "/api/run", expected, action,
                        json.dumps({**approval, "replay_safe": consent}),
                    )
                request("/api/run", 400, action, json.dumps({
                    "digest": preview["digest"], "capsule": True,
                }))
        if not (writable and capsule):
            assert "capsule" not in fleet
        request("/api/batches/--help/diff", 404, auth)
        request("/api/batches/" + "a" * 64 + "/diff", 404, auth)
        if fab is None:
            return fleet
        _, plan = request(
            "/api/plan",
            200,
            action,
            json.dumps({"objective": "Improve greetings", "agents": 2}),
        )
        plan = json.loads(plan)
        assert plan["model"] == "fixture-model"
        assert plan["goals"] == ["first", "second"] and not plan["submitted"]
        _, batch = request(
            "/api/run", 200, action, json.dumps({"digest": plan["digest"]})
        )
        batch = json.loads(batch)
        assert fab("ps", batch["batch"], "--watch")["succeeded"] == 2
        _, results = request("/api/fleet", 200, auth)
        rows = json.loads(results)["fleet"]["outcomes"]
        assert len(rows) == 2 and all(o["batch"] == batch["batch"] for o in rows)
        _, shell = request("/", 200, {**cookie, "X-Inertia": "true"})
        assert not json.loads(shell)["props"]["fleet"]["jobs"]
        _, diff = request("/api/batches/" + batch["batch"] + "/diff", 200, auth)
        assert len(json.loads(diff)["alternatives"]) == 2
        selected = {"batch": batch["batch"], "jobs": batch["jobs"][:1]}
        _, preview = request("/api/preview", 200, action, json.dumps(selected))
        data = json.loads(preview)
        assert not data["applied"] and data["files"] == ["hello.txt"]
        assert data["project"] == project.name and data["head"]
        assert "+first" in data["patch"]
        selected["digest"] = data["digest"]
        _, applied = request("/api/accept", 200, action, json.dumps(selected))
        assert json.loads(applied)["applied"]
        assert (project / "hello.txt").read_text() == "first\n"
        print("HTTP plan, run, diff, preview and apply passed with scripted Codex")
        return fleet
    finally:
        proc.terminate()
        proc.wait(timeout=10)


def real_fabric(binary, root):
    """Exercise a disposable daemon, Git checkout and scripted Codex without inference."""
    script = Path(__file__).resolve().parents[2] / "scripts" / "zero-fleet-smoke.py"
    home, project, tools = [root / name for name in ("home", "repo", "bin")]
    for directory in (home, project, tools):
        directory.mkdir()
    (home / ".codex").mkdir()
    (home / ".codex/config.toml").write_text('model = "fixture-model"\n')
    harness = tools / "fixture-codex"
    harness.write_text(runpy.run_path(str(script))["CODEX"])
    harness.chmod(0o700)
    codex = tools / "codex"
    codex.write_text("""#!/bin/sh
set -eu
if [ "${2:-}" != "--sandbox" ]; then exec fixture-codex "$@"; fi
cat >/dev/null
while [ "$1" != "--output-schema" ]; do shift; done
echo '{"goals":["first","second"]}' >"$4"
""")
    codex.chmod(0o700)
    env = {
        "HOME": str(home),
        "PATH": f"{tools}:/usr/bin:/bin",
        "GIT_CONFIG_NOSYSTEM": "1",
        "LC_ALL": "C",
    }

    def call(*args):
        return subprocess.check_output(
            args, cwd=project, env=env, text=True, timeout=30
        )

    def fabric(*args):
        return json.loads(call(str(binary), *args, "--json"))

    (project / "hello.txt").write_text("original\n")
    call("git", "init", "-q")
    call("git", "add", "hello.txt")
    call(
        "git",
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-qm",
        "input",
    )
    (home / "release").touch()
    init = fabric("init")
    assert init["started"] and init["pid"] > 1
    try:
        test(binary, home / ".fabric", project, env, fabric)
    finally:
        try:
            os.kill(init["pid"], signal.SIGTERM)
        except ProcessLookupError:
            pass
        for _ in range(100):
            if not (home / ".fabric/fabric.sock").exists():
                break
            time.sleep(0.05)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        exe = home / "fabric"
        exe.write_text("""#!/bin/sh
if [ "$1" = run ] && [ "$2" = --approve ]; then
  test "$*" = "run --approve $(printf '%064d' 0) --json" || exit 1
  printf '{"batch":"%064d","jobs":["01J123456789ABCDEFGHJKMNPQ","01J123456789ABCDEFGHJKMNPR"]}' 0
  exit 0
fi
if [ "$1" = run ]; then
  test "$*" = "run --agents 2 --capsule-last $FABRIC_DASHBOARD_CAPSULE_PRIMARY --capsule-model cloud --replay-safe --json -- test" || exit 1
  printf '{"digest":"%064d","goals":["one","two"],"submitted":false,"capsule":{"primary":"%s","model":"cloud","goal_index":1,"replay_safe":true}}' 0 "$FABRIC_DASHBOARD_CAPSULE_PRIMARY"
  exit 0
fi
test "$*" = "ps --json" || exit 1
echo '{"jobs":[],"outcomes":[],"left_out":0}'
""")
        exe.chmod(0o700)
        test(exe, home)
        test(exe, home, home)
        test(exe, home, capsule=True)
        test(exe, home, home, capsule=True)
        print("HTTP and Inertia contracts passed")
    if len(sys.argv) == 2:
        with tempfile.TemporaryDirectory() as tmp:
            real_fabric(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
