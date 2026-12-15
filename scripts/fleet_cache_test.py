"""Run with python3 -B scripts/fleet_cache_test.py. npm tests never need a registry."""

import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import fleet_cache as cache


class CacheTests(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.tree = self.root / "tree"
        self.tree.mkdir()
        self.out = self.root / "out"

    def test_key(self):
        args = ("org/repo:main", ["host", "tools"], {"lock": b"A", "manifest": b"B"})
        key = cache.cache_key(*args)
        for change in [("fork", args[1], args[2]),
                       (args[0], ["another-host", "tools"], args[2]),
                       (args[0], ["host", "other-tools"], args[2]),
                       (*args[:2], {"lock": b"a", "manifest": b"B"}),
                       (*args[:2], {"lock": b"A", "manifest": b"b"})]:
            self.assertNotEqual(key, cache.cache_key(*change))
        with self.assertRaises(ValueError):
            cache.cache_key("", *args[1:])

    def test_links_and_sensitive_files(self):
        marker = self.root / "marker"
        marker.write_text("private")
        (self.tree / ".bin").mkdir()
        bad = self.tree / ".bin" / "bin"
        for target in ("../missing", "../../marker", marker, "../folder/../../marker"):
            bad.symlink_to(target)
            with self.assertRaises(ValueError):
                cache.copy_tree(self.tree, self.out, False)
            bad.unlink()
            shutil.rmtree(self.out)
        os.link(marker, bad)
        with self.assertRaises(ValueError):
            cache.copy_tree(self.tree, self.out, False)
        bad.unlink()
        shutil.rmtree(self.out)
        for name in (".ENV.debug", ".npmrc", ".aws", "private.pem", "credentials.json"):
            (self.tree / name).touch()
            with self.assertRaises(ValueError):
                cache.copy_tree(self.tree, self.out, False)
            (self.tree / name).unlink()
            shutil.rmtree(self.out)

    def test_refuse_linked_manifest_or_existing_destination(self):
        (self.tree / "bun.lock").touch()
        (self.tree / "package.json").symlink_to("bun.lock")
        with self.assertRaisesRegex(ValueError, "unsafe input"):
            cache.inputs(self.tree)
        (self.tree / "node_modules").symlink_to(self.out)
        with self.assertRaisesRegex(ValueError, "absent"):
            cache.provision(self.tree, self.out, "scope")
        self.assertFalse(self.out.exists())

    def test_real_bun_lock(self):
        project = Path(__file__).resolve().parents[1] / "sdk/typescript"
        self.assertEqual(cache.inputs(project)[0], "bun")


@unittest.skipUnless(shutil.which("npm") and shutil.which("node"), "requires npm and Node")
class OfflineNpm(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.shared = self.root / "shared"
        self.downloads = self.root / ".npm"
        fixture = self.root / "fixture.tgz"
        package = {"name": "fixture", "version": "1.0.0", "bin": {"fixture": "main.js"},
                   "scripts": {"postinstall": "exit 9"}}
        with tarfile.open(fixture, "w:gz") as tar:
            for name, data in (("package.json", json.dumps(package).encode()),
                               ("main.js", b"#!/usr/bin/env node\nconsole.log(42)\n")):
                info = tarfile.TarInfo("package/" + name)
                info.mode = 0o755
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        env = {"HOME": str(self.root), "PATH": os.environ["PATH"]}
        subprocess.run(["npm", "cache", "add", "./fixture.tgz", "--ignore-scripts",
                        "--no-update-notifier", "--offline"], cwd=self.root, check=True, env=env)
        integrity = base64.b64encode(hashlib.sha512(fixture.read_bytes()).digest()).decode()
        self.manifest = {"name": "sample", "dependencies": {"fixture": "1.0.0"},
                         "scripts": {"preinstall": "exit 9"}}
        self.lock = {"lockfileVersion": 3, "packages": {
            "": self.manifest,
            "node_modules/fixture": {"version": "1.0.0", "bin": package["bin"],
                                     "integrity": "sha512-" + integrity,
                                     "resolved": "https://registry.npmjs.org/fixture/-/fixture-1.0.0.tgz"}
        }}

    def workspace(self, name):
        project = self.root / name
        project.mkdir()
        (project / "package.json").write_text(json.dumps(self.manifest))
        (project / "package-lock.json").write_text(json.dumps(self.lock))
        (project / ".npmrc").write_text("ignore-scripts=false\n")
        (project / ".env").write_text("PRIVATE=not-for-cache")
        return project

    def prepare(self, name):
        return cache.provision(self.workspace(name), self.shared, "org/sample:main",
                               self.downloads, offline=True)

    def test_racing_jobs_and_independent_copies(self):
        with patch.dict(os.environ, {"NODE_OPTIONS": "--invalid", "NPM_CONFIG_IGNORE_SCRIPTS": "false"}):
            with ThreadPoolExecutor(max_workers=2) as workers:
                first, second = workers.map(self.prepare, ("a", "b"))
        self.assertEqual(first["installs"] + second["installs"], 1)
        self.assertEqual(first["tree_sha256"], second["tree_sha256"])
        immutable = self.shared / first["key"] / first["tree_sha256"] / "fixture/main.js"
        self.assertFalse(immutable.stat().st_mode & 0o222)
        (self.root / "a/node_modules/fixture/main.js").write_text("changed")
        # Remove the only source of tarballs. A second install would fail offline.
        self.downloads.rename(self.root / "removed")
        third = cache.provision(self.workspace("c"), self.shared, "org/sample:main", offline=True)
        self.assertEqual(third["installs"], 0)
        for name in ("b", "c"):
            result = subprocess.check_output(["node_modules/.bin/fixture"], cwd=self.root / name)
            self.assertEqual(result.strip(), b"42")
        for name in (".env", ".npmrc", "package-lock.json"):
            self.assertFalse(list(self.shared.rglob(name)))

    def test_local_dependency_and_nested_download_cache(self):
        project = self.workspace("a")
        with self.assertRaisesRegex(ValueError, "separate"):
            cache.provision(project, self.shared, "repo", project, True)
        self.manifest["dependencies"]["fixture"] = "file:/private/other"
        with self.assertRaisesRegex(ValueError, "registry version"):
            self.prepare("bad")

    def test_corruption_and_scope(self):
        record = self.prepare("a")
        tree = self.shared / record["key"] / record["tree_sha256"]
        main = tree / "fixture/main.js"
        main.chmod(0o600)
        main.write_text("corrupt")
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            self.prepare("b")
        self.assertFalse((self.root / "b/node_modules").exists())
        other = cache.provision(self.workspace("c"), self.shared, "fork", self.downloads, True)
        self.assertFalse(other["hit"])

    def test_missing_optional_offline_does_not_publish(self):
        # The required fixture is available. This second package is absent
        # from the same local download cache and has no platform filter.
        self.manifest["optionalDependencies"] = {"missing": "1.0.0"}
        self.lock["packages"]["node_modules/missing"] = {
            "version": "1.0.0", "optional": True,
            "integrity": "sha512-" + base64.b64encode(bytes(64)).decode(),
            "resolved": "https://registry.npmjs.org/missing/-/missing-1.0.0.tgz",
        }
        with self.assertRaisesRegex(ValueError, "optional dependencies"):
            self.prepare("direct")
        del self.manifest["optionalDependencies"]
        with self.assertRaisesRegex(ValueError, "optional dependencies"):
            self.prepare("transitive")
        self.assertFalse(self.shared.exists())
        for job in ("direct", "transitive"):
            self.assertFalse((self.root / job / "node_modules").exists())

    def test_failed_install_does_not_publish(self):
        with self.assertRaises(subprocess.CalledProcessError):
            cache.provision(self.workspace("a"), self.shared, "org/sample:main", offline=True)
        self.assertFalse([p for p in self.shared.iterdir() if p.is_dir()])
        self.assertFalse((self.root / "a/node_modules").exists())
        self.assertFalse(self.prepare("b")["hit"])


if __name__ == "__main__":
    unittest.main()
