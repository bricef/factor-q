#!/usr/bin/env bash
# Which build a deploy runs, whether it is already running, and whether an
# unattended deploy may move to it (#1183) — through deploy.sh's seams, on
# a scratch instance directory whose .env is the only place settings are
# read from, as on a host: FQ_DEPLOY_TRACK, FQ_IMAGE_REPO, FQ_RELEASE_REPO
# and FQ_TAG. A stub `docker` serves each image's --version line, the
# running containers and the pulled images' IDs; a stub `curl` serves
# GitHub's latest-release and compare answers. No registry, no network,
# seconds.
#
#   deploy.sh --resolve <target>    the tag a deploy would write to FQ_TAG,
#                                   and the commit it runs: a sha, a release
#                                   by its tag, or the newest build of the
#                                   track .env names (main when it names
#                                   none, as before there were releases)
#   deploy.sh --verify <tag> <sha>  every image under the tag reports that
#                                   commit, and under a release's tag that
#                                   version too
#   deploy.sh --live <tag> <sha>    whether the stack already runs it:
#                                   FQ_TAG names it and every running
#                                   container runs the image the tag names
#                                   now, by image ID
#   deploy.sh --may-move <tag> <sha>
#                                   whether an unattended deploy may move
#                                   from FQ_TAG's build to it: never to a
#                                   release behind the running build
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
m="x86_64-unknown-linux-musl"
T=$'\t'

# `docker`. An image exists when $tmp/images has a line "<ref>\t<its
# --version line>[\t<its image ID>]"; pull and inspect succeed for it, `run
# --rm <ref> --version` prints its line and `image inspect --format
# {{.Id}} <ref>` its ID. A service runs when $tmp/running has a line
# "<service>\t<container>\t<image ID>". Anything else fails, as a missing
# image or container does.
mkdir -p "$tmp/bin" "$tmp/instance"
cat > "$tmp/bin/docker" <<'STUB'
#!/usr/bin/env bash
field() { awk -F'\t' -v k="$1" -v n="$2" '$1 == k {print $n}' "$3" 2>/dev/null; }
case "$1 ${2:-}" in
    "compose ps") field "${@: -1}" 2 "$FAKE_RUNNING"; exit 0 ;;
    "inspect --format") id="$(awk -F'\t' -v c="${@: -1}" '$2 == c {print $3}' "$FAKE_RUNNING")"
                        [ -n "$id" ] || exit 1; echo "$id"; exit 0 ;;
    "image inspect") ref="${@: -1}" ;;
    pull*) ref="${@: -1}" ;;
    run*) ref="${@: -2:1}" ;;
    *) echo "stub docker: unmodelled call $*" >&2; exit 2 ;;
esac
line="$(field "$ref" 2 "$FAKE_IMAGES")"
[ -n "$line" ] || exit 1
case "$1" in
    run) printf '%s\n' "$line" ;;
    image) [ "${3:-}" = "--format" ] && field "$ref" 3 "$FAKE_IMAGES" ;;
esac
exit 0
STUB
# `curl`: GitHub's latest release of $FAKE_RELEASE_REPO, and its compare
# of two commits ($FAKE_COMPARE is the JSON), or a failure.
cat > "$tmp/bin/curl" <<'STUB'
#!/usr/bin/env bash
[ "${FAKE_CURL_FAIL:-}" = 1 ] && { echo "curl: (22) The requested URL returned error: 404" >&2; exit 22; }
case "${@: -1}" in
    https://api.github.com/repos/${FAKE_RELEASE_REPO}/releases/latest) printf '%s\n' "$FAKE_LATEST" ;;
    https://api.github.com/repos/${FAKE_RELEASE_REPO}/compare/*) printf '%s\n' "$FAKE_COMPARE" ;;
    *) echo "stub curl: unexpected URL ${*: -1}" >&2; exit 2 ;;
esac
STUB
chmod +x "$tmp/bin/docker" "$tmp/bin/curl"

