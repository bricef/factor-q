"""How a tagged release's images are staged and published (#1183).

A tagged release builds its images from its own x86_64 musl bundle, so
the image and the tarball carry the identical binary, and publishes each
image under the release tag beside the commit, as main's images carry
`main-latest` beside theirs. Two recipes do it:

  `just docker-stage-bundle <target>`  checks the bundle in dist/ against
                                       its .sha256 and unpacks the five
                                       binaries the images hold into
                                       dist/bin/.
  `just docker-publish <sha> <alias>`  pushes every image as :<sha> and
                                       :<alias>; a release tag is pushed
                                       only when dist/bin/fq reports that
                                       version.

Both run here against a scratch working directory (its own git commit,
Cargo.toml and dist/), with the real justfile, a fake `docker` on PATH
that records what it is asked, and stub binaries. No daemon, no
registry, no network.

    just test-release-images        (a phase of `just quality`)
"""

import hashlib
import io
import json
import os
import pathlib
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
VERSION = "0.1.0"
TARGET = "x86_64-unknown-linux-musl"
REGISTRY = "registry.test/factor-q"
IMAGES = ["fq-runtime", "fq-dogfood", "github-watcher", "fq-cron", "fq-dashboard", "fq-ops"]
STAGED = ["fq", "fqd", "fq-dashboard", "github-watcher", "fq-cron"]

# A `docker` that answers what docker-publish asks: every local image
# exists, fq-ops reports the commit in FAKE_OPS_SHA, and tag/push succeed.
# The registry holds what $FAKE_REMOTE (a JSON map, ref → the image's
# --version line) says it holds: `manifest inspect` finds those refs and
# says "no such manifest" for any other, unless FAKE_MANIFEST=fail makes
# it fail as a registry that cannot be asked does. Every call is appended
# to $FAKE_DOCKER_LOG as one JSON list.
FAKE_DOCKER = """#!/usr/bin/env python3
import json, os, sys
with open(os.environ["FAKE_DOCKER_LOG"], "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
args = sys.argv[1:]
remote = json.loads(os.environ.get("FAKE_REMOTE") or "{}")
if args[:2] == ["image", "inspect"]:
    sys.exit(0)
if args[:2] == ["manifest", "inspect"]:
    if os.environ.get("FAKE_MANIFEST") == "fail":
        sys.stderr.write("unauthorized: authentication required\\n")
        sys.exit(1)
    if args[-1] in remote:
        print("{}")
        sys.exit(0)
    sys.stderr.write("no such manifest: " + args[-1] + "\\n")
    sys.exit(1)
if args[:1] == ["pull"]:
    sys.exit(0 if args[-1] in remote else 1)
if args[:1] == ["run"] and args[-1] == "--version":
    ref = args[-2]
    print(remote[ref] if ref in remote else "fq-ops " + os.environ["FAKE_OPS_SHA"])
    sys.exit(0)
if args[:1] in (["tag"], ["push"]):
    sys.exit(0)
sys.stderr.write("fake docker: unmodelled call " + " ".join(args) + "\\n")
sys.exit(2)
"""


def stub(text):
    return f"#!/bin/sh\necho '{text}'\n"


