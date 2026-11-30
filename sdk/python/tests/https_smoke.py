"""Run installed Python and npm packages against a real TLS gateway and authority.

Run venv/bin/python -I https_smoke.py PATH_TO_FABRIC NPM_CONSUMER_DIRECTORY.
"""

from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import time
import tempfile
from urllib.parse import urlsplit

import fabric_jobs
from fabric_jobs import FabricClient, TlsVerificationError

# Under -I only the test helpers need a source path. Both SDKs come from packages.
sys.path.append(str(Path(__file__).resolve().parent))
from installed_smoke import refused, serve


def issue_certificate(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, capture_output=True, check=True, timeout=30)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=Fabric smoke CA", "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
            "-keyout", "server.key", "-out", "server.csr")
    (root / "extensions").write_text("basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n"
                                     "subjectAltName=IP:127.0.0.1\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-set_serial", "1", "-days", "1", "-extfile", "extensions", "-out", "server.pem")


@contextmanager
def gateway(authority, root, listen="127.0.0.1:0"):
    with subprocess.Popen([
        authority.binary, "gateway", "--authority", authority.id, "--listen", listen,
        "--cert", root / "server.pem", "--key", root / "server.key",
    ], env=authority.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True) as process:
        try:
            with selectors.DefaultSelector() as ready:
                ready.register(process.stdout, selectors.EVENT_READ)
                if not ready.select(15):
                    raise AssertionError("HTTPS gateway did not announce its address")
                yield json.loads(process.stdout.readline())["endpoint"]
        finally:
            process.kill()


def main(binary, consumer):
    assert sys.prefix != sys.base_prefix
    assert Path(fabric_jobs.__file__).resolve().is_relative_to(Path(sys.prefix).resolve())
    assert (consumer / "node_modules/@fabric-jobs/client").is_dir()
    js = Path(__file__).with_name("https_consumer.mjs").read_text()
    with tempfile.TemporaryDirectory(prefix="fht-", dir="/tmp") as directory:
        root = Path(directory).resolve()
        issue_certificate(root)
        with ExitStack() as services:
            authority = root / "authority"
            node = services.enter_context(serve(binary, authority, with_acp_fixture=True))
            endpoint = services.enter_context(gateway(node, root))

            def restart_services(check_outage):
                services.close()
                check_outage()
                restarted = services.enter_context(serve(binary, authority, with_acp_fixture=True, reuse_existing=True))
                assert restarted.id == node.id
                reopened = services.enter_context(gateway(restarted, root, urlsplit(endpoint).netloc))
                assert reopened == endpoint
                return restarted

            # An unregistered destination keeps the job parked without running any harness.
            with serve(binary, root / "destination") as destination:
                pin = destination.id
            ca = root / "ca.pem"
            consumer_env = {"PATH": os.environ["PATH"], "HOME": str(consumer)}

            def mint(actor, operations, *scope):
                permissions = [arg for op in operations for arg in ("--allow", op)]
                return node.cli("facade", "mint", "--actor", actor, "--ttl-ms", "120000",
                                "--node", pin, *permissions, *scope)["token"]["bearer"]

            def python(token):
                return FabricClient.from_https(endpoint, token, ca_file=ca)

            def javascript(action, token, **args):
                body = {"endpoint": endpoint, "token": token, "ca": str(ca), "action": action, **args}
                result = subprocess.run(
                    ["node", "--input-type=module", "--eval", js], input=json.dumps(body),
                    cwd=consumer, env=consumer_env, stdout=subprocess.PIPE, text=True, check=True, timeout=30,
                )
                return json.loads(result.stdout)

            writer = mint("https-writer", ["submit"])
            spec = {"goal": "HTTPS smoke", "source": {"kind": "empty"}, "harness": {"kind": "codex"},
                    "acceptance": [], "policy": {"pin": pin}}
            created = python(writer).submit("https-submit", **spec)
            job = created.job
            replay = javascript("retry", writer, spec=spec)
            assert replay["replayed"] and replay["operation"] == created.operation and replay["job"] == job

            reader = mint("https-reader", [], "--job", job)
            try:
                FabricClient.from_https(endpoint, reader).inspect(job)
            except TlsVerificationError:
                pass
            else:
                raise AssertionError("client trusted an unknown certificate")
            refused(lambda: python(reader).inspect("7ZZZZZZZZZZZZZZZZZZZZZZZZZ"), "scope", "job")
            cli = subprocess.run(
                [Path(sys.executable).with_name("fbrc"), "--endpoint", endpoint, "--ca-file", ca, "inspect", job],
                input=reader + "\n", cwd=consumer, env=consumer_env, capture_output=True, text=True, timeout=15,
            )
            assert cli.returncode == 0 and json.loads(cli.stdout)["job_id"] == job

            control = mint("https-control", ["checkpoint", "continue", "cancel"], "--job", job)
            moved = javascript("move", control, job=job, spec=spec)
            retry = python(control).move(job, "https-move", pin=pin)
            assert retry.replayed and retry.operation == moved["operation"]
            first = javascript("read", reader, job=job, cursor=None)
            assert first["events"] and first["next"] == first["events"][-1]["seq"]
            cursor = first["next"]
            cancelled = python(control).cancel(job, "https-cancel", reason="fixture cleanup")
            replay = javascript("cancel", control, job=job)
            assert replay["replayed"] and replay["operation"] == cancelled.operation
            resumed = javascript("read", reader, job=job, cursor=cursor)
            assert resumed["events"] and all(int(e["seq"]) > int(cursor) for e in resumed["events"])
            closed = python(reader).watch(job, after=resumed["next"], wait_ms=0)
            assert not closed.events and closed.closed == "finished"
            assert python(reader).inspect(job).state == "cancelled"
            reconnect(consumer, consumer_env, endpoint, ca, node, root, restart_services)
            print("Installed Python, fbrc and Node consumers passed HTTPS lifecycle, replay, authority restart and read grant rotation checks.")


