#!/usr/bin/env bash
# Which build a deploy runs (#1183): a twelve-hex commit, a release by its
# tag, or the newest build of the channel the instance follows — main's
# `main-latest`, or the repository's latest published release. Driven
# through the seam `deploy.sh --resolve <target>`, which prints the tag a
# deploy would write to FQ_TAG and the commit its binaries report, with
# the track and the release repository from FQ_DEPLOY_TRACK and
# FQ_RELEASE_REPO as .env would give them, a stub `docker` serving each
# image's --version line and a stub `curl` serving GitHub's
# latest-release answer. No registry, no network, seconds. An instance
# whose .env names no track follows main, as every instance did before.
#
# A release's images are trusted only when they say so: its daemon image
# must report the release's version and a clean commit, and the latest
# release must be a vX.Y.Z tag. Anything else stops the deploy before it
# pulls the rest. Then, through the seam `deploy.sh --verify <tag>
# <sha>`, every image under the tag must report that commit, and under a
# release's tag that version too.
#
#   ops/dogfood/tests/resolve-target.sh        (just ops-ci)
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
deploy="$here/../deploy.sh"
failed=0
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
repo=registry.test/factor-q
sha=0123456789ab

# `docker`: an image exists when $FAKE_IMAGES has a line "<ref>\t<its
# --version line>"; pull and inspect succeed for it, and `run --rm <ref>
# --version` prints its line. Anything else fails, as a missing image does.
mkdir -p "$tmp/bin"
cat > "$tmp/bin/docker" <<'STUB'
#!/usr/bin/env bash
case "$1" in
    pull) ref="${@: -1}" ;;
    image) ref="$3" ;;
    run) ref="${@: -2:1}" ;;
    *) echo "stub docker: unmodelled call $*" >&2; exit 2 ;;
esac
line="$(awk -F'\t' -v r="$ref" '$1 == r {print $2}' "$FAKE_IMAGES")"
[ -n "$line" ] || exit 1
[ "$1" = run ] && printf '%s\n' "$line"
exit 0
STUB
# `curl`: GitHub's answer for the latest release, or a failure.
cat > "$tmp/bin/curl" <<'STUB'
#!/usr/bin/env bash
[ "${FAKE_CURL_FAIL:-}" = 1 ] && { echo "curl: (22) The requested URL returned error: 404" >&2; exit 22; }
case "${@: -1}" in
    https://api.github.com/repos/${FAKE_RELEASE_REPO}/releases/latest) printf '%s\n' "$FAKE_LATEST" ;;
    *) echo "stub curl: unexpected URL ${*: -1}" >&2; exit 2 ;;
esac
STUB
chmod +x "$tmp/bin/docker" "$tmp/bin/curl"

