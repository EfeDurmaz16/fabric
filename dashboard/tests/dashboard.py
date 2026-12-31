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
        env["FABRIC_DASHBOARD_CAPSULE_MODEL"] = "fixture-model" if fab else "cloud"
    if writable:
        env["FABRIC_PROJECT"] = str(project)
    binary = (
        Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/fabric-dashboard"
    )
    bundled = fab is not None and (Path(exe).parent / "fabric-dashboard").is_file()
    cmd = [exe, "dashboard"] if bundled else [binary.resolve()]
    proc = subprocess.Popen(cmd, cwd=project, env=env, text=True, stdout=subprocess.PIPE)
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
        for path in ["/api/fleet", "/api/machines", "/api/machines/this", "/api/batches/" + "a" * 64 + "/diff"]:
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
        for route in ["/api/plan", "/api/run", "/api/preview", "/api/verify", "/api/accept", "/api/remove", "/api/cancel"]:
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
        for key in action:
            incomplete = {k: v for k, v in action.items() if k != key}
            request("/api/invite", 403, incomplete, "{}")
        if not writable:
            request("/api/invite", 403, action, "{}")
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
        if fab is None:
            # The jobs are listed once for their names, not for every answer.
            _, data = request("/api/fleet", 200, auth)
            for answer in [fleet, json.loads(data)]:
                assert [row["title"] for row in answer["fleet"]["outcomes"]] == ["Fix login"]
            listings = home / "listings"
            assert listings.read_text() == "read\n"
            listings.unlink()
        if writable:
            assert fleet["project"] == project.name
            request("/api/fleet?batch=invalid", 400, auth)
        if writable and fab is None:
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
        request("/api/machines/--help", 400, auth)
        _, data = request("/api/machines", 200, auth)
        machines = json.loads(data)
        assert machines["error"] is None and machines["machines"][0]["this"]
        _, data = request("/api/machines/this", 200, auth)
        assert set(json.loads(data)) == {"os", "arch", "version", "slots", "agents"}
        if fab is None:
            # A peer with another home directory is still described.
            assert machines["machines"][1] == {"node": PRIMARY, "this": False, "connected": False, "name": "desk", "version": "0.4.0", "incompatible": True}
            _, data = request("/api/machines/" + PRIMARY, 200, auth)
            assert json.loads(data)["agents"] == {"claude": "signed_out", "codex": "missing"}
            assert b"private" not in data
        if writable:
            _, data = request("/api/invite", 200, action, "{}")
            assert json.loads(data)["command"].startswith("fabric join ")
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
        assert sorted(plan["files"]) == ["example.txt", "hello.txt"]
        # The owner can add a policy to a draft before approving it. The browser
        # cannot provide the policy or silently override a missing file.
        scope = {"goals": [["hello.txt"], ["example.txt"]]}
        policy = project / ".git/fabric-scope.json"
        if capsule:
            draft = {"from_plan": plan["digest"], "eligible_goals": [1]}
            request("/api/plan", 400, action, json.dumps({**draft, "scope": scope}))
            _, denied = request("/api/plan", 409, action, json.dumps(draft))
            assert b"fabric-scope.json" in denied and not fab("ps")["jobs"]
            policy.write_text(json.dumps(scope))
        # Rebind both orders on a real local CLI. Never submit a paid preview.
        for index in ((0, 1) if capsule else ()):
            rebind = {"from_plan": plan["digest"], "eligible_goals": [index]}
            request("/api/plan", 400, action, json.dumps({**rebind, "primary": PRIMARY}))
            request("/api/plan", 409, action, json.dumps({**rebind, "from_plan": "e" * 64}))
            _, body = request("/api/plan", 200, action, json.dumps(rebind))
            auto = json.loads(body)
            assert auto["scope"] == scope
            assert auto["digest"] != plan["digest"]
            assert auto["files"] == plan["files"] and auto["goals"] == plan["goals"]
            assert auto["automatic"] == {
                **fleet["capsule"], "goal_indices": [index], "max_starts": 1,
                "replay_safe": True,
            }
            for consent, status in [({}, 409), ({"replay_safe": True}, 409), ({"automatic": True}, 400)]:
                request("/api/run", status, action, json.dumps({"digest": auto["digest"], **consent}))
        if capsule:
            policy.unlink()
        assert not fab("ps")["jobs"]
        _, batch = request(
            "/api/run", 200, action, json.dumps({"digest": plan["digest"]})
        )
        batch = json.loads(batch)
        assert fab("ps", batch["batch"], "--watch")["succeeded"] == 2
        _, overview = request("/api/fleet", 200, auth)
        named = json.loads(overview)["fleet"]["outcomes"]
        assert sorted(row["title"] for row in named) == ["first", "second"]
        assert "usage" not in json.loads(overview)["fleet"]
        _, results = request("/api/fleet?batch=" + batch["batch"], 200, auth)
        fleet = json.loads(results)["fleet"]
        usage = fab("ps", batch["batch"])["usage"]
        assert fleet["usage"] == {k: v for k, v in usage.items() if k != "cost_usd"}
        rows = fleet["outcomes"]
        assert len(rows) == 2 and all(o["batch"] == batch["batch"] for o in rows)
        for row in rows:
            assert row["runner"] and row["route_reason"]
            assert row["queue_ms"] >= 0
            assert row["active_ms"] is None or row["active_ms"] >= 0
            assert row["cleanup"] is None and row["cost_usd"] is None
        _, shell = request("/", 200, {**cookie, "X-Inertia": "true"})
        assert not json.loads(shell)["props"]["fleet"]["jobs"]
        _, diff = request("/api/batches/" + batch["batch"] + "/diff", 200, auth)
        assert len(json.loads(diff)["alternatives"]) == 2
        selected = {"batch": batch["batch"], "jobs": batch["jobs"]}
        _, preview = request("/api/preview", 200, action, json.dumps(selected))
        data = json.loads(preview)
        assert not data["applied"] and sorted(data["files"]) == ["example.txt", "hello.txt"]
        assert data["project"] == project.name and data["head"]
        assert "+first" in data["patch"]
        assert data["verification"] is None
        request("/api/verify", 409, action, json.dumps({**selected, "digest": data["digest"]}))

        # Both edits work separately but this owner-installed check rejects the pair.
        script = project / ".git" / "fabric-verify"
        script.write_text("""if [ "$(cat hello.txt)" = first ] && [ "$(cat example.txt)" = second ]; then
  echo private-diagnostic >&2
  exit 1
fi
""")
        script.chmod(0o600)
        for job in batch["jobs"]:
            one = {**selected, "jobs": [job]}
            _, single = request("/api/preview", 200, action, json.dumps(one))
            one["digest"] = json.loads(single)["digest"]
            _, checked = request("/api/verify", 200, action, json.dumps(one))
            assert json.loads(checked)["verification"]["status"] == "passed"
        _, pending = request("/api/preview", 200, action, json.dumps(selected))
        pending = json.loads(pending)
        assert pending["verification"]["status"] == "pending"
        verify = {**selected, "digest": pending["digest"]}
        request("/api/accept", 409, action, json.dumps(verify))
        request("/api/accept", 409, action, json.dumps({**selected, "digest": data["digest"]}))
        request("/api/verify", 400, action, json.dumps({**verify, "script": "true"}))
        _, failed = request("/api/verify", 409, action, json.dumps(verify))
        assert b"private-diagnostic" not in failed
        assert (project / "hello.txt").read_text() == "original\n"
        assert (project / "example.txt").read_text() == "original\n"
        script.write_text('test "$(cat hello.txt)" = first\ntest "$(cat example.txt)" = second\n')
        request("/api/verify", 409, action, json.dumps(verify))
        _, pending = request("/api/preview", 200, action, json.dumps(selected))
        pending = json.loads(pending)
        verify["digest"] = pending["digest"]
        _, passed = request("/api/verify", 200, action, json.dumps(verify))
        passed = json.loads(passed)
        assert passed["verification"]["status"] == "passed"
        assert passed["digest"] != pending["digest"] and passed["patch"] == data["patch"]
        assert (project / "hello.txt").read_text() == "original\n"
        selected["digest"] = passed["digest"]
        wrong = {**selected, "jobs": batch["jobs"][1:]}
        request("/api/accept", 409, action, json.dumps(wrong))
        _, applied = request("/api/accept", 200, action, json.dumps(selected))
        assert json.loads(applied)["applied"]
        assert (project / "hello.txt").read_text() == "first\n"
        assert (project / "example.txt").read_text() == "second\n"
        preview = "automatic" if capsule else "local"
        print(f"HTTP {preview} preview, local run, diff, verification and apply passed with scripted Codex")
        return fleet
    finally:
        proc.terminate()
        proc.wait(timeout=10)


