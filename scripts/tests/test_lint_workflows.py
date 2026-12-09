"""scripts/lint-workflows.py, the workflow gate, run against scratch trees.

The gate runs zizmor over `.github/` and fails on three of its audits:
`unpinned-uses` (an action or reusable workflow named by a tag or a
branch, not a full commit SHA), `excessive-permissions` (here: a
workflow-level write two jobs inherit) and `cache-poisoning` (a release
that builds from a cache). It adds one check of its own, `cached-release`:
`actions/cache` or `actions/cache/restore` in a workflow a tag push runs,
which zizmor does not report for a restore-only step. Those are what
#1190 cleared; nothing stopped them coming back. Every other zizmor
finding is left alone here.

Each test writes a small `.github/` tree and runs the gate on it. A tree
with nothing wrong must pass, and a tree with one thing wrong must fail
and say which file and audit. The zizmor binary is the pinned one in
.tools/ (`just install-zizmor`, a dependency of `just
test-lint-workflows`); FQ_ZIZMOR overrides it. If it is missing the tests
fail, never skip. zizmor runs offline: no network.

    just test-lint-workflows        (a phase of `just quality`)
"""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "lint-workflows.py"
ZIZMOR = os.environ.get("FQ_ZIZMOR") or str(ROOT / ".tools" / "zizmor")
SHA = "3d3c42e5aac5ba805825da76410c181273ba90b1"

# One job that reads the repository and runs `steps`.
WORKFLOW = """\
name: t
on: push
permissions: {{}}
jobs:
  a:
    runs-on: ubuntu-latest
    permissions:
      contents: read
    steps:
{steps}
"""


def steps(*uses):
    return "\n".join(f"      - uses: {u}" for u in uses)


