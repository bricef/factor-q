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
so install.sh never asks GitHub for the latest release. PackageTest runs a
copy of scripts/package.sh in a scratch tree with its own commit and stub
binaries: a binary that does not report this build is never packaged.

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


# Every binary `just package` bundles must say it is this build: the
# workspace's version, the commit the bundle is cut from, the target it
# was built for, and no -dirty. Each runner builds natively, so it can ask
# every binary before packaging it; one that answers anything else is a
# stale or foreign build, and the bundle is refused (#1210's review).
class PackageTest(unittest.TestCase):
    def setUp(self):
        self.root = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root)
        (self.root / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{VERSION}"\n')
        (self.root / ".gitignore").write_text("dist/\ntarget/\nadapters/*/target/\nscripts/\n")
        git = ["git", "-c", "user.name=t", "-c", "user.email=t@t", "-C", str(self.root)]
        subprocess.run(git + ["init", "-q"], check=True)
        subprocess.run(git + ["add", "-A"], check=True)
        subprocess.run(git + ["commit", "-q", "-m", "t"], check=True)
        self.sha = subprocess.run(git + ["rev-parse", "--short=12", "HEAD"], check=True,
                                  capture_output=True, text=True).stdout.strip()
        run = subprocess.run(["just", "--justfile", str(ROOT / "justfile"), "--evaluate", "bundle_bins"],
                             capture_output=True, text=True, check=True)
        self.specs = run.stdout.split()
        for spec in self.specs:
            self.binary(spec, f"{spec.split(':', 1)[1]} {VERSION} ({self.sha} {TARGET})")

    def binary(self, spec, line, status=0):
        """A stub at the spec's built path that prints `line` for --version."""
        crate_dir, name = spec.split(":", 1)
        path = self.root / crate_dir / "target" / TARGET / "release" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/bin/sh\necho '{line}'\nexit {status}\n")
        path.chmod(0o755)

    def spec_of(self, name):
        return next(s for s in self.specs if s.endswith(":" + name))

    def package(self):
        # package.sh finds the tree it packages from its own location, so a
        # copy of it in the scratch tree packages the scratch tree.
        script = self.root / "scripts" / "package.sh"
        script.parent.mkdir(exist_ok=True)
        shutil.copy(ROOT / "scripts" / "package.sh", script)
        run = subprocess.run(["bash", str(script), TARGET, *self.specs],
                             capture_output=True, text=True)
        bundle = self.root / "dist" / f"factor-q-{VERSION}-{TARGET}.tar.gz"
        return run.returncode, run.stdout + run.stderr, bundle

    def assert_refused(self, name, line):
        status, output, bundle = self.package()
        self.assertNotEqual(status, 0, output)
        self.assertIn(name, output, "the refusal does not name the binary")
        self.assertIn(line, output, "the refusal does not say what the binary reported")
        self.assertFalse(bundle.exists(), "a bundle was written")

    def test_a_bundle_whose_binaries_name_this_build_is_packaged(self):
        status, output, bundle = self.package()
        self.assertEqual(status, 0, output)
        with tarfile.open(bundle) as tar:
            names = sorted(m.name.lstrip("./") for m in tar.getmembers() if m.isfile())
        self.assertEqual([n for n in names if n in DEPLOYABLES], sorted(DEPLOYABLES))

    def test_a_binary_reporting_another_version_is_refused(self):
        line = f"fq-cron 0.0.9 ({self.sha} {TARGET})"
        self.binary(self.spec_of("fq-cron"), line)
        self.assert_refused("fq-cron", line)

    def test_a_binary_from_another_commit_is_refused(self):
        line = f"github-watcher {VERSION} (7cf3219dfeea {TARGET})"
        self.binary(self.spec_of("github-watcher"), line)
        self.assert_refused("github-watcher", line)

    def test_a_binary_from_a_dirty_tree_is_refused(self):
        line = f"fqd {VERSION} ({self.sha}-dirty {TARGET})"
        self.binary(self.spec_of("fqd"), line)
        self.assert_refused("fqd", line)

    def test_a_binary_built_for_another_target_is_refused(self):
        line = f"fq-dashboard {VERSION} ({self.sha} aarch64-apple-darwin)"
        self.binary(self.spec_of("fq-dashboard"), line)
        self.assert_refused("fq-dashboard", line)

    def test_a_binary_that_cannot_answer_is_refused(self):
        self.binary(self.spec_of("fq-cas"), "Exec format error", status=126)
        status, output, bundle = self.package()
        self.assertNotEqual(status, 0, output)
        self.assertIn("refusing to package fq-cas", output)
        self.assertIn("--version failed", output, "the refusal does not say the binary would not run")
        self.assertFalse(bundle.exists(), "a bundle was written")


if __name__ == "__main__":
    unittest.main()
