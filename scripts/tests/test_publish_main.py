"""scripts/publish-main.sh, driven against a fake `gh` and `git`.

The script only runs for real on `main`, after a merge, so this is where
what it publishes is pinned: `main-latest` ends at the commit, holding the
bundle built there, as a pre-release, with nothing else left behind. And
the order (#1184): the bundle is uploaded while the previous `main-latest`
still stands, and `main-latest` moves only once the upload has succeeded,
so a failed upload leaves the channel as it was. A GitHub call that fails
during the swap ends the run without breaking `main-latest` or, once the
old release is gone, keeps the uploaded draft for a publish by hand.

The fakes model the part of GitHub the script touches, in one JSON file:
releases (published, or a draft under a pending tag that is not created
until the draft is published) and tags. They follow `gh` 2.102's own
behaviour, read from its source: `release create` with assets and no
`--draft` makes a draft, uploads, then publishes, and deletes the draft if
an upload fails; with `--draft`, a failed upload leaves the draft behind.
Where `gh` finds a draft by its pending tag and several drafts share it,
the fake returns the oldest, so a script that reuses a draft's name cannot
pass by luck. Publishing a release whose tag already exists keeps the tag
where it is, as GitHub does. A call the fakes do not model fails the test.
FAKE_* settings make one kind of call fail, as a GitHub outage would.
`release list` answers only the query the script makes (draft names);
FAKE_GH_PAUSE holds one run's `gh` at a point until the test lets it go,
so two overlapping runs interleave the same way every time.

A cancelled run is modelled as the runner ends it. The runner signals only
the step's own shell, not `just` or the script, and SIGKILLs what is left
at the end of the job, so the script gets no signal it can act on. The
fake `gh` SIGKILLs the script mid-upload, and the next run must clean up.

    just test-publish-main        (a phase of `just quality`)
"""

import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "publish-main.sh"
OLD = "0123456789ab0123456789ab0123456789ab0123"
NEW = "fedcba9876543210fedcba9876543210fedcba98"
NEWER = "aaaabbbbccccddddeeeeffff0000111122223333"
BUNDLE = "factor-q-0.0.1-x86_64-unknown-linux-musl.tar.gz"
ASSETS = sorted([BUNDLE, BUNDLE + ".sha256"])

FAKE_COMMON = """\
import json, os, signal, sys
STATE = os.path.join(os.environ["FAKE_GH_DIR"], "state.json")
def load():
    with open(STATE) as f:
        return json.load(f)
def save(s):
    with open(STATE, "w") as f:
        json.dump(s, f)
def log(s, *event):
    s["events"].append(list(event))
def live(s):
    # `main-latest` can be fetched: a published release, and its tag.
    return "main-latest" in s["tags"] and any(
        not r["draft"] and r["tag"] == "main-latest" for r in s["releases"])
def die(msg, code=1):
    sys.stderr.write(msg + "\\n")
    sys.exit(code)
"""