class ReleaseImagesTest(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.work = self.tmp / "work"
        self.work.mkdir()
        (self.work / "Cargo.toml").write_text(f'[workspace.package]\nversion = "{VERSION}"\n')
        (self.work / ".gitignore").write_text("dist/\n")
        # The justfile reads .nats-version from the working directory
        # whatever recipe runs.
        shutil.copy(ROOT / ".nats-version", self.work / ".nats-version")
        git = ["git", "-c", "user.name=t", "-c", "user.email=t@t", "-C", str(self.work)]
        subprocess.run(git + ["init", "-q"], check=True)
        subprocess.run(git + ["add", "-A"], check=True)
        subprocess.run(git + ["commit", "-q", "-m", "t"], check=True)
        self.sha = subprocess.run(git + ["rev-parse", "--short=12", "HEAD"], check=True,
                                  capture_output=True, text=True).stdout.strip()
        self.bin = self.tmp / "path"
        self.bin.mkdir()
        (self.bin / "docker").write_text(FAKE_DOCKER)
        (self.bin / "docker").chmod(0o755)
        self.log = self.tmp / "docker.log"
        self.log.touch()

    def just(self, *args, ops_sha=None, remote=None, manifest=None):
        env = {**os.environ,
               "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
               "FAKE_DOCKER_LOG": str(self.log),
               "FAKE_OPS_SHA": ops_sha or self.sha,
               "FAKE_REMOTE": json.dumps(remote or {}),
               "FAKE_MANIFEST": manifest or "",
               "FQ_DOCKER_REGISTRY": REGISTRY}
        run = subprocess.run(["just", "--justfile", str(ROOT / "justfile"),
                              "--working-directory", str(self.work), *args],
                             env=env, capture_output=True, text=True)
        return run.returncode, run.stdout + run.stderr

    def pushed(self):
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        return sorted(c[-1] for c in calls if c[:1] == ["push"])

    def stage_fq(self, line):
        (self.work / "dist" / "bin").mkdir(parents=True, exist_ok=True)
        fq = self.work / "dist" / "bin" / "fq"
        fq.write_text(stub(line))
        fq.chmod(0o755)

    def bundle(self, binaries, checksum=None):
        """dist/factor-q-<VERSION>-<TARGET>.tar.gz of stub binaries, and its .sha256."""
        dist = self.work / "dist"
        dist.mkdir(exist_ok=True)
        name = f"factor-q-{VERSION}-{TARGET}.tar.gz"
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w:gz") as tar:
            for b in binaries:
                data = stub(f"{b} {VERSION} ({self.sha} {TARGET})").encode()
                info = tarfile.TarInfo(f"./{b}")
                info.size, info.mode = len(data), 0o755
                tar.addfile(info, io.BytesIO(data))
        (dist / name).write_bytes(buf.getvalue())
        digest = checksum or hashlib.sha256(buf.getvalue()).hexdigest()
        (dist / f"{name}.sha256").write_text(f"{digest}  {name}\n")

    def staged(self):
        d = self.work / "dist" / "bin"
        return sorted(p.name for p in d.iterdir()) if d.exists() else []

    # --- docker-publish -------------------------------------------------------

    def test_a_release_publishes_every_image_under_its_tag_and_its_commit(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        status, output = self.just("docker-publish", self.sha, f"v{VERSION}")
        self.assertEqual(status, 0, output)
        want = sorted(f"{REGISTRY}/{name}:{tag}" for name in IMAGES for tag in (self.sha, f"v{VERSION}"))
        self.assertEqual(self.pushed(), want)

    def test_a_release_tag_the_binaries_do_not_report_is_refused(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        status, output = self.just("docker-publish", self.sha, "v0.2.0")
        self.assertNotEqual(status, 0, output)
        self.assertIn("v0.2.0", output)
        self.assertEqual(self.pushed(), [], "an image went out under a version it does not hold")

    def test_a_second_tag_that_is_neither_main_latest_nor_a_release_is_refused(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        status, output = self.just("docker-publish", self.sha, "latest")
        self.assertNotEqual(status, 0, output)
        self.assertEqual(self.pushed(), [])

    def test_main_still_publishes_under_its_commit_and_main_latest(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        status, output = self.just("docker-publish", self.sha)
        self.assertEqual(status, 0, output)
        want = sorted(f"{REGISTRY}/{name}:{tag}" for name in IMAGES for tag in (self.sha, "main-latest"))
        self.assertEqual(self.pushed(), want)

    # A release tag already in the registry names one commit for good: a
    # re-run of the same release may push it again, a release cut from
    # another commit may not take it over (#1211's review). The registry
    # is asked about fq-runtime, the first image every publish pushes.
    def test_a_release_tag_already_on_another_commit_is_refused(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        there = {f"{REGISTRY}/fq-runtime:v{VERSION}": f"fqd {VERSION} (0123456789ab {TARGET})"}
        status, output = self.just("docker-publish", self.sha, f"v{VERSION}", remote=there)
        self.assertNotEqual(status, 0, output)
        self.assertIn("0123456789ab", output, "the refusal does not name the commit the tag holds")
        self.assertEqual(self.pushed(), [], "a release tag was moved to another commit")

    def test_a_release_tag_already_on_this_commit_is_pushed_again(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        there = {f"{REGISTRY}/fq-runtime:v{VERSION}": f"fqd {VERSION} ({self.sha} {TARGET})"}
        status, output = self.just("docker-publish", self.sha, f"v{VERSION}", remote=there)
        self.assertEqual(status, 0, output)
        self.assertEqual(len(self.pushed()), 2 * len(IMAGES))

    def test_a_registry_that_cannot_say_whether_the_tag_exists_is_refused(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        status, output = self.just("docker-publish", self.sha, f"v{VERSION}", manifest="fail")
        self.assertNotEqual(status, 0, output)
        self.assertEqual(self.pushed(), [])

    def test_main_latest_moves_whatever_commit_it_named(self):
        self.stage_fq(f"fq {VERSION} ({self.sha} {TARGET})")
        there = {f"{REGISTRY}/fq-runtime:main-latest": f"fqd {VERSION} (0123456789ab {TARGET})"}
        status, output = self.just("docker-publish", self.sha, remote=there)
        self.assertEqual(status, 0, output)
        self.assertEqual(len(self.pushed()), 2 * len(IMAGES))

    def test_binaries_from_another_commit_are_refused(self):
        self.stage_fq(f"fq {VERSION} (0123456789ab {TARGET})")
        status, output = self.just("docker-publish", self.sha, f"v{VERSION}")
        self.assertNotEqual(status, 0, output)
        self.assertEqual(self.pushed(), [])

    # --- docker-stage-bundle --------------------------------------------------

    def test_a_release_bundle_stages_the_images_binaries(self):
        self.bundle(["fq", "fqd", "fq-cas", "fq-dashboard", "github-watcher", "fq-cron"])
        status, output = self.just("docker-stage-bundle", TARGET)
        self.assertEqual(status, 0, output)
        self.assertEqual(self.staged(), sorted(STAGED))
        for b in STAGED:
            self.assertTrue(os.access(self.work / "dist" / "bin" / b, os.X_OK), f"{b} is not executable")

    def test_a_bundle_that_does_not_match_its_checksum_stages_nothing(self):
        self.bundle(["fq", "fqd", "fq-cas", "fq-dashboard", "github-watcher", "fq-cron"], checksum="0" * 64)
        status, output = self.just("docker-stage-bundle", TARGET)
        self.assertNotEqual(status, 0, output)
        self.assertEqual(self.staged(), [])

    def test_a_bundle_short_of_a_binary_stages_nothing(self):
        self.bundle(["fq", "fqd", "fq-cas", "fq-dashboard", "github-watcher"])
        status, output = self.just("docker-stage-bundle", TARGET)
        self.assertNotEqual(status, 0, output)
        self.assertIn("fq-cron", output)
        self.assertEqual(self.staged(), [])

    def test_no_bundle_fails(self):
        status, output = self.just("docker-stage-bundle", TARGET)
        self.assertNotEqual(status, 0, output)
        self.assertIn("just package", output)


if __name__ == "__main__":
    unittest.main()
