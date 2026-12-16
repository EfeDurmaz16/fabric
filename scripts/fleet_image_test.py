"""Offline regression tests. The ELF fixtures are headers, not runnable releases."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import fleet_image as image


def elf(machine=62):
    return (b"\x7fELF\x02\x01\x01" + bytes(9) + b"\x03\x00" + machine.to_bytes(2, "little") + bytes(44))


class ImageTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bundle = self.root / "codex-package"
        for name in image.CODEX_FILES:
            file = self.bundle / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(elf() + name.encode())
        self.metadata = {"layoutVersion": 1, "version": "0.172.0", "variant": "codex",
                         "target": "x86_64-unknown-linux-musl", "entrypoint": "bin/codex",
                         "execServer": "bin/codex-exec-server", "resourcesDir": "codex-resources",
                         "pathDir": "codex-path"}
        (self.bundle / "codex-package.json").write_text(json.dumps(self.metadata))
        self.spec = self.root / "spec.json"
        self.output = self.root / "context"
        self.tools = {"codex": {"path": self.bundle.name, "sha256": image.codex_bundle(self.bundle)}}
        for name in ("fabric-worker", "extra-tool"):
            (self.root / name).write_bytes(elf())
            self.tools[name] = {"path": name, "sha256": image.sha(elf())}
        self.spec.write_text(json.dumps({"tools": self.tools}))

    @unittest.skipUnless(os.environ.get("FABRIC_BIN"), "set FABRIC_BIN to exercise fabric init")
    def test_init_offline_recipe(self):
        cli = Path(os.environ["FABRIC_BIN"]).resolve()
        env = {"HOME": str(self.root), "PATH": os.environ["PATH"], "FABRIC_HOME": str(self.root / "state")}
        args = [cli, "--json", "init", "--image-spec", self.spec]
        def run(*extra):
            return subprocess.run([*args, *extra], env=env, cwd=self.root, capture_output=True)
        expected = image.prepare(self.spec)
        plain = subprocess.run(args[:1] + args[2:], env=env, cwd=self.root, capture_output=True, check=True)
        self.assertEqual(plain.stdout, (expected["fingerprint"] + "\n").encode())
        self.assertEqual(plain.stderr, b"")
        self.assertEqual(json.loads(run().stdout), expected)
        self.assertFalse(self.output.exists())
        self.assertEqual(json.loads(run("--image-output", self.output).stdout), expected)
        self.assertTrue((self.output / "Dockerfile").is_file())
        self.assertNotEqual(run("--image-output", self.output).returncode, 0)
        self.assertNotEqual(run("--check").returncode, 0)
        self.assertFalse((self.root / "state").exists())

    def test_pure_fingerprint_matches_cli_context_after_relocation(self):
        report = image.prepare(self.spec)
        self.assertFalse(self.output.exists())
        self.assertRegex(report["fingerprint"], r"^sha256:[0-9a-f]{64}$")
        self.assertEqual(report["preinstalledFabric"], "/usr/local/bin/fabric-worker")
        self.assertEqual(report["codex"]["executable"], "/usr/local/bin/codex")
        self.assertEqual(report["sha256"], self.tools["fabric-worker"]["sha256"])
        (self.bundle / "node.key").write_text("secret")
        (self.root / ".env").write_text("secret")
        (self.root / "other").mkdir()
        shutil.copytree(self.bundle, self.root / "other" / "relocated")
        self.tools["codex"]["path"] = "other/relocated"
        self.spec.write_text(json.dumps({"tools": dict(reversed(list(self.tools.items())))}, indent=4))
        result = subprocess.check_output([sys.executable, "-B", image.__file__, self.spec,
                                          "--output", self.output], cwd=self.root.parent)
        self.assertEqual(report, json.loads(result))
        files = {str(p.relative_to(self.output)) for p in self.output.rglob("*") if p.is_file()}
        self.assertEqual(files, {".dockerignore", "Dockerfile", "bin/fabric-worker", "bin/extra-tool",
                                 "codex/codex-package.json"} | {"codex/" + n for n in image.CODEX_FILES})
        dockerfile = (self.output / "Dockerfile").read_text()
        for phrase in ("USER 1000:1000", "WORKDIR /vercel/sandbox", "codex --version",
                       "/usr/local/bin/extra-tool", "sha256sum -c -"):
            self.assertIn(phrase, dockerfile)
        with self.assertRaises(ValueError):
            image.prepare(self.spec, self.output)

    def test_recipe_copies_and_checks_exact_files(self):
        image.prepare(self.spec, self.output)
        lines = (self.output / "Dockerfile").read_text().splitlines()
        checks = next(line for line in lines if line.endswith("| /usr/bin/sha256sum -c -"))
        bundle = ("codex-package.json", "bin/codex", "bin/codex-exec-server",
                  "bin/codex-code-mode-host", "codex-path/rg", "codex-resources/bwrap")
        allowed = {"codex/" + path: "/opt/codex/" + path for path in bundle}
        allowed.update({"bin/" + name: "/usr/local/bin/" + name for name in ("fabric-worker", "extra-tool")})
        copies = []
        for source, target in allowed.items():
            mode = "0644" if source.endswith(".json") else "0755"
            copies.append(f"COPY --chmod={mode} {source} {target}")
            digest = image.sha((self.output / source).read_bytes())
            self.assertIn(f"'{digest}  {target}'", checks)
        self.assertCountEqual(copies, [line for line in lines if line.startswith("COPY ")])

    def test_bundle_pin_cli_and_metadata_validation(self):
        result = subprocess.check_output([sys.executable, "-B", image.__file__,
                                          "--codex-sha256", self.bundle], text=True)
        self.assertEqual(result.strip(), self.tools["codex"]["sha256"])
        self.metadata["token"] = "must not be copied"
        (self.bundle / "codex-package.json").write_text(json.dumps(self.metadata))
        with self.assertRaisesRegex(ValueError, "invalid Codex metadata"):
            image.prepare(self.spec, self.output)
        self.assertFalse(self.output.exists())

    def test_all_inputs_invalidate_fingerprint(self):
        observed = {image.prepare(self.spec)["fingerprint"]}
        for name in self.tools:
            file = self.bundle / "codex-resources/bwrap" if name == "codex" else self.root / name
            file.write_bytes(elf() + b"changed")
            with self.assertRaisesRegex(ValueError, "digest mismatch"):
                image.prepare(self.spec, self.output)
            self.assertFalse(self.output.exists())
            self.tools[name]["sha256"] = (image.codex_bundle(self.bundle) if name == "codex"
                                           else image.sha(file.read_bytes()))
            self.spec.write_text(json.dumps({"tools": self.tools}))
            observed.add(image.prepare(self.spec)["fingerprint"])
        self.spec.write_text(json.dumps({"base": "repo@sha256:" + "b"*64, "tools": self.tools}))
        observed.add(image.prepare(self.spec)["fingerprint"])
        self.assertEqual(len(observed), len(self.tools) + 2)

    def test_unsafe_spec(self):
        for fields in ({"platform": "linux/arm64"}, {"base": "node:latest"}, {"env": {}},
                       {"base": "node\nRUN bad@sha256:" + "a"*64}, {"tools": {}},
                       {"tools": {**self.tools, "../extra": self.tools["extra-tool"]}}):
            self.spec.write_text(json.dumps({"tools": self.tools, **fields}))
            with self.assertRaises(ValueError):
                image.prepare(self.spec, self.output)
            self.assertFalse(self.output.exists())
        self.spec.write_text('{"tools": {}, "tools": {}}')
        with self.assertRaisesRegex(ValueError, "duplicate"):
            image.prepare(self.spec)

    def test_only_matching_elf_binaries(self):
        for data in (b"API_KEY=secret", b"#!/bin/sh", elf(183)):
            (self.root / "extra-tool").write_bytes(data)
            self.tools["extra-tool"]["sha256"] = image.sha(data)
            self.spec.write_text(json.dumps({"tools": self.tools}))
            with self.assertRaisesRegex(ValueError, "ELF"):
                image.prepare(self.spec, self.output)
            self.assertFalse(self.output.exists())

    def test_no_incomplete_or_linked_bundles(self):
        path = self.bundle / "bin/codex-exec-server"
        path.unlink()
        with self.assertRaises(FileNotFoundError):
            image.prepare(self.spec, self.output)
        path.symlink_to(self.root / "fabric-worker")
        with self.assertRaises(OSError):
            image.prepare(self.spec, self.output)
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