class LintWorkflowsTest(unittest.TestCase):
    def setUp(self):
        self.assertTrue(os.access(ZIZMOR, os.X_OK),
                        f"no zizmor at {ZIZMOR}: run `just install-zizmor` (or set FQ_ZIZMOR)")
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)

    def gate(self, files, zizmor=ZIZMOR):
        """Write `files` (path → text) under a scratch root and run the gate; return (status, output)."""
        for path, text in files.items():
            (self.tmp / path).parent.mkdir(parents=True, exist_ok=True)
            (self.tmp / path).write_text(text)
        env = {**os.environ, "FQ_REPO_ROOT": str(self.tmp), "FQ_ZIZMOR": zizmor}
        result = subprocess.run(["python3", str(SCRIPT)], env=env, capture_output=True, text=True)
        return result.returncode, result.stdout + result.stderr

    def assert_passes(self, files):
        status, output = self.gate(files)
        self.assertEqual(status, 0, output)
        return output

    def assert_fails(self, files, path, audit):
        status, output = self.gate(files)
        self.assertNotEqual(status, 0, output)
        self.assertIn(path, output, "the failure does not name the file")
        self.assertIn(audit, output, "the failure does not name the audit")
        return output

    def test_actions_pinned_to_a_commit_pass(self):
        output = self.assert_passes({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps(
                f"actions/checkout@{SHA} # v7.0.1",
                f"Swatinem/rust-cache@{SHA} # v2.9.3")),
        })
        self.assertIn("1 file", output, "the gate does not say it audited the workflow")

    def test_a_github_action_on_a_tag_fails(self):
        self.assert_fails({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps("actions/checkout@v4")),
        }, ".github/workflows/ci.yml", "unpinned-uses")

    def test_a_third_party_action_on_a_branch_fails(self):
        self.assert_fails({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps("dtolnay/rust-toolchain@stable")),
        }, ".github/workflows/ci.yml", "unpinned-uses")

    def test_a_short_sha_is_not_a_pin(self):
        self.assert_fails({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps(f"actions/checkout@{SHA[:7]}")),
        }, ".github/workflows/ci.yml", "unpinned-uses")

    def test_an_unpinned_action_in_a_composite_action_fails(self):
        self.assert_fails({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps(f"actions/checkout@{SHA} # v7.0.1")),
            ".github/actions/setup/action.yml": (
                "name: setup\ndescription: d\nruns:\n  using: composite\n  steps:\n"
                "    - uses: actions/setup-node@v4\n"),
        }, ".github/actions/setup/action.yml", "unpinned-uses")

    def test_a_reusable_workflow_called_by_branch_fails(self):
        self.assert_fails({
            ".github/workflows/ci.yml": (
                "name: t\non: push\npermissions: {}\njobs:\n"
                "  a:\n    uses: octo-org/shared/.github/workflows/build.yml@main\n"),
        }, ".github/workflows/ci.yml", "unpinned-uses")

    def test_an_ignore_comment_does_not_exempt_an_unpinned_action(self):
        self.assert_fails({
            ".github/workflows/ci.yml": WORKFLOW.format(
                steps=steps("actions/checkout@v4 # zizmor: ignore[unpinned-uses]")),
        }, ".github/workflows/ci.yml", "unpinned-uses")

    def test_a_zizmor_config_in_the_tree_does_not_relax_the_gate(self):
        self.assert_fails({
            ".github/zizmor.yml": (
                "rules:\n  unpinned-uses:\n    config:\n      policies:\n"
                "        \"*\": ref-pin\n  cache-poisoning:\n    disable: true\n"),
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps("actions/checkout@v4")),
        }, ".github/workflows/ci.yml", "unpinned-uses")

    def test_a_release_that_restores_a_cache_fails(self):
        self.assert_fails({
            ".github/workflows/release.yml": (
                "name: r\non:\n  push:\n    tags: [\"v*\"]\npermissions: {}\njobs:\n"
                "  build:\n    runs-on: ubuntu-latest\n    permissions:\n      contents: read\n"
                "    steps:\n"
                f"      - uses: actions/checkout@{SHA} # v7.0.1\n"
                f"      - uses: Swatinem/rust-cache@{SHA} # v2.9.3\n"
                "      - run: cargo build --release --locked\n"),
        }, ".github/workflows/release.yml", "cache-poisoning")

    # zizmor 1.33.1's cache-poisoning says nothing, at any persona, about a
    # step that only restores a cache (#1207's review), and actions/cache
    # restores before it saves. So the gate refuses both by name in a
    # workflow a tag push runs.
    @staticmethod
    def release_with(step, on='on:\n  push:\n    tags: ["v*"]\n'):
        return (f"name: r\n{on}permissions: {{}}\njobs:\n"
                "  build:\n    runs-on: ubuntu-latest\n    permissions:\n      contents: read\n"
                "    steps:\n"
                f"      - uses: actions/checkout@{SHA} # v7.0.1\n"
                f"      - uses: {step}\n"
                "        with:\n          path: target\n          key: k\n"
                "      - run: cargo build --release --locked\n")

    def test_a_release_that_restores_a_cache_with_cache_restore_fails(self):
        self.assert_fails({
            ".github/workflows/release.yml": self.release_with(f"actions/cache/restore@{SHA} # v4.3.0"),
        }, ".github/workflows/release.yml", "cached-release")

    def test_a_release_that_uses_actions_cache_fails(self):
        self.assert_fails({
            ".github/workflows/release.yml": self.release_with(f"actions/cache@{SHA} # v4.3.0"),
        }, ".github/workflows/release.yml", "cached-release")

    def test_a_release_triggered_in_flow_style_is_still_a_release(self):
        self.assert_fails({
            ".github/workflows/release.yml": self.release_with(
                f"actions/cache/restore@{SHA} # v4.3.0", on='on: {push: {tags: ["v*"]}}\n'),
        }, ".github/workflows/release.yml", "cached-release")

    def test_a_workflow_no_tag_runs_may_cache(self):
        output = self.assert_passes({
            ".github/workflows/ci.yml": self.release_with(
                f"actions/cache@{SHA} # v4.3.0", on="on:\n  push:\n    branches: [main]  # never tags: [v*]\n"),
        })
        self.assertNotIn("cached-release", output)

    def test_a_write_grant_every_job_inherits_fails(self):
        self.assert_fails({
            ".github/workflows/release.yml": (
                "name: r\non: push\npermissions:\n  contents: write\njobs:\n"
                "  check:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo check\n"
                "  publish:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo publish\n"),
        }, ".github/workflows/release.yml", "excessive-permissions")

    def test_findings_outside_the_gated_audits_pass(self):
        # A checkout that keeps its credentials is zizmor's `artipacked`;
        # setup-just with no version is `unpinned-tools`. Both are real
        # findings on this repository, and neither is this gate's.
        output = self.assert_passes({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps(
                f"actions/checkout@{SHA} # v7.0.1",
                f"extractions/setup-just@{SHA} # v4.0.0")),
        })
        self.assertNotIn("artipacked", output)

    def test_a_workflow_zizmor_cannot_read_fails(self):
        # Beside a good workflow, so that leaving the bad one out would
        # still have audited something and passed.
        self.assert_fails({
            ".github/workflows/good.yml": WORKFLOW.format(steps=steps(f"actions/checkout@{SHA} # v7.0.1")),
            ".github/workflows/bad.yml": "name: t\non: push\njobs: [this is not a job map\n",
        }, ".github/workflows/bad.yml", "zizmor")

    def test_a_tree_with_nothing_to_audit_fails(self):
        status, output = self.gate({".github/README": "no workflows here\n"})
        self.assertNotEqual(status, 0, output)

    def test_a_zizmor_that_audited_nothing_fails_the_gate(self):
        # A zizmor that exits 0 with no findings and no file audited — a
        # future version that logs differently, or one that collected
        # nothing — has checked nothing, and that is not a pass.
        fake = self.tmp / "fake-zizmor"
        fake.write_text("#!/bin/sh\necho '[]'\n")
        fake.chmod(0o755)
        status, output = self.gate({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps("actions/checkout@v4")),
        }, zizmor=str(fake))
        self.assertNotEqual(status, 0, output)
        self.assertIn("audited no file", output)

    def test_a_zizmor_that_fails_fails_the_gate(self):
        # Even one that audited files and printed no finding first: its
        # exit status says the audit did not finish.
        fake = self.tmp / "fake-zizmor"
        fake.write_text("#!/bin/sh\necho ' INFO audit: zizmor: completed ci.yml' >&2\necho '[]'\nexit 2\n")
        fake.chmod(0o755)
        status, output = self.gate({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps("actions/checkout@v4")),
        }, zizmor=str(fake))
        self.assertNotEqual(status, 0, output)
        self.assertIn("exit 2", output)

    def test_just_quality_runs_the_gate(self):
        # The gate is only a gate while `just quality`, which the Code
        # quality CI job runs, calls it.
        show = subprocess.run(["just", "--justfile", str(ROOT / "justfile"), "--show", "quality"],
                              capture_output=True, text=True)
        self.assertEqual(show.returncode, 0, show.stderr)
        self.assertIn("just lint-workflows", show.stdout)
        self.assertIn("just test-lint-workflows", show.stdout)

    def test_a_missing_zizmor_fails_the_gate(self):
        status, output = self.gate({
            ".github/workflows/ci.yml": WORKFLOW.format(steps=steps(f"actions/checkout@{SHA} # v7.0.1")),
        }, zizmor=str(self.tmp / "no-such-zizmor"))
        self.assertNotEqual(status, 0, output)
        self.assertIn("install-zizmor", output)


if __name__ == "__main__":
    unittest.main()