images() { printf '%s\n' "$@" > "$tmp/images"; }
resolve() {  # resolve <target> [<track>] → $out, $rc; no track = none in .env
    local track=()
    [ $# -ge 2 ] && track=(FQ_DEPLOY_TRACK="$2")
    out="$(env -u FQ_DEPLOY_TRACK PATH="$tmp/bin:$PATH" FAKE_IMAGES="$tmp/images" FQ_IMAGE_REPO="$repo" \
        FQ_RELEASE_REPO=octo/factor-q FAKE_RELEASE_REPO=octo/factor-q "${track[@]}" \
        bash "$deploy" --resolve "$1" 2>&1)"
    rc=$?
}
expect() {  # expect <name> <want stdout>: exit 0 and exactly that
    if [ "$rc" = 0 ] && [ "$out" = "$2" ]; then printf '  ok   %s\n' "$1"
    else printf '  FAIL %s\n       want: %s\n       got:  rc=%s %s\n' "$1" "$2" "$rc" "$out"; failed=1; fi
}
refused() {  # refused <name> <phrase>: a non-zero exit whose message says why
    if [ "$rc" != 0 ] && grep -q -- "$2" <<<"$out"; then printf '  ok   %s\n' "$1"
    else printf '  FAIL %s\n       want: a refusal saying "%s"\n       got:  rc=%s %s\n' "$1" "$2" "$rc" "$out"; failed=1; fi
}

T=$'\t'
release_images() {  # the daemon image of release $1 at commit $2, reporting version $3
    images "$repo/fq-dogfood:$1${T}fqd $3 ($2 x86_64-unknown-linux-musl)" \
           "$repo/fq-dogfood:main-latest${T}fqd 0.1.0 (fedcba987654 x86_64-unknown-linux-musl)"
}

# --- main's channel: unchanged -----------------------------------------------
release_images v0.1.0 "$sha" 0.1.0
resolve latest
expect "an instance whose .env names no track follows main, as before" "fedcba987654 fedcba987654"
resolve latest main
expect "main: the newest main build, tag and commit both its sha" "fedcba987654 fedcba987654"
resolve "$sha" main
expect "a sha by name is its own tag" "$sha $sha"

# --- a release by name ----------------------------------------------------------
release_images v0.1.0 "$sha" 0.1.0
resolve v0.1.0 main
expect "a release by name on the main track: its tag and its commit" "v0.1.0 $sha"
resolve v0.1.0 release
expect "a release by name on the release track likewise" "v0.1.0 $sha"
resolve v0.1.0-rc.1 main
refused "a release with no images is refused" "cannot pull $repo/fq-dogfood:v0.1.0-rc.1"
release_images v0.1.0 "$sha" 0.2.0
resolve v0.1.0 main
refused "an image reporting another version is refused" "not version 0.1.0"
release_images v0.1.0 "$sha-dirty" 0.1.0
resolve v0.1.0 main
refused "an image built from a dirty tree is refused" "not a clean twelve-hex commit"
resolve 0.1.0 main
refused "a version without its v is not a release tag" "neither a release tag"

# --- the release channel ------------------------------------------------------
release_images v0.1.0 "$sha" 0.1.0
FAKE_LATEST='{"tag_name": "v0.1.0", "draft": false, "prerelease": false}' resolve latest release
expect "release: the latest published release, by its tag" "v0.1.0 $sha"
FAKE_LATEST='{"tag_name": "main-latest"}' resolve latest release
refused "a latest release that is not a vX.Y.Z tag is refused" "'main-latest' is not a release tag"
FAKE_LATEST='{"message": "Not Found"}' resolve latest release
refused "a repository with no release is refused" "cannot learn the latest release of octo/factor-q"
FAKE_CURL_FAIL=1 resolve latest release
refused "GitHub not answering is refused" "cannot learn the latest release of octo/factor-q"
resolve latest nightly
refused "an unknown track is refused" "FQ_DEPLOY_TRACK is 'nightly'"
out="$(env -u FQ_RELEASE_REPO PATH="$tmp/bin:$PATH" FAKE_IMAGES="$tmp/images" FQ_IMAGE_REPO="$repo" \
    FQ_DEPLOY_TRACK=release FAKE_RELEASE_REPO=bricef/factor-q FAKE_LATEST='{"tag_name": "v0.1.0"}' \
    bash "$deploy" --resolve latest 2>&1)"
rc=$?
expect "with no FQ_RELEASE_REPO, the releases followed are bricef/factor-q's" "v0.1.0 $sha"

# --- the images under the tag ---------------------------------------------------
# `deploy.sh --verify <tag> <sha>`: every image the deploy runs, pulled by
# <tag>, must report <sha>; under a release's tag, every binary must also
# report the release's version. The ops image prints no version.
verify() {  # verify <tag> <sha> → $out, $rc
    out="$(PATH="$tmp/bin:$PATH" FAKE_IMAGES="$tmp/images" FQ_IMAGE_REPO="$repo" \
        bash "$deploy" --verify "$1" "$2" 2>&1)"
    rc=$?
}
stack() {  # stack <tag> <fqd line> <watcher line> <cron line> <dashboard line> <ops line>
    images "$repo/fq-dogfood:$1${T}$2" "$repo/github-watcher:$1${T}$3" "$repo/fq-cron:$1${T}$4" \
           "$repo/fq-dashboard:$1${T}$5" "$repo/fq-ops:$1${T}$6"
}
m="x86_64-unknown-linux-musl"
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 ($sha $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.1.0 ($sha $m)" "fq-ops $sha"
verify v0.1.0 "$sha"
expect "a release whose images all report its version and commit is accepted" ""
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 ($sha $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.0.9 ($sha $m)" "fq-ops $sha"
verify v0.1.0 "$sha"
refused "a release image reporting another version is refused" "fq-dashboard:v0.1.0 reports version '0.0.9'"
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 (fedcba987654 $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.1.0 ($sha $m)" "fq-ops $sha"
verify v0.1.0 "$sha"
refused "a release image reporting another commit is refused" "github-watcher:v0.1.0 reports 'fedcba987654'"
stack "$sha" "fqd 0.0.1 ($sha $m)" "github-watcher $sha" "fq-cron $sha" "fq-dashboard $sha" "fq-ops $sha"
verify "$sha" "$sha"
expect "a main build from before #1185 (adapters print '<name> <sha>') is accepted: a rollback can meet one" ""
stack "$sha" "fqd 0.0.1 ($sha-dirty $m)" "github-watcher $sha" "fq-cron $sha" "fq-dashboard $sha" "fq-ops $sha"
verify "$sha" "$sha"
refused "a main build from a dirty tree is refused" "fq-dogfood:$sha reports '$sha-dirty'"

exit "$failed"
