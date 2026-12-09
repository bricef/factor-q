"""What a release bundle holds, and what install.sh does with one.

A tagged release ships one bundle per target, `just package <target>`,
and install.sh installs it. The bundle must hold every binary factor-q
deploys: the client, the daemon, the store CLI, the dashboard and the two
trigger adapters (#1185). install.sh installs all of them or none.

The first test reads what `just package` would put in a bundle from the
recipe itself (`just --dry-run`), so nothing is built. The others serve a
fake release over a `file://` base: a bundle of stub executables, so
what is pinned is what install.sh does with a bundle, not how one is
built. A stub `uname` on PATH makes every run x86_64 Linux, so the
target is the same on any machine. No network: FQ_VERSION is always set,
so install.sh never asks GitHub for the latest release.

    just test-release-bundle        (a phase of `just quality`)
"""

import hashlib
import io
import os
import pathlib
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
INSTALL = ROOT / "install.sh"
VERSION = "0.1.0"
TARGET = "x86_64-unknown-linux-musl"
# Every binary factor-q deploys: what main's images and bundle carry.
DEPLOYABLES = ["fq", "fqd", "fq-cas", "fq-dashboard", "github-watcher", "fq-cron"]


class ReleaseBundleTest(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.path = self.tmp / "path"
        self.path.mkdir()
        uname = self.path / "uname"
        uname.write_text('#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; *) echo Linux ;; esac\n')
        uname.chmod(0o755)
        self.dest = self.tmp / "installed"

    def release(self, binaries, checksum=None):
        """Serve a bundle of `binaries` (stub executables) and README.md as v<VERSION>."""
        shutil.rmtree(self.tmp / "releases", ignore_errors=True)
        tag_dir = self.tmp / "releases" / f"v{VERSION}"
        tag_dir.mkdir(parents=True)
        name = f"factor-q-{VERSION}-{TARGET}.tar.gz"
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w:gz") as tar:
            files = [(b, f"#!/bin/sh\necho {b} {VERSION}\n", 0o755) for b in binaries]
            for path, text, mode in files + [("README.md", "factor-q\n", 0o644)]:
                data = text.encode()
                info = tarfile.TarInfo(f"./{path}")
                info.size, info.mode = len(data), mode
                tar.addfile(info, io.BytesIO(data))
        (tag_dir / name).write_bytes(buf.getvalue())
        digest = checksum or hashlib.sha256(buf.getvalue()).hexdigest()
        (tag_dir / f"{name}.sha256").write_text(f"{digest}  {name}\n")

    def install(self):
        shutil.rmtree(self.dest, ignore_errors=True)
        env = {**os.environ,
               "PATH": f"{self.path}{os.pathsep}{os.environ['PATH']}",
               "FQ_VERSION": VERSION,
               "FQ_INSTALL_DIR": str(self.dest),
               "FQ_RELEASE_BASE": (self.tmp / "releases").as_uri()}
        result = subprocess.run(["sh", str(INSTALL)], env=env, capture_output=True, text=True)
        return result.returncode, result.stdout + result.stderr

    def installed(self):
        return sorted(p.name for p in self.dest.iterdir()) if self.dest.exists() else []

    def test_the_release_bundle_holds_every_deployable(self):
        run = subprocess.run(["just", "--justfile", str(ROOT / "justfile"), "--dry-run", "package", TARGET],
                             capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stderr)
        specs = run.stderr.split()[run.stderr.split().index(TARGET) + 1:]
        packaged = [spec.split(":", 1)[1] for spec in specs if ":" in spec]
        self.assertEqual(sorted(packaged), sorted(DEPLOYABLES), f"`just package` runs: {run.stderr.strip()}")

    def test_every_binary_in_the_bundle_is_installed(self):
        self.release(DEPLOYABLES)
        status, output = self.install()
        self.assertEqual(status, 0, output)
        self.assertEqual(self.installed(), sorted(DEPLOYABLES), output)
        for b in DEPLOYABLES:
            self.assertTrue(os.access(self.dest / b, os.X_OK), f"{b} is not executable")

    def test_a_bundle_missing_a_binary_installs_nothing(self):
        for missing in DEPLOYABLES:
            with self.subTest(missing=missing):
                self.release([b for b in DEPLOYABLES if b != missing])
                status, output = self.install()
                self.assertNotEqual(status, 0, output)
                self.assertIn(f"did not contain the {missing} binary", output)
                self.assertEqual(self.installed(), [], "a bundle short of one binary installed the rest")

    def test_a_bundle_whose_checksum_does_not_match_installs_nothing(self):
        self.release(DEPLOYABLES, checksum="0" * 64)
        status, output = self.install()
        self.assertNotEqual(status, 0, output)
        self.assertIn("checksum mismatch", output)
        self.assertEqual(self.installed(), [])


if __name__ == "__main__":
    unittest.main()
