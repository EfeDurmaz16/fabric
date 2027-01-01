"""No provider access or paid model calls."""

import json
import os
import socket
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import edits
import sol


class Workspace(unittest.TestCase):
    def test_only_unique_root_text(self):
        with tempfile.TemporaryDirectory() as root:
            old = Path.cwd()
            os.chdir(root)
            try:
                file = Path("module.py")
                file.write_text("two two")
                values = {"file": "module.py", "old": "two", "new": "three"}
                with self.assertRaises(ValueError):
                    edits.apply("replace_once", values)
                file.write_text("two")
                Path("link").symlink_to(file)
                for target in ("link", "../module.py", ".hidden", "x/y", "/etc/hosts"):
                    with self.assertRaises((OSError, ValueError)):
                        edits.apply("replace_once", dict(values, file=target))
                self.assertEqual(edits.apply("replace_once", values), "three")
                self.assertEqual(edits.apply("read_text", values), "three")
            finally:
                os.chdir(old)


class Relay(unittest.TestCase):
    def test_only_bounded_sol_streams(self):
        with (
            tempfile.TemporaryDirectory(dir="/tmp") as tmp,
            patch("sol.http.client.HTTPSConnection") as connect,
        ):
            path = Path(tmp) / "s"
            response = connect.return_value.getresponse.return_value
            response.status = 200
            response.read1.return_value = b""

            def post(model, extra=""):
                body = json.dumps({"model": model, "stream": True})
                with socket.socket(socket.AF_UNIX) as s:
                    s.settimeout(3)
                    s.connect(str(path))
                    s.sendall(
                        f"POST /v1/responses HTTP/1.0\r\n{extra}Content-Length: {len(body)}\r\n\r\n{body}".encode()
                    )
                    with s.makefile("rb") as f:
                        return f.read().split()[1]

            with sol.relay("model-secret", "sol", path) as events:
                self.assertEqual(post("different"), b"403")
                self.assertEqual(post("sol", "Authorization: unexpected\r\n"), b"403")
                connect.assert_not_called()
                for _ in range(8):
                    self.assertEqual(post("sol"), b"200")
                self.assertEqual(post("sol"), b"403")
                self.assertNotIn("model-secret", json.dumps(events))
                self.assertEqual(connect.call_count, 8)
                self.assertEqual(connect.call_args.args[0], "chatgpt.com")
            self.assertFalse(path.exists())
