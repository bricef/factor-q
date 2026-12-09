#!/usr/bin/env python3
"""The workflow gate (#1190): zizmor over .github/, failing on three audits.

    unpinned-uses          an action or a reusable workflow named by a tag
                           or a branch rather than a full commit SHA. A tag
                           can be moved to other code after the fact; a
                           SHA cannot (#1184 pinned every one).
    excessive-permissions  a write grant at workflow level, which every job
                           in the workflow then holds.
    cache-poisoning        a release built from a cache an ordinary run
                           could have written.

#1184 and #1190 cleared all three, and nothing kept them cleared. Every
other zizmor finding is out of this gate's scope and is not reported
here: `artipacked` and `unpinned-tools` have findings on every workflow
today, and gating them is a change of its own.

zizmor runs offline, with every audit at its default ("regular") persona,
and the gate keeps the findings of the three above. Its flags are the
gate's own rules:

    --no-config          a zizmor.yml in the tree cannot relax a policy or
                         disable an audit. zizmor's default policy for
                         `unpinned-uses` is already a full SHA for every
                         action; the tests pin that, so a zizmor bump that
                         loosened it fails them.
    --no-ignores         nor can a `# zizmor: ignore[...]` comment. An
                         exemption is a reviewed change to this file.
    --strict-collection  a workflow zizmor cannot read is a failure, not a
                         file silently left out.

A run that audited no file fails too: a gate that read nothing has
checked nothing.

Usage: lint-workflows.py   (via `just lint-workflows`, a phase of `just
quality`). FQ_REPO_ROOT names the tree to audit (default: this script's
repository); FQ_ZIZMOR the zizmor binary (default: .tools/zizmor, put
there by `just install-zizmor`). Tested by scripts/tests/test_lint_workflows.py.
"""

import json
import os
import pathlib
import subprocess
import sys

GATED = ("unpinned-uses", "excessive-permissions", "cache-poisoning")
REPO = pathlib.Path(__file__).resolve().parents[1]


def fail(message):
    print(f"error: {message} (scripts/lint-workflows.py)", file=sys.stderr)
    return 1


def where(finding, root):
    """`path:line` of a finding's primary location, the path relative to root."""
    locations = finding.get("locations") or [{}]
    primary = next((loc for loc in locations
                    if loc.get("symbolic", {}).get("kind") == "Primary"), locations[0])
    path = primary.get("symbolic", {}).get("key", {}).get("Local", {}).get("verbatim_path", "?")
    try:
        path = str(pathlib.Path(path).resolve().relative_to(root))
    except ValueError:
        pass
    row = primary.get("concrete", {}).get("location", {}).get("start_point", {}).get("row")
    return f"{path}:{row + 1}" if row is not None else path, primary


def main():
    root = pathlib.Path(os.environ.get("FQ_REPO_ROOT") or REPO).resolve()
    zizmor = os.environ.get("FQ_ZIZMOR") or str(REPO / ".tools" / "zizmor")
    if not os.access(zizmor, os.X_OK):
        return fail(f"no zizmor at {zizmor}: run `just install-zizmor`")
    command = [zizmor, "--offline", "--no-config", "--no-ignores", "--strict-collection",
               "--no-exit-codes", "--no-progress", "--format", "json", str(root / ".github")]
    run = subprocess.run(command, capture_output=True, text=True)
    if run.returncode != 0:
        sys.stderr.write(run.stderr)
        return fail(f"zizmor could not audit {root / '.github'} (exit {run.returncode})")
    audited = [line.split("completed ", 1)[1] for line in run.stderr.splitlines()
               if "completed " in line]
    if not audited:
        sys.stderr.write(run.stderr)
        return fail("zizmor audited no file: nothing was checked")
    findings = [f for f in json.loads(run.stdout) if f.get("ident") in GATED]
    for finding in findings:
        location, primary = where(finding, root)
        note = primary.get("symbolic", {}).get("annotation", "")
        feature = primary.get("concrete", {}).get("feature", "").strip()
        print(f"{location}: {finding['ident']}: {finding.get('desc', '')}: {note}")
        if feature:
            print(f"    {feature}")
    sys.stdout.flush()
    files = f"{len(audited)} file{'' if len(audited) == 1 else 's'}"
    if findings:
        return fail(f"{len(findings)} finding(s) in {files} — pin each action to a full "
                    "commit SHA with its version in a comment, grant permissions per job, "
                    "and build releases without a cache")
    print(f"ok: zizmor audited {files}: no {', '.join(GATED)} finding")
    return 0


if __name__ == "__main__":
    sys.exit(main())
