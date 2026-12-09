#!/usr/bin/env bash
# scripts/publish-main.sh — publish the rolling `main-latest` pre-release
# from dist/ (#102): the binary-only channel for hosts that are not
# containerised.
#
#   scripts/publish-main.sh <sha>        (normally via `just publish-main <sha>`)
#
# Upload first, then move `main-latest` (#1184):
#
# 1. Delete every `main-latest-next-*` draft, before this run's own
#    exists, so never this run's. A cancelled run never cleans up: the runner signals only the step's own
#    shell, not `just` or this script, and SIGKILLs what is left at the
#    end of the job. A failed listing ends the run; it is not "no drafts".
#    The workflow's concurrency group runs one publisher at a time. If two
#    runs do overlap (a manual `just publish-main` while CI publishes),
#    this can delete the other run's draft, and that run then fails; it
#    never publishes a draft that is not its own.
# 2. Upload the bundle into this run's draft, named for the commit and a
#    random nonce. A draft makes no tag and nothing fetches it, so the
#    published `main-latest` stays as it was. If the upload fails, the
#    draft is deleted on the way out.
# 3. Swap. Check for the old release and tag, then delete them, then
#    publish this run's draft, by its own name, as `main-latest` at <sha>,
#    which creates the tag
#    there. Only "it is not there" is an answer: any other failure ends
#    the run, before anything is deleted if it can. Once deleting starts
#    the draft is kept whatever happens, since it holds every asset and
#    the old release is going. The publish is tried three times; if it
#    still fails, the run says how to publish the draft by hand.
# 4. Check that `main-latest` names <sha>. GitHub ignores the target
#    commit when the tag already exists, so a tag that outlived step 3
#    would leave the new bundle on the old commit.
#
# GitHub cannot swap two releases in one call, so `main-latest` is absent
# for the few calls of step 3, but never for the length of an upload.
#
# Recreating both the release and its tag keeps tag, assets, and notes on
# the same commit. The channel keeps no history by design — the image
# registry keeps every commit tag, and that is the rollback history
# (ADR-0035; before it, hosts kept releases/<sha>/ dirs, #102).
#
# Tested by scripts/tests/test_publish_main.py against a fake `gh` and
# `git` (`just test-publish-main`): this only runs for real on main.
set -euo pipefail

sha="${1:?usage: publish-main.sh <sha>}"
root="${FQ_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
cd "$root"
draft="main-latest-next-${sha:0:12}-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
retry_seconds="${FQ_PUBLISH_RETRY_SECONDS:-10}"

# Whether a release exists, published or as a draft under that name.
# "release not found" is an answer; any other failure ends the run.
release_exists() {
    local out
    if out="$(gh release view "$1" --json tagName 2>&1)"; then return 0; fi
    if [[ "$out" == *"release not found"* ]]; then return 1; fi
    printf 'publish-main: cannot tell whether release %s exists:\n%s\n' "$1" "$out" >&2
    exit 1
}

# Whether a tag exists on origin: ls-remote exits 2 when nothing matches.
# Any other failure ends the run.
tag_exists() {
    local rc=0
    git ls-remote --exit-code origin "refs/tags/$1" >/dev/null || rc=$?
    case "$rc" in
        0) return 0 ;;
        2) return 1 ;;
        *) echo "publish-main: cannot tell whether tag $1 exists (git ls-remote exit $rc)" >&2; exit 1 ;;
    esac
}

# 1. Leftover drafts.
drafts="$(gh release list --limit 1000 --json tagName,isDraft --jq '.[] | select(.isDraft) | .tagName')"
while read -r name; do
    if [[ "$name" == main-latest-next-* ]]; then
        gh release delete "$name" --yes
    fi
done <<< "$drafts"

# 2. Upload.
trap 'gh release delete "$draft" --yes >/dev/null 2>&1 || true' EXIT
gh release create "$draft" --draft --prerelease --target "$sha" \
    --title "main @ $sha" \
    --notes "Rolling build of main @ $sha, not a versioned release: every binary in one tarball, for a host that does not run containers. The dogfood host does not fetch it: ops/dogfood/deploy.sh pulls the container images of the same build, tagged ${sha:0:12} and main-latest. Use the tagged releases for versioned installs." \
    ./dist/*

# 3. Swap.
had_release=false had_tag=false
if release_exists main-latest; then had_release=true; fi
if tag_exists main-latest; then had_tag=true; fi
trap - EXIT
if "$had_release"; then gh release delete main-latest --yes; fi
if "$had_tag"; then git push origin :refs/tags/main-latest; fi
for attempt in 1 2 3; do
    if gh release edit "$draft" --tag main-latest --draft=false; then break; fi
    if [ "$attempt" = 3 ]; then
        echo "publish-main: the draft $draft holds the whole bundle but could not be published as main-latest; publish it by hand: gh release edit $draft --tag main-latest --draft=false" >&2
        exit 1
    fi
    sleep "$retry_seconds"
done

# 4. Check.
published="$(git ls-remote origin refs/tags/main-latest | cut -f1)"
if [ "$published" != "$sha" ]; then
    echo "publish-main: main-latest names ${published:-no commit}, not $sha" >&2
    exit 1
fi
