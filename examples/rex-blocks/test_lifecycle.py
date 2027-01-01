"""Supervisor and cleanup failures without provider access."""

import shutil
import socket
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import burst
import sol


class Lifecycle(unittest.TestCase):
    def test_cancel_each_pending_job_even_after_lost_reply(self):
        call = Mock(side_effect=[{"jobs": ["a", "b"]}, TimeoutError(), {}])
        record = {}
        burst.cancel_pending(call, "batch", record)
        self.assertEqual(call.call_args_list[0].args, ("ps", "batch"))
        self.assertEqual(
            [c.args[:3] for c in call.call_args_list[1:]],
            [("managed", "cancel", "a"), ("managed", "cancel", "b")],
        )
        self.assertEqual(record["cancel_unconfirmed"], ["a"])
        call.reset_mock()
        record["outcomes"] = [
            {"job": "a", "state": "succeeded"},
            {"job": "b", "state": "cancelled"},
        ]
        burst.cancel_pending(call, "batch", record)
        call.assert_not_called()

    @unittest.skipUnless(shutil.which("node"), "Daytona helper requires Node")
    def test_late_create_and_owner_check(self):
        subprocess.run(
            [
                shutil.which("node"),
                "-e",
                """
                const assert = require("node:assert/strict");
                const {cleanup} = require("./daytona.cjs");
                let probes = 0, deletes = 0, checks = 0;
                const box = {id: "abc", labels: {owner: "a"},
                  async delete() { deletes++; }};
                const api = {async get(name) {
                  assert.equal(name, "rex-a");
                  if (++probes === 1) throw Error("not visible yet");
                  return box;
                }};
                global.fetch = async url => {
                  assert(url.endsWith("/sandbox/abc"));
                  checks++;
                  return {status: 404};
                };
                (async () => {
                  await cleanup(api, "rex-a", "a");
                  await assert.rejects(cleanup(api, "rex-a", "other", box));
                  assert.deepEqual([probes, deletes, checks], [2, 1, 1]);
                })().catch(err => {console.error(err); process.exitCode = 1;});
                """,
            ],
            cwd=Path(__file__).parent,
            env={"PATH": burst.bridge.ENV["PATH"]},
            check=True,
            timeout=5,
        )

    def test_shutdown_interrupts_active_stream(self):
        started = threading.Event()
        local, remote = socket.socketpair()
        with (
            local,
            remote,
            tempfile.TemporaryDirectory(dir="/tmp") as tmp,
            patch("sol.http.client.HTTPSConnection") as connect,
            socket.socket(socket.AF_UNIX) as guest,
        ):
            local.settimeout(3)
            upstream = connect.return_value
            upstream.sock = local
            response = upstream.getresponse.return_value
            response.status = 200

            def read(size):
                started.set()
                return local.recv(size)

            response.read1.side_effect = read
            path = Path(tmp) / "s"
            with sol.relay("fake", "sol", path) as events:
                guest.connect(str(path))
                body = b'{"model":"sol","stream":true}'
                guest.sendall(
                    f"POST /v1/responses HTTP/1.0\r\nContent-Length: {len(body)}\r\n\r\n".encode()
                    + body
                )
                self.assertTrue(started.wait(2))
            self.assertIn("end", events[0])
            upstream.close.assert_called_once()
            self.assertFalse(path.exists())