FAKE_GH = "#!/usr/bin/env python3\n" + FAKE_COMMON + """\
import time
VALUE_FLAGS = {"--target", "--title", "--notes", "--tag", "--json", "--jq", "--limit"}
DRAFT_NAMES = ".[] | select(.isDraft) | .tagName"
BOOL_FLAGS = {"--draft", "--prerelease", "--yes"}

def parse(args):
    flags, pos, i = {}, [], 0
    while i < len(args):
        a = args[i]
        if a.startswith("--") and "=" in a:
            k, v = a.split("=", 1)
            if k not in BOOL_FLAGS | VALUE_FLAGS:
                die("fake gh: unmodelled flag " + k, 2)
            flags[k] = v
        elif a in VALUE_FLAGS:
            flags[a] = args[i + 1]
            i += 1
        elif a in BOOL_FLAGS:
            flags[a] = "true"
        elif a.startswith("-"):
            die("fake gh: unmodelled flag " + a, 2)
        else:
            pos.append(a)
        i += 1
    return flags, pos

def find(s, tag):
    # A published release by its tag first, then the oldest draft with it pending.
    for r in s["releases"]:
        if not r["draft"] and r["tag"] == tag:
            return r
    drafts = [r for r in s["releases"] if r["draft"] and r["tag"] == tag]
    return min(drafts, key=lambda r: r["id"]) if drafts else None

def publish(s, r):
    if any(o is not r and not o["draft"] and o["tag"] == r["tag"] for o in s["releases"]):
        die("HTTP 422: Validation Failed (tag_name already_exists)")
    if r["tag"] not in s["tags"]:
        s["tags"][r["tag"]] = r["target"] or "default-branch-head"
    r["commit"] = s["tags"][r["tag"]]
    r["draft"] = False
    log(s, "publish", r["tag"], r["commit"], sorted(body for _, body in r["assets"]))

def pause(point):
    # FAKE_GH_PAUSE stops this run's gh once at `point` until the test lets
    # it go, so two runs can be interleaved deterministically.
    if os.environ.get("FAKE_GH_PAUSE") != point:
        return
    run = os.path.join(os.environ["FAKE_GH_DIR"], os.environ["FAKE_GH_RUN"])
    if os.path.exists(run + ".paused"):
        return
    open(run + ".paused", "w").close()
    for _ in range(400):
        if os.path.exists(run + ".resume"):
            return
        time.sleep(0.05)
    die("fake gh: never resumed", 3)

def upload(s, r, path):
    mode = os.environ.get("FAKE_GH_UPLOAD")
    if mode == "killed":
        save(s)
        os.kill(os.getppid(), signal.SIGKILL)
        die("gh: killed", 137)
    if mode == "fail":
        if not r["draft_requested"]:
            s["releases"].remove(r)
        save(s)
        die("HTTP 502: asset upload failed")
    with open(path) as f:
        r["assets"].append([os.path.basename(path), f.read()])
    log(s, "upload", os.path.basename(path), "main-latest live" if live(s) else "main-latest gone")

args = sys.argv[1:]
if args[:1] != ["release"] or len(args) < 3 or args[1] not in ("view", "delete", "create", "edit", "list"):
    die("fake gh: unmodelled call " + " ".join(args), 2)
verb, (flags, pos) = args[1], parse(args[2:])
pause(verb)
if verb == "list":
    if os.environ.get("FAKE_GH_LIST") == "fail":
        die("HTTP 502: Bad Gateway")
    if pos or flags.get("--json") != "tagName,isDraft" or flags.get("--jq") != DRAFT_NAMES:
        die("fake gh: unmodelled call " + " ".join(args), 2)
    for r in load()["releases"]:
        if r["draft"]:
            print(r["tag"])
    sys.exit(0)
s = load()
r = find(s, pos[0])
if pos[0] == "main-latest" and os.environ.get("FAKE_GH_" + verb.upper() + "_MAIN") == "fail":
    die("HTTP 502: Bad Gateway")
if verb == "view":
    if r is None:
        die("release not found")
    print(json.dumps({"tagName": r["tag"]}))
elif verb == "delete":
    if r is None:
        die("release not found")
    s["releases"].remove(r)
    log(s, "delete-release", r["tag"], "draft" if r["draft"] else "published")
elif verb == "create":
    tag, files = pos[0], pos[1:]
    draft = flags.get("--draft") == "true"
    while_uploading = bool(files) and not draft
    if while_uploading and any(not o["draft"] and o["tag"] == tag for o in s["releases"]):
        die("a release with the same tag name already exists: " + tag)
    s["next_id"] += 1
    r = {"id": s["next_id"], "tag": tag, "draft": True, "target": flags.get("--target"),
         "title": flags.get("--title"), "notes": flags.get("--notes"),
         "prerelease": flags.get("--prerelease") == "true",
         "assets": [], "commit": None, "draft_requested": draft}
    s["releases"].append(r)
    if os.environ.get("FAKE_GH_PAUSE") == "upload":
        # The draft exists and nothing is uploaded yet; another run may act now.
        save(s)
        pause("upload")
        s = load()
        r = next((o for o in s["releases"] if o["id"] == r["id"]), None)
        if r is None:
            die("HTTP 404: Not Found (the draft was deleted during the upload)")
    for path in files:
        upload(s, r, path)
    if not draft:
        publish(s, r)
elif verb == "edit":
    if r is None:
        die("release not found")
    mode = os.environ.get("FAKE_GH_EDIT")
    if mode == "fail" or (mode == "fail-once" and not any(e[0] == "edit-failed" for e in s["events"])):
        log(s, "edit-failed", pos[0])
        save(s)
        die("HTTP 502: Bad Gateway")
    if "--tag" in flags:
        r["tag"] = flags["--tag"]
    if "--target" in flags:
        r["target"] = flags["--target"]
    if flags.get("--draft") == "false":
        publish(s, r)
save(s)
"""