images() { printf '%s\n' "$@" > "$tmp/images"; }
running() { printf '%s\n' "$@" > "$tmp/running"; }
running
# The instance's .env: the image repository and release repository the
# tests use, then whatever lines the case adds (a track, a tag).
dotenv() { printf 'FQ_IMAGE_REPO=%s\nFQ_RELEASE_REPO=octo/factor-q\n' "$repo" > "$tmp/instance/.env"
           [ $# -eq 0 ] || printf '%s\n' "$@" >> "$tmp/instance/.env"; }
seam() {  # seam <args…> → $out, $rc; settings come from .env alone
    out="$(env -u FQ_DEPLOY_TRACK -u FQ_IMAGE_REPO -u FQ_RELEASE_REPO \
        PATH="$tmp/bin:$PATH" FAKE_IMAGES="$tmp/images" FAKE_RUNNING="$tmp/running" \
        FQ_DOGFOOD="$tmp/instance" FAKE_RELEASE_REPO="${FAKE_RELEASE_REPO:-octo/factor-q}" \
        bash "$deploy" "$@" 2>&1)"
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
says() {  # says <name> <phrase>: exit 0 and the output says it
    if [ "$rc" = 0 ] && grep -q -- "$2" <<<"$out"; then printf '  ok   %s\n' "$1"
    else printf '  FAIL %s\n       want: "%s"\n       got:  rc=%s %s\n' "$1" "$2" "$rc" "$out"; failed=1; fi
}
release_images() {  # the daemon image of release $1 at commit $2, reporting version $3
    images "$repo/fq-dogfood:$1${T}fqd $3 ($2 $m)" "$repo/fq-dogfood:main-latest${T}fqd 0.1.0 (fedcba987654 $m)"
}

# --- the track, from .env and nowhere else ------------------------------------
release_images v0.1.0 "$sha" 0.1.0
export FAKE_LATEST='{"tag_name": "v0.1.0", "draft": false, "prerelease": false}'
dotenv
seam --resolve latest
expect "an instance whose .env names no track follows main, as before" "fedcba987654 fedcba987654"
dotenv "FQ_DEPLOY_TRACK=main"
seam --resolve latest
expect "FQ_DEPLOY_TRACK=main follows main-latest" "fedcba987654 fedcba987654"
dotenv "FQ_DEPLOY_TRACK=release"
seam --resolve latest
expect "FQ_DEPLOY_TRACK=release follows the latest published release" "v0.1.0 $sha"
dotenv "FQ_DEPLOY_TRACK=main" "FQ_DEPLOY_TRACK=release"
seam --resolve latest
expect "the last line for a key wins, as compose reads .env" "v0.1.0 $sha"
dotenv "FQ_DEPLOY_TRACK="
seam --resolve latest
expect "an empty track follows main" "fedcba987654 fedcba987654"
dotenv "FQ_DEPLOY_TRACK=nightly"
seam --resolve latest
refused "a track that is neither main nor release is refused" "FQ_DEPLOY_TRACK is 'nightly'"
dotenv "FQ_DEPLOY_TRACK=Release"
seam --resolve "$sha"
refused "a bad track is refused even for a deploy by sha" "FQ_DEPLOY_TRACK is 'Release'"
dotenv
out="$(env PATH="$tmp/bin:$PATH" FAKE_IMAGES="$tmp/images" FAKE_RUNNING="$tmp/running" FQ_DOGFOOD="$tmp/instance" \
    FAKE_RELEASE_REPO=octo/factor-q FQ_DEPLOY_TRACK=release bash "$deploy" --resolve latest 2>&1)"; rc=$?
expect "FQ_DEPLOY_TRACK in the environment is not a setting: .env says nothing, so main" "fedcba987654 fedcba987654"
printf 'FQ_IMAGE_REPO=%s\nFQ_DEPLOY_TRACK=release\n' "$repo" > "$tmp/instance/.env"
FAKE_RELEASE_REPO=bricef/factor-q seam --resolve latest
expect "with no FQ_RELEASE_REPO, the releases followed are bricef/factor-q's" "v0.1.0 $sha"
rm -f "$tmp/instance/.env"
seam --resolve latest
refused "no .env is refused, as by the deploy" "no .env in"

# --- a target by name -------------------------------------------------------------
dotenv
seam --resolve "$sha"
expect "a sha by name is its own tag" "$sha $sha"
seam --resolve v0.1.0
expect "a release by name on the main track: its tag and its commit" "v0.1.0 $sha"
dotenv "FQ_DEPLOY_TRACK=release"
seam --resolve v0.1.0
expect "a release by name on the release track likewise" "v0.1.0 $sha"
dotenv
seam --resolve v0.1.0-rc.1
refused "a release with no images is refused" "cannot pull $repo/fq-dogfood:v0.1.0-rc.1"
release_images v0.1.0 "$sha" 0.2.0
seam --resolve v0.1.0
refused "an image reporting another version is refused" "not version 0.1.0"
release_images v0.1.0 "$sha-dirty" 0.1.0
seam --resolve v0.1.0
refused "an image built from a dirty tree is refused" "not a clean twelve-hex commit"
seam --resolve 0.1.0
refused "a version without its v is not a release tag" "neither a release tag"

# --- the release track's answers -------------------------------------------------
release_images v0.1.0 "$sha" 0.1.0
dotenv "FQ_DEPLOY_TRACK=release"
FAKE_LATEST='{"tag_name": "main-latest"}' seam --resolve latest
refused "a latest release that is not a vX.Y.Z tag is refused" "'main-latest' is not a release tag"
FAKE_LATEST='{"message": "Not Found"}' seam --resolve latest
refused "a repository with no release is refused" "cannot learn the latest release of octo/factor-q"
FAKE_CURL_FAIL=1 seam --resolve latest
refused "GitHub not answering is refused" "cannot learn the latest release of octo/factor-q"

# --- the images under the tag ---------------------------------------------------
stack() {  # stack <tag> <fqd line> <watcher line> <cron line> <dashboard line> <ops line>
    images "$repo/fq-dogfood:$1${T}$2${T}sha256:d$1" "$repo/github-watcher:$1${T}$3${T}sha256:w$1" \
           "$repo/fq-cron:$1${T}$4${T}sha256:c$1" "$repo/fq-dashboard:$1${T}$5${T}sha256:b$1" \
           "$repo/fq-ops:$1${T}$6${T}sha256:o$1"
}
dotenv
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 ($sha $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.1.0 ($sha $m)" "fq-ops $sha"
seam --verify v0.1.0 "$sha"
expect "a release whose images all report its version and commit is accepted" ""
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 ($sha $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.0.9 ($sha $m)" "fq-ops $sha"
seam --verify v0.1.0 "$sha"
refused "a release image reporting another version is refused" "fq-dashboard:v0.1.0 reports version '0.0.9'"
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 (fedcba987654 $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.1.0 ($sha $m)" "fq-ops $sha"
seam --verify v0.1.0 "$sha"
refused "a release image reporting another commit is refused" "github-watcher:v0.1.0 reports 'fedcba987654'"
stack "$sha" "fqd 0.0.1 ($sha $m)" "github-watcher $sha" "fq-cron $sha" "fq-dashboard $sha" "fq-ops $sha"
seam --verify "$sha" "$sha"
expect "a main build from before #1185 (adapters print '<name> <sha>') is accepted: a rollback can meet one" ""
stack "$sha" "fqd 0.0.1 ($sha-dirty $m)" "github-watcher $sha" "fq-cron $sha" "fq-dashboard $sha" "fq-ops $sha"
seam --verify "$sha" "$sha"
refused "a main build from a dirty tree is refused" "fq-dogfood:$sha reports '$sha-dirty'"

# --- already live? by image, not by tag name --------------------------------------
# The stack runs a container per service; "live" needs FQ_TAG to name the
# target and every container to run the image ID the target's tag names.
stack v0.1.0 "fqd 0.1.0 ($sha $m)" "github-watcher 0.1.0 ($sha $m)" "fq-cron 0.1.0 ($sha $m)" \
    "fq-dashboard 0.1.0 ($sha $m)" "fq-ops $sha"
on_ids() {  # every service running the image ID stack() gave tag $1, but $2=<service> runs $3
    local svc id
    for svc in fqd:d github-watcher:w fq-cron:c fq-dashboard:b ops:o; do
        id="sha256:${svc#*:}$1"
        [ "${svc%%:*}" = "${2:-}" ] && id="$3"
        printf '%s\tc-%s\t%s\n' "${svc%%:*}" "${svc%%:*}" "$id"
    done > "$tmp/running"
}
dotenv "FQ_TAG=v0.1.0"
on_ids v0.1.0
seam --live v0.1.0 "$sha"
expect "a release whose containers all run the tag's images is live" "live"
on_ids v0.1.0 fq-dashboard sha256:old
seam --live v0.1.0 "$sha"
expect "a tag pushed again (same name, a new image) is not live: it gets deployed" "not live"
on_ids v0.1.0 fqd ""
grep -v '^fqd' "$tmp/running" > "$tmp/running.new"; mv "$tmp/running.new" "$tmp/running"
seam --live v0.1.0 "$sha"
expect "a service with no running container is not live" "not live"
dotenv "FQ_TAG=$sha"
on_ids v0.1.0
seam --live v0.1.0 "$sha"
expect "FQ_TAG naming another build is not live" "not live"
stack "$sha" "fqd 0.0.1 ($sha $m)" "github-watcher 0.0.1 ($sha $m)" "fq-cron 0.0.1 ($sha $m)" \
    "fq-dashboard 0.0.1 ($sha $m)" "fq-ops $sha"
on_ids "$sha"
seam --live "$sha" "$sha"
expect "a main build whose containers run its images is live" "live"
running

# --- may an unattended deploy move there? -----------------------------------------
# Only forward: a release behind the running build, or off its line, would
# put an older daemon over state a newer one wrote.
images "$repo/fq-dogfood:v0.1.0${T}fqd 0.1.0 (aaaaaaaaaaaa $m)"
dotenv "FQ_TAG=$sha"
FAKE_COMPARE='{"status": "ahead"}' seam --may-move v0.2.0 bbbbbbbbbbbb
expect "a release ahead of the running build: yes" "yes"
FAKE_COMPARE='{"status": "behind"}' seam --may-move v0.1.0 aaaaaaaaaaaa
says "a release behind the running build: no, and why" "no: v0.1.0 (aaaaaaaaaaaa) is behind the running build $sha"
says "…and it says how to deploy it anyway" "Deploy it by hand"
FAKE_COMPARE='{"status": "diverged"}' seam --may-move v0.1.0 aaaaaaaaaaaa
says "a release off the running build's line: no" "no: v0.1.0 (aaaaaaaaaaaa) is diverged"
FAKE_CURL_FAIL=1 seam --may-move v0.1.0 aaaaaaaaaaaa
says "GitHub not answering: no, it cannot tell" "no: cannot tell whether v0.1.0"
FAKE_CURL_FAIL=1 seam --may-move cccccccccccc cccccccccccc
expect "a main build: yes, without asking (main-latest only moves forward)" "yes"
dotenv "FQ_TAG=v0.1.0"
FAKE_COMPARE='{"status": "behind"}' seam --may-move v0.0.9 dddddddddddd
says "a release tag running is read off its image for the compare" "behind the running build v0.1.0 (aaaaaaaaaaaa)"
FAKE_CURL_FAIL=1 seam --may-move v0.1.0 aaaaaaaaaaaa
expect "the same commit: yes" "yes"
dotenv
FAKE_CURL_FAIL=1 seam --may-move v0.1.0 aaaaaaaaaaaa
expect "a first deploy, nothing running: yes" "yes"

exit "$failed"