def real_fabric(binary, root, capsule=True):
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
if [ "${2:-}" != "--sandbox" ]; then
  fixture-codex "$@"
  if [ "$1" = exec ] && [ "$(cat hello.txt)" = second ]; then
    cp hello.txt example.txt
    echo original > hello.txt
  fi
  exit 0
fi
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
    (project / "example.txt").write_text("original\n")
    call("git", "init", "-q")
    call("git", "add", "hello.txt", "example.txt")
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
        test(binary, home / ".fabric", project, env, fabric, capsule=capsule)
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
  printf '{"batch":"%064d","digest":"%064d","goals":["one","two"],"files":["hello.txt"],"submitted":false,"capsule":{"primary":"%s","model":"cloud","goal_index":1,"replay_safe":true}}' 0 0 "$FABRIC_DASHBOARD_CAPSULE_PRIMARY"
  exit 0
fi
case "$*" in
  "ps --json") echo '{"jobs":["J"],"outcomes":[{"job":"J","state":"running","job_state":"active","harness":"codex"}],"left_out":0}' ;;
  "managed ls --json")
    echo read >> "$FABRIC_HOME/listings"
    echo '{"jobs":[{"job":"J","goal":"Fix login"}]}' ;;
  "node id --json") echo '{"node":{"node":"PEER","listen":"private"}}' ;;
  "node ls --json") echo '{"peers":[{"node":"PEER","addrs":["private"],"connected":false,"name":"desk","version":"0.4.0","incompatible":true}]}' ;;
  "doctor --json") echo '{"report":{"kind":"facts","facts":[{"name":"home","value":"private"}]}}' ;;
  "doctor --peer PEER --json")
    echo '{"reason":"preflight","data":{"report":{"peer":"PEER","rows":[{"fact":"home","here":"a","peer":"private","outcome":"refuse_always"},{"fact":"claude.version","peer":"2"},{"fact":"claude.login","peer":"no"}]}}}' >&2
    exit 1 ;;
  "invite --json") echo '{"command":"fabric join abc-1","code":"abc-1","ttl_ms":600000}' ;;
  *) exit 1 ;;
esac
""".replace("PEER", PRIMARY))
        exe.chmod(0o700)
        test(exe, home)
        test(exe, home, home)
        test(exe, home, capsule=True)
        test(exe, home, home, capsule=True)
        print("HTTP and Inertia contracts passed")
    if len(sys.argv) == 2:
        with tempfile.TemporaryDirectory() as tmp:
            real_fabric(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