FAKE_GIT = "#!/usr/bin/env python3\n" + FAKE_COMMON + """\
args = sys.argv[1:]
s = load()
if args[:1] == ["ls-remote"]:
    exit_code = "--exit-code" in args
    rest = [a for a in args[1:] if a != "--exit-code"]
    if len(rest) != 2 or rest[0] != "origin" or not rest[1].startswith("refs/tags/"):
        die("fake git: unmodelled call " + " ".join(args), 2)
    mode = os.environ.get("FAKE_GIT_LSREMOTE")
    if mode == "fail":
        die("fatal: unable to access the remote: HTTP 502", 128)
    name = rest[1][len("refs/tags/"):]
    # "stale": --exit-code misses a tag that is there, as a lagging read would.
    if name in s["tags"] and not (mode == "stale" and exit_code):
        print(s["tags"][name] + "\\trefs/tags/" + name)
        sys.exit(0)
    sys.exit(2 if exit_code else 0)
if len(args) != 3 or args[:2] != ["push", "origin"] or not args[2].startswith(":refs/tags/"):
    die("fake git: unmodelled call " + " ".join(args), 2)
if os.environ.get("FAKE_GIT_PUSH") == "fail":
    die("fatal: unable to access the remote: HTTP 502", 128)
name = args[2][len(":refs/tags/"):]
if name not in s["tags"]:
    die("error: unable to delete '" + name + "': remote ref does not exist")
del s["tags"][name]
log(s, "delete-tag", name)
save(s)
"""