def reconnect(consumer, consumer_env, endpoint, ca, node, root, restart_services):
    workspace = root / "work"
    workspace.mkdir()
    (workspace / "README.md").write_text("The reconnect fixture starts from this snapshot.\n")
    snapshot = node.cli("managed", "import", str(workspace))["snapshot"]["snapshot"]
    writer = node.cli("facade", "mint", "--actor", "reconnect-writer", "--ttl-ms", "120000",
                      "--allow", "submit", "--node", node.id)["token"]["bearer"]
    job = FabricClient.from_https(endpoint, writer, ca_file=ca).submit(
        "https-reconnect", goal="Say hello", source={"kind": "snapshot", "snapshot": snapshot},
        harness={"kind": "acp", "program": "fabric-fake-agent", "args": []},
        policy={"pin": node.id},
    ).job
    read_grant = node.cli("facade", "mint", "--actor", "reconnect-reader", "--ttl-ms", "120000",
                          "--job", job, "--allow", "inspect", "--allow", "watch")["token"]
    reader = read_grant["bearer"]

    observer = FabricClient.from_https(endpoint, reader, ca_file=ca)
    for _ in range(150):
        attempts = observer.inspect(job).data["job"]["attempts"]
        if attempts and attempts[-1]["status"] == "succeeded":
            break
        time.sleep(0.1)
    else:
        raise AssertionError(f"ACP fixture did not succeed: {attempts!r}")
    assert attempts[-1]["initial_checkpoint"] == snapshot, attempts

    # Keep test output and cursor state fresh even when reusing the same install.
    external = Path(tempfile.mkdtemp(prefix="reconnect-", dir=consumer))
    script = external / "reconnect.mjs"
    script.write_bytes((consumer / "node_modules/@fabric-jobs/client/examples/reconnect.mjs").read_bytes())
    state = external / "reconnect.json"

    def read(*args):
        result = subprocess.run(
            ["node", script, endpoint, ca, state, *args], input=reader + "\n", cwd=consumer,
            env=consumer_env, capture_output=True, text=True, check=True, timeout=30,
        )
        return json.loads(result.stdout)

    first = read(job)
    assert first["job"] == job and first["after"] is None and first["next"] is not None, first
    assert first["attempts"][-1]["initialCheckpoint"] == snapshot, first
    address = urlsplit(endpoint)
    assert json.loads(state.read_text()) == {
        "version": 1, "origin": f"{address.scheme}://{address.netloc}", "job": job, "cursor": first["next"],
    }

    # A separate operator operation reaches the real authority after the first
    # process exits. The second process gets only the persisted connection state.
    note = "Recorded while the client was disconnected"
    node.cli("managed", "note", job, "--decision", note, "--reason", "HTTPS reconnect smoke",
             "--operation-key", "reconnect-note")
    again = read()
    assert again["job"] == job and again["after"] == first["next"], again
    assert again["attempts"] == first["attempts"], again
    assert any(event["event"]["kind"] == "note_recorded" and note in json.dumps(event["event"])
               for event in again["events"]), again
    assert int(again["events"][0]["seq"]) == int(first["next"]) + 1, again
    assert again["next"] == again["events"][-1]["seq"], again
    quiet = read()
    assert not quiet["events"] and quiet["next"] == again["next"], quiet

    # Each recorded decision adds two events, so the reconnect must span pages.
    for index in range(130):
        node.cli("managed", "note", job, "--decision", f"Reconnect decision {index}",
                 "--reason", "Exercise a bounded watch page", "--operation-key", f"reconnect-page-{index}")
    first_page = read()
    assert first_page["lagged"] is True and len(first_page["events"]) == 256, first_page
    second_page = read()
    assert second_page["lagged"] is False and len(second_page["events"]) == 4, second_page
    events = first_page["events"] + second_page["events"]
    assert [int(event["seq"]) for event in events] == list(range(int(quiet["next"]) + 1, int(second_page["next"]) + 1))

    saved_state = state.read_bytes()

    def check_outage():
        try:
            read()
        except subprocess.CalledProcessError as error:
            assert not error.stdout
        else:
            raise AssertionError("the installed client succeeded while the gateway was offline")
        assert state.read_bytes() == saved_state

    restarted = restart_services(check_outage)
    note = "Recorded by the reopened authority"
    restarted.cli("managed", "note", job, "--decision", note, "--reason", "Authority restart smoke",
                  "--operation-key", "reconnect-reopened-authority")
    final = read()
    assert final["job"] == job and final["after"] == second_page["next"], final
    assert final["attempts"] == first["attempts"], final
    assert int(final["events"][0]["seq"]) == int(second_page["next"]) + 1, final
    assert any(event["event"]["kind"] == "note_recorded" and note in json.dumps(event["event"])
               for event in final["events"]), final
    assert final["next"] == final["events"][-1]["seq"], final

    saved_state = state.read_bytes()
    saved_cursor = json.loads(saved_state)["cursor"]
    restarted.cli("facade", "revoke", read_grant["token_id"])
    replacement = restarted.cli("facade", "mint", "--actor", "replacement-reader", "--ttl-ms", "120000",
                                "--job", job, "--allow", "inspect", "--allow", "watch")["token"]["bearer"]
    note = "Recorded while the read grant was replaced"
    restarted.cli("managed", "note", job, "--decision", note, "--reason", "Read grant rotation smoke",
                  "--operation-key", "reconnect-rotated-reader")
    watch = [Path(sys.executable).with_name("fbrc"), "--endpoint", endpoint, "--ca-file", ca,
             "watch", job, "--after", saved_cursor, "--wait-ms", "0"]
    old = subprocess.run(watch, input=reader + "\n", cwd=consumer, env=consumer_env,
                         capture_output=True, text=True, timeout=15)
    assert old.returncode == 1 and not old.stdout
    refusal = json.loads(old.stderr)
    assert (refusal["code"], refusal["reason"]) == ("unauthorized", "revoked"), refusal
    assert state.read_bytes() == saved_state

    fresh = subprocess.run(watch, input=replacement + "\n", cwd=consumer, env=consumer_env,
                           capture_output=True, text=True, check=True, timeout=15)
    page = json.loads(fresh.stdout)
    assert page["job"] == job, page
    assert int(page["events"][0]["seq"]) == int(saved_cursor) + 1, page
    assert any(event["kind"] == "note_recorded" and note in json.dumps(event["data"]) for event in page["events"]), page
    assert page["next"] == page["events"][-1]["seq"], page


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).resolve(strict=True))
