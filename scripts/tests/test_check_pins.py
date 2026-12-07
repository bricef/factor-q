"""scripts/check-pins.sh, run against a small tree whose pins all agree.

The gate reads each workflow's `dtolnay/rust-toolchain` step and compares
the version it names with rust-toolchain.toml. That step is either a
version ref (`@1.95.0`) or a full commit SHA with the version in a comment
(`@<40-hex> # 1.95.0`). Only a SHA ref has its version in the comment: for
any other ref the ref itself is the version, so a comment cannot hide a
ref that disagrees (`@1.96.0 # 1.95.0`, `@stable # 1.95.0`).

Each test writes one toolchain step into a workflow of a scratch tree that
is otherwise consistent, so the rust line is the only thing that can fail.
No network; `git` only inside the scratch tree, for the gate's `git grep`.

    just test-check-pins        (a phase of `just quality`)
"""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-pins.sh"
SHA = "1961bfc0c4a8bf07e0a0c98e1e2459c642ea70a0"

TREE = {
    "rust-toolchain.toml": '[toolchain]\nchannel = "1.95.0"\n',
    "services/fq-runtime/Dockerfile": (
        "FROM rust:1.95.0-slim-bookworm AS rust-toolchain\n"
        "FROM golang:1.26.3-bookworm AS go-toolchain\n"
        "FROM node:20-bookworm-slim AS node-toolchain\n"
        "ARG CARGO_AUDIT_VERSION=0.22.2\n"
        "ARG CARGO_DENY_VERSION=0.20.2\n"),
    "adapters/one/go.mod": "module example.com/one\n\ngo 1.26.3\n",
    ".github/workflows/ci.yml": 'jobs:\n  a:\n    steps:\n      - with:\n          node-version: "20"\n',
    ".nats-version": "2.14.3\n",
    "infrastructure/docker-compose.yml": "services:\n  nats:\n    image: nats:2.14.3-alpine\n",
    "justfile": 'cargo_audit_version := "0.22.2"\ncargo_deny_version := "0.20.2"\n',
}


class CheckPinsTest(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        for path, text in TREE.items():
            (self.tmp / path).parent.mkdir(parents=True, exist_ok=True)
            (self.tmp / path).write_text(text)
        subprocess.run(["git", "init", "-q"], cwd=self.tmp, check=True)
        subprocess.run(["git", "add", "-A"], cwd=self.tmp, check=True)

    def check(self, step):
        """Run the gate with `step` as release.yml's toolchain step; return (status, output)."""
        (self.tmp / ".github/workflows/release.yml").write_text(
            f"jobs:\n  build:\n    steps:\n      - uses: {step}\n")
        env = {**os.environ, "FQ_REPO_ROOT": str(self.tmp)}
        result = subprocess.run(["bash", str(SCRIPT)], env=env, capture_output=True, text=True)
        return result.returncode, result.stdout + result.stderr

    def assert_passes(self, step):
        status, output = self.check(step)
        self.assertEqual(status, 0, output)
        self.assertIn(".github/workflows/release.yml", output, "the gate never read the step")

    def assert_fails(self, step, says):
        status, output = self.check(step)
        self.assertNotEqual(status, 0, output)
        self.assertIn(f"release.yml says {says}", output)

    def test_a_version_ref_matching_the_pin_passes(self):
        self.assert_passes("dtolnay/rust-toolchain@1.95.0")

    def test_a_version_ref_naming_another_version_fails(self):
        self.assert_fails("dtolnay/rust-toolchain@1.96.0", "1.96.0")

    def test_a_sha_ref_is_read_by_its_version_comment(self):
        self.assert_passes(f"dtolnay/rust-toolchain@{SHA} # 1.95.0")

    def test_a_sha_ref_whose_comment_names_another_version_fails(self):
        self.assert_fails(f"dtolnay/rust-toolchain@{SHA} # 1.96.0", "1.96.0")

    def test_a_sha_ref_with_no_comment_fails(self):
        self.assert_fails(f"dtolnay/rust-toolchain@{SHA}", SHA[:4])

    def test_a_version_ref_is_read_by_its_ref_not_its_comment(self):
        self.assert_fails("dtolnay/rust-toolchain@1.96.0 # 1.95.0", "1.96.0")

    def test_a_branch_ref_is_read_by_its_ref_not_its_comment(self):
        self.assert_fails("dtolnay/rust-toolchain@stable # 1.95.0", "")

    def test_a_short_sha_is_read_by_its_ref_not_its_comment(self):
        self.assert_fails(f"dtolnay/rust-toolchain@{SHA[:7]} # 1.95.0", SHA[:4])


if __name__ == "__main__":
    unittest.main()