class PublishMainTest(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        (self.tmp / "bin").mkdir()
        for name, source in (("gh", FAKE_GH), ("git", FAKE_GIT)):
            (self.tmp / "bin" / name).write_text(source)
            (self.tmp / "bin" / name).chmod(0o755)
        self.state = {"releases": [], "tags": {}, "next_id": 100, "events": []}

    def given_main_latest_at(self, commit):
        """A published `main-latest` at `commit`, holding the bundle built there."""
        self.state["releases"].append({
            "id": 1, "tag": "main-latest", "draft": False, "target": commit,
            "title": f"main @ {commit}", "prerelease": True, "commit": commit,
            "assets": [[name, f"bundle {commit}"] for name in ASSETS]})
        self.state["tags"]["main-latest"] = commit

    def start(self, sha, run="main", **fakes):
        """Start the script for `sha`, in a tree of its own with dist/ built there.

        `fakes` become FAKE_* settings for the fakes: gh_upload="fail" is FAKE_GH_UPLOAD.
        """
        tree = self.tmp / f"tree-{run}"
        (tree / "dist").mkdir(parents=True, exist_ok=True)
        for name in ASSETS:
            (tree / "dist" / name).write_text(f"bundle {sha}")
        env = {**os.environ,
               "PATH": f"{self.tmp / 'bin'}{os.pathsep}{os.environ['PATH']}",
               "FAKE_GH_DIR": str(self.tmp),
               "FAKE_GH_RUN": run,
               "FQ_REPO_ROOT": str(tree),
               "FQ_PUBLISH_RETRY_SECONDS": "0",
               **{f"FAKE_{k.upper()}": v for k, v in fakes.items()}}
        return subprocess.Popen(["bash", str(SCRIPT), sha], env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def finish(self, proc):
        """Wait for a started run; return (status, stderr)."""
        _, stderr = proc.communicate(timeout=60)
        self.assertNotIn("unmodelled", stderr, stderr)
        return proc.returncode, stderr

    def wait_for(self, name):
        for _ in range(400):
            if (self.tmp / name).exists():
                return
            time.sleep(0.05)
        self.fail(f"{name} never appeared")

    def publish(self, sha, **fakes):
        """Run the script for `sha` to the end; return (status, stderr)."""
        (self.tmp / "state.json").write_text(json.dumps(self.state))
        result = self.finish(self.start(sha, **fakes))
        self.state = json.loads((self.tmp / "state.json").read_text())
        return result

    def assert_main_latest_is(self, commit):
        """`main-latest` is published at `commit` with the bundle built there."""
        events = self.state["events"]
        published = [r for r in self.state["releases"] if not r["draft"] and r["tag"] == "main-latest"]
        self.assertEqual(len(published), 1, f"main-latest has no release; events: {events}")
        self.assertEqual(self.state["tags"].get("main-latest"), commit, f"main-latest's tag; events: {events}")
        self.assertEqual(published[0]["commit"], commit, "the commit main-latest's release names")
        self.assertEqual(sorted(name for name, _ in published[0]["assets"]), ASSETS)
        self.assertEqual({body for _, body in published[0]["assets"]}, {f"bundle {commit}"},
                         "main-latest's assets were built at another commit")

    def assert_no_draft_left(self):
        drafts = [r["tag"] for r in self.state["releases"] if r["draft"]]
        self.assertEqual(drafts, [], "a draft is left behind")

    def assert_whole(self, status):
        """A run that failed left the old `main-latest`; one that passed, the new one."""
        self.assert_main_latest_is(NEW if status == 0 else OLD)

    def assert_draft_holds_bundle(self, commit):
        """The run's draft is still there with every asset, ready to publish by hand."""
        drafts = [r for r in self.state["releases"] if r["draft"]]
        self.assertEqual(len(drafts), 1, f"the uploaded draft is gone; events: {self.state['events']}")
        self.assertEqual(sorted(drafts[0]["assets"]), sorted([name, f"bundle {commit}"] for name in ASSETS))

    def assert_bundle_not_on_another_commit(self, commit):
        for r in self.state["releases"]:
            if not r["draft"] and any(body == f"bundle {commit}" for _, body in r["assets"]):
                self.assertEqual(r["commit"], commit, f"{commit}'s bundle is published at {r['commit']}")

    def test_a_failed_upload_leaves_main_latest_as_it_was(self):
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, gh_upload="fail")
        self.assertNotEqual(status, 0, "a failed upload must fail the run")
        self.assert_main_latest_is(OLD)
        self.assert_no_draft_left()

    def test_every_asset_is_uploaded_while_the_old_main_latest_still_stands(self):
        self.given_main_latest_at(OLD)
        status, stderr = self.publish(NEW)
        self.assertEqual(status, 0, stderr)
        uploads = [e for e in self.state["events"] if e[0] == "upload"]
        self.assertEqual(sorted(e[1] for e in uploads), ASSETS)
        self.assertEqual({e[2] for e in uploads}, {"main-latest live"},
                         f"main-latest was taken down before the upload finished: {self.state['events']}")

    def test_a_run_cancelled_mid_upload_leaves_main_latest_and_the_next_run_clears_its_draft(self):
        # A newer merge cancels the run (cancel-in-progress) and the script
        # is killed with no chance to clean up.
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, gh_upload="killed")
        self.assertNotEqual(status, 0, "a killed run must not succeed")
        self.assert_main_latest_is(OLD)
        status, stderr = self.publish(NEWER)
        self.assertEqual(status, 0, stderr)
        self.assert_main_latest_is(NEWER)
        self.assert_no_draft_left()

    def test_a_publish_that_keeps_failing_keeps_the_uploaded_draft_and_says_how_to_finish(self):
        self.given_main_latest_at(OLD)
        status, stderr = self.publish(NEW, gh_edit="fail")
        self.assertNotEqual(status, 0, "a publish that never succeeds must fail the run")
        self.assertEqual(len([e for e in self.state["events"] if e[0] == "edit-failed"]), 3,
                         "the publish is tried three times")
        self.assert_draft_holds_bundle(NEW)
        draft = next(r["tag"] for r in self.state["releases"] if r["draft"])
        self.assertIn(f"gh release edit {draft} --tag main-latest --draft=false", stderr)

    def overlap(self, sha_a, sha_b, name):
        # Two publishers at once, as when someone runs `just publish-main`
        # while CI publishes. Run a has uploaded and is about to publish when
        # run b starts, sweeps, and has created its draft but uploaded
        # nothing yet. Run a must not publish b's half-empty draft.
        self.given_main_latest_at(OLD)
        (self.tmp / "state.json").write_text(json.dumps(self.state))
        a = self.start(sha_a, f"{name}-a", gh_pause="edit")
        self.wait_for(f"{name}-a.paused")
        b = self.start(sha_b, f"{name}-b", gh_pause="upload")
        self.wait_for(f"{name}-b.paused")
        (self.tmp / f"{name}-a.resume").touch()
        self.finish(a)
        (self.tmp / f"{name}-b.resume").touch()
        self.finish(b)
        self.state = json.loads((self.tmp / "state.json").read_text())
        for event in self.state["events"]:
            if event[0] == "publish":
                _, _, commit, bodies = event
                self.assertEqual(bodies, [f"bundle {commit}"] * len(ASSETS),
                                 f"a release went out without its whole bundle: {self.state['events']}")

    def test_an_overlapping_runs_draft_is_never_published_by_this_run(self):
        self.overlap(NEW, NEWER, "two-commits")

    def test_an_overlapping_run_of_the_same_commit_is_never_published_by_this_run(self):
        self.overlap(NEW, NEW, "one-commit")

    def test_a_failed_listing_of_drafts_fails_the_run(self):
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, gh_list="fail")
        self.assertNotEqual(status, 0, "a failed listing is not \"no drafts\"")
        self.assert_main_latest_is(OLD)
        self.assertEqual([e for e in self.state["events"] if e[0] == "upload"], [],
                         "the run went on to upload after a failed listing")

    def test_the_sweep_keeps_drafts_that_are_not_publish_mains(self):
        # A tagged release starts as a draft (release.yml); it is not ours.
        self.given_main_latest_at(OLD)
        self.state["releases"].append({
            "id": 50, "tag": "v0.1.0", "draft": True, "target": OLD, "title": "v0.1.0",
            "prerelease": False, "commit": None, "assets": [], "draft_requested": True})
        status, stderr = self.publish(NEW)
        self.assertEqual(status, 0, stderr)
        self.assert_main_latest_is(NEW)
        self.assertEqual([r["tag"] for r in self.state["releases"] if r["draft"]], ["v0.1.0"])

    def test_a_rerun_of_the_same_commit_after_a_killed_run_publishes_a_whole_bundle(self):
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, gh_upload="killed")
        self.assertNotEqual(status, 0)
        status, stderr = self.publish(NEW)
        self.assertEqual(status, 0, stderr)
        self.assert_main_latest_is(NEW)
        self.assert_no_draft_left()

    def test_a_publish_that_fails_once_is_tried_again(self):
        self.given_main_latest_at(OLD)
        status, stderr = self.publish(NEW, gh_edit="fail-once")
        self.assertEqual(status, 0, stderr)
        self.assert_main_latest_is(NEW)
        self.assert_no_draft_left()

    def test_a_failed_delete_of_the_old_release_ends_the_run_with_main_latest_as_it_was(self):
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, gh_delete_main="fail")
        self.assertNotEqual(status, 0, "a failed delete must fail the run")
        self.assert_main_latest_is(OLD)

    def test_a_failed_check_of_the_old_release_leaves_main_latest_whole(self):
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, gh_view_main="fail")
        self.assert_whole(status)

    def test_a_failed_delete_of_the_old_tag_keeps_the_uploaded_draft(self):
        # The old release is gone by then. The new bundle must not be
        # published on the old tag, and must not be lost.
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, git_push="fail")
        self.assertNotEqual(status, 0, "a failed tag delete must fail the run")
        self.assert_bundle_not_on_another_commit(NEW)
        self.assert_draft_holds_bundle(NEW)

    def test_a_failed_check_of_the_old_tag_leaves_main_latest_whole(self):
        self.given_main_latest_at(OLD)
        status, _ = self.publish(NEW, git_lsremote="fail")
        self.assert_whole(status)

    def test_a_publish_that_lands_on_another_commit_fails_the_run(self):
        # The tag survived the swap unseen, so GitHub publishes on it and
        # ignores the target commit. The run must not report success.
        self.given_main_latest_at(OLD)
        status, stderr = self.publish(NEW, git_lsremote="stale")
        if status == 0:
            self.assert_main_latest_is(NEW)
        else:
            self.assertIn("main-latest", stderr)

    def test_a_publish_moves_main_latest_to_the_commit_with_its_bundle(self):
        self.given_main_latest_at(OLD)
        status, stderr = self.publish(NEW)
        self.assertEqual(status, 0, stderr)
        self.assert_main_latest_is(NEW)
        release = next(r for r in self.state["releases"] if r["tag"] == "main-latest")
        self.assertTrue(release["prerelease"], "main-latest is a pre-release, never the latest release")
        self.assertEqual(release["title"], f"main @ {NEW}")
        self.assertEqual(self.state["tags"], {"main-latest": NEW}, "no other tag is left behind")
        self.assert_no_draft_left()

    def test_main_latests_notes_say_the_dogfood_host_pulls_images_not_this_tarball(self):
        # The notes said "Fetched by ops/dogfood/deploy.sh". Since ADR-0035
        # deploy.sh pulls the container images and never fetches a tarball
        # (#1190), so a reader of the release page was sent the wrong way.
        self.given_main_latest_at(OLD)
        status, stderr = self.publish(NEW)
        self.assertEqual(status, 0, stderr)
        notes = next(r for r in self.state["releases"] if r["tag"] == "main-latest")["notes"]
        self.assertNotIn("Fetched by", notes)
        self.assertIn("not a versioned release", notes)
        self.assertIn("container images", notes)
        # The images' tag on its own, not the prefix of the full commit.
        self.assertRegex(notes, rf"\b{NEW[:12]}\b", "the notes do not name the images' tag")

    def test_a_first_publish_with_no_main_latest_yet(self):
        status, stderr = self.publish(NEW)
        self.assertEqual(status, 0, stderr)
        self.assert_main_latest_is(NEW)
        self.assert_no_draft_left()


if __name__ == "__main__":
    unittest.main()
