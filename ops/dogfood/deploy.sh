#!/usr/bin/env bash
# ops/dogfood/deploy.sh — tag-bump deploy for the compose stack (ADR-0035,
# #587 slice 4).
#
#   deploy.sh                 deploy the newest build of the channel this
#                             instance follows (FQ_DEPLOY_TRACK in .env):
#                             `main` (the default) is what the images'
#                             `main-latest` tag names right now, `release`
#                             is the repository's latest published release
#   deploy.sh <sha>           deploy that main build — a rollback is this
#                             command with an older sha (a unique prefix is
#                             fine when the images are already on this host)
#   deploy.sh <vX.Y.Z>        deploy that release, by its tag (#1183)
#   deploy.sh --force [...]   proceed even if already running the target
#                             (a .env, fqd.toml or secrets change)
#   deploy.sh --auto          unattended (the ops service's schedule), on
#                             the channel FQ_DEPLOY_TRACK names: defer
#                             while an invocation is in flight, and roll back
#                             by itself when the new build does not come up —
#                             continuous delivery with the same drain, checks
#                             and rollback as a deploy by hand
#                             (ops/dogfood/ops.crontab). A deploy, a rollback,
#                             a failure and a deferral that has lasted
#                             FQ_DEFER_WARN_HOURS go through notify.sh; the
#                             deploy message lists the commits that landed
#   deploy.sh --render-changes <from> <to> <owner/repo>
#                             print that list for the commit subjects on stdin
#                             and exit — the seam ops/dogfood/tests drives
#   deploy.sh --wait-ready <container> <since> <tag>
#                             wait for that container's daemon to log
#                             "Runtime ready" and exit — the other seam
#                             ops/dogfood/tests drives
#   deploy.sh --refresh-tracked <build stack dir> <instance dir>
#                             lay a build's compose.yml and infra/ over an
#                             instance's and exit — the third seam
#   deploy.sh --resolve <target>
#                             print the tag a deploy of <target> ("latest",
#                             a sha or a vX.Y.Z) would write to FQ_TAG, and
#                             the commit it runs, and exit: a dry run, and
#                             the fourth seam
#   deploy.sh --verify <tag> <sha>
#                             check every image the stack runs, pulled by
#                             <tag>, reports <sha> (and a release's version)
#                             and exit — the fifth
#   deploy.sh --live <tag> <sha>
#                             print whether the stack already runs it, by
#                             image ID, and exit — the sixth
#   deploy.sh --may-move <tag> <sha>
#                             print whether an unattended deploy may move
#                             from the running build to it, and exit — the
#                             seventh
#                           Every seam reads the instance's settings from
#                           $FQ_DOGFOOD/.env, as a deploy does, so
#                           `docker compose run --rm ops deploy --resolve
#                           latest` answers what the hourly deploy would do.
#
# A build carries its stack definition, not only its binaries: the fq-ops
# image holds ops/dogfood/compose.yml and infra/ (`fq-ops stack`), and a
# deploy lays the target build's copies over the instance's before `up`,
# so a limit, a service's setting or a broker config is a value in git
# that lands with the hourly deploy — and a rollback puts the previous
# build's back with its binaries. The host holds secrets, the tag and
# facts about itself; nothing that reaches a service is edited there.
#
# Runs from the fq-ops image (ADR-0036): `docker compose run --rm ops deploy
# [...]` is this script, and nothing on the host runs it directly. It is
# itself a one-shot sibling of the `ops` service, so the `up` below may
# recreate the scheduler mid-deploy without touching this process; the
# ops image is pulled, verified, waited on and rolled back with the rest,
# and never stopped.
#
# The host never compiles and never fetches a tarball. Every merge to main
# publishes one image per binary to ghcr.io/bricef (`FQ_IMAGE_REPO` in .env),
# tagged with the twelve-hex commit the binary inside reports; `main-latest`
# is a moving alias for the newest. A tagged release publishes the same
# images tagged with its version (vX.Y.Z) and its commit (#1183). A deploy
# is: pull the target tag, prove every image's binary reports its commit
# (and, for a release, its version), write FQ_TAG in .env, `docker compose
# up -d`. The registry keeps every tag, so the deploy history is the
# registry and the rollback mechanism is the same command with the tag
# that was live before.
#
# Contract: exits 0 ONLY when the daemon, watcher, dashboard and scheduler
# containers run the target tag — checked on the running containers'
# image IDs against the ones the tag names, not on what .env says nor on
# a tag's name — the daemon has logged "Runtime ready"
# since it was started, and the watcher, scheduler and dashboard report
# healthy on their own probes.
#
# Bring-down is graceful (ADR-0027) and needs no ladder: `docker compose
# stop` sends SIGTERM, which the daemon treats as a drain — in-flight
# invocations suspend at their next step boundary, bounded by the drain
# deadline — and compose's stop_grace_period (FQ_STOP_GRACE, longer than
# that deadline) is the fallback kill. The scheduler stops first so no
# fire lands mid-drain; anything already published rides out the restart
# broker-side. The broker and the proxy are not touched by a deploy.
set -euo pipefail

DOGFOOD="${FQ_DOGFOOD:-$HOME/fq-dogfood}"
# notify.sh lives beside this script — in the instance directory on the
# host, in the image's script directory under the ops service (ADR-0036).
NOTIFY="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/notify.sh"
READY_WAIT="${READY_WAIT:-180}"      # seconds to wait for the daemon's "Runtime ready"
HEALTH_WAIT="${HEALTH_WAIT:-90}"     # seconds to wait for the adapters' and dashboard's probes
KEEP_IMAGES="${KEEP_IMAGES:-5}"      # local image tags kept per name, newest first

# The services a deploy restarts, with the image each runs, in the order
# they are brought down (the reverse is compose's business on the way up).
# The ops service is not among them: it is the scheduler this deploy runs
# under, never stopped, recreated last by the `up` — but its image is
# pulled, verified, waited on and rolled back like the others
# (IMAGE_SERVICES), so a script change is deployed and undone as a build.
STACK_SERVICES=(fq-cron fqd github-watcher fq-dashboard)
IMAGE_SERVICES=("${STACK_SERVICES[@]}" ops)
declare -A IMAGE_OF=([fqd]=fq-dogfood [github-watcher]=github-watcher [fq-cron]=fq-cron [fq-dashboard]=fq-dashboard [ops]=fq-ops)

AUTO=0
# --auto stays silent through the resolve/pull/verify preamble — an hourly
# cron run that changes nothing should leave one line in the log, not
# eight — and starts narrating once a deploy is actually going to happen.
QUIET=0
stamp() { [ "$AUTO" = 1 ] && date -u '+%Y-%m-%dT%H:%M:%SZ ' || true; }
log() { [ "$QUIET" = 1 ] && return 0; printf '\n\033[1;36m%s==> %s\033[0m\n' "$(stamp)" "$*"; }
ok()  { [ "$QUIET" = 1 ] && return 0; printf '\033[1;32m%s    ✓ %s\033[0m\n' "$(stamp)" "$*"; }
# Unattended, anything that needs a human goes through notify.sh
# (FQ_NOTIFY_HOOK); by hand, the operator is looking at the terminal.
notify() {  # $1 = subject, $2 = body
    [ "$AUTO" = 1 ] || return 0
    [ -x "$NOTIFY" ] || return 0
    printf '%s\n' "$2" | "$NOTIFY" "$1" || true
}
die() { printf '\n\033[1;31m%s✗ ERROR: %s\033[0m\n' "$(stamp)" "$*" >&2; notify "deploy FAILED" "$*"; exit 1; }
# A quiet exit for --auto: nothing to do, or not now. One line, exit 0, so
# a cron run that changed nothing leaves one line in the log and no mail.
defer() { printf '%s· %s\n' "$(stamp)" "$*"; exit 0; }
# A deferral is fine once and worrying after a day: an invocation stuck
# in flight, or a container never paired, keeps every merge off the host
# with nothing but a quiet line an hour in the log. .deploy.deferred
# remembers since when the same target has been waiting; past
# FQ_DEFER_WARN_HOURS (6) it is reported once, and the file goes when the
# deploy happens or the target changes. A deferral that only a human can
# end — a release refused as older than the running build — passes a
# subject, and is reported at once, still only once per target.
deferring() {  # $1 = target tag, $2 = why, $3 = a subject to report at once (optional)
    local since="" notified="" now age file="$DOGFOOD/.deploy.deferred" hours
    hours="$(sed -n 's/^FQ_DEFER_WARN_HOURS=\(.*\)$/\1/p' .env | tail -1)"; hours="${hours:-6}"
    now="$(date +%s)"
    if [ -f "$file" ]; then IFS=$'\t' read -r sha since notified < "$file" || true; [ "${sha:-}" = "$1" ] || since=""; fi
    [ -n "$since" ] || { since="$now"; notified=""; }
    age=$(( (now - since) / 3600 ))
    if [ -n "${3:-}" ] && [ -z "$notified" ]; then
        notify "$3" "$2"
        notified=notified
    elif [ "$age" -ge "$hours" ] && [ -z "$notified" ]; then
        notify "deploy of $1 deferred for ${age}h" "$2"$'\n'"Every hourly run since $(date -u -d "@$since" '+%Y-%m-%dT%H:%MZ') has found the same. See ops/dogfood/README.md, \"Continuous delivery\"."
        notified=notified
    fi
    printf '%s\t%s\t%s\n' "$1" "$since" "$notified" > "$file"
    defer "$2"
}

# --- what a deploy carries ---------------------------------------------------
# The commits between the build that was live and the one just deployed,
# so the deploy message says what landed rather than only that something
# did. Asked of GitHub through the daemon container's own gh — it holds
# GH_TOKEN and the network the agents use, and the host keeps no current
# checkout (bootstrap.sh copies the scripts out; the clone stays where it
# was) — via the compare endpoint, which needs no fetch and reads a
# twelve-hex prefix. Best effort: the deploy is done by the time this is
# asked, so a failure is one line in the message, never an error.
changes_since() {  # $1 = from sha, $2 = to sha, $3 = owner/repo → subjects, newest first
    local out
    if ! out="$(docker compose exec -T fqd gh api "repos/$3/compare/$1...$2" \
            --jq '.commits | reverse | .[].commit.message | split("\n")[0]' 2>&1)"; then
        printf 'commit list unavailable: %s\n' "$(printf '%s\n' "$out" | grep -v '^$' | tail -1)"
        return 1
    fi
    printf '%s\n' "$out"
}
# The message body, from the subjects on stdin. User-facing commits —
# feat, fix, perf: the conventional types a reader of the dashboard would
# notice — are listed, up to six of a hundred characters each; the rest
# are counted by type, so a deploy of twelve docs commits is one line,
# not twelve. The compare link is where the whole list lives. Pushover
# caps a message at 1024 characters and notify.sh signs it, so the body
# stops at 900.
render_changes() {  # $1 = from sha, $2 = to sha, $3 = owner/repo; subjects on stdin
    local from="$1" to="$2" repo="$3" line kind total=0 facing=0 listed="" others="" body
    declare -A count=()
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        total=$((total + 1))
        case "$line" in
            feat|feat[\(:!]*|fix|fix[\(:!]*|perf|perf[\(:!]*)
                facing=$((facing + 1))
                [ "$facing" -le 6 ] && listed="$listed"$'\n'"• ${line:0:100}" ;;
            *)
                kind="${line%%:*}"; kind="${kind%%(*}"; kind="${kind%%!}"
                case "$kind" in "$line"|*" "*) kind="other" ;; esac   # no "type:" prefix
                count[$kind]=$(( ${count[$kind]:-0} + 1 )) ;;
        esac
    done
    if [ "${#count[@]}" -gt 0 ]; then
        others="$(for kind in "${!count[@]}"; do printf '%s\t%s\n' "${count[$kind]}" "$kind"; done \
            | sort -k1,1nr -k2,2 | awk -F'\t' '{printf "%s%s %s", (NR>1?", ":""), $2, $1}')"
    fi
    if [ "$total" = 0 ]; then
        body="no commits between $from and $to — the same build, or a step back"
    else
        body="from $from · $total commit$([ "$total" = 1 ] || echo s)$listed"
        [ "$facing" -gt 6 ] && body="$body"$'\n'"+$((facing - 6)) more user-facing"
        if [ "$facing" = 0 ]; then body="$body"$'\n'"no user-facing changes; $others"
        elif [ -n "$others" ]; then body="$body"$'\n'"+$((total - facing)) other: $others"; fi
    fi
    body="$body"$'\n'"https://github.com/$repo/compare/$from...$to"
    printf '%s\n' "${body:0:900}"
}
if [ "${1:-}" = "--render-changes" ]; then
    [ $# -eq 4 ] || { echo "usage: deploy.sh --render-changes <from> <to> <owner/repo>  (subjects on stdin)" >&2; exit 2; }
    render_changes "$2" "$3" "$4"
    exit 0
fi

# --- has the daemon come up? --------------------------------------------------
# The daemon's readiness is a line in its log — "Runtime ready. Press
# Ctrl-C to stop.", printed once everything it reports on is running
# (fq-daemon/src/hosted.rs). The whole log since the container started is
# re-read each second, so a line that appeared while this loop slept is
# still there to be found.
#
# Matched with bash's own `case`/`[[`, NEVER by piping the log into
# `grep -q`. Under `set -o pipefail` that pipeline is a trap: `grep -q`
# exits the instant it matches and closes the pipe, the writer dies of
# SIGPIPE as soon as the log outgrows the 64 KiB pipe buffer, and
# pipefail hands the *pipeline* 141 — so the `if` takes the false branch
# on exactly the reads that DO contain the line. A daemon that logs
# little was found; a busy one (a projection rebuild, a backlog of
# triggers dispatching the moment the edge opens) crossed 64 KiB within
# seconds and could never be found again, because the window only grows.
# That is #753: on 2026-09-14 the check reported "did not log 'Runtime
# ready'" for 1200 s about a daemon that had logged it after 15, and
# --auto rolled a good build back. ops/dogfood/tests/idle-check.sh names
# the same hazard; this is the other place it lived.
daemon_ready()   { case "$1" in *"Runtime ready"*) return 0 ;; *) return 1 ;; esac; }
# A start that has already failed, so the loop stops instead of waiting
# out READY_WAIT: a registry the daemon refuses, a panic.
#
# What it must NOT match is a healthy daemon talking about refusals,
# which it does on every start. Since the pricing stack (#744) the load
# reports what it accepted and what it turned away:
#
#   … INFO fq_runtime::pricing::live: accepted a pricing table entries=2935 refused_changes=0 …
#
# and an MCP server that did not come up logs "refusing MCP tool
# registration" at WARN. The pattern here used to be a case-insensitive
# `refus(e|ing)` over the whole log; `refused_changes=0` matched it a
# second before the daemon logged "Runtime ready", so from 2026-09-14
# 12:25 UTC EVERY deploy declared the daemon dead the moment it came
# alive, and --auto rolled a good build back four times (#752).
#
# So two conditions, both on one line:
#
#   1. the line is not one the daemon tagged TRACE/DEBUG/INFO/WARN —
#      a fatal leaves fqd through `eprintln!("{err:#}")` (fq-daemon's
#      `fqd_main`) with no level tag at all, a panic likewise, and an
#      ERROR is not routine. tracing writes the level in ANSI and
#      `docker logs` passes the escapes through byte for byte, so the
#      tag is matched through the colour codes;
#   2. the line carries a phrase the daemon uses only when a start is
#      over: `validate_model_registry`'s "model registry validation
#      failed" (fq-runtime/src/config.rs), the panic hook's "panicked
#      at", a refusal to start.
#
# Phrases, not substrings: a start either ends or it does not, and the
# words for that are few. The level test is the second lock — it keeps
# an agent's output or a trigger's title quoting one of them from
# reading as the daemon's own death.
#
# Matched with bash's own `[[`, NEVER by piping the log into `grep`,
# for the reason daemon_ready gives above.
DAEMON_ANSI=$'(\033\\[[0-9;]*m)*'      # tracing's colour codes, which docker logs keeps
# <ts> <level> — the shape tracing's text format gives a routine line.
DAEMON_ROUTINE="^${DAEMON_ANSI}[0-9]{4}-[0-9]{2}-[0-9]{2}T[^[:space:]]*${DAEMON_ANSI}[[:space:]]+${DAEMON_ANSI}[[:space:]]*(TRACE|DEBUG|INFO|WARN)${DAEMON_ANSI}[[:space:]]"
DAEMON_FATAL='registry validation failed|panicked at|refus(ing|ed) to start'
daemon_failed()  {
    local line rc=1
    shopt -s nocasematch
    # The whole log first: no fatal phrase anywhere and there is nothing
    # to walk — this runs once a second against a log that only grows.
    if [[ "$1" =~ $DAEMON_FATAL ]]; then
        while IFS= read -r line; do
            if [[ "$line" =~ $DAEMON_ROUTINE ]]; then continue; fi
            if [[ "$line" =~ $DAEMON_FATAL ]]; then rc=0; break; fi
        done <<< "$1"
    fi
    shopt -u nocasematch
    return "$rc"
}

# What the daemon was actually saying when the wait ended badly. The
# reason line used to be the whole story and it sent the operator to
# `docker compose logs fqd` — a container that, unattended, the rollback
# has already replaced by the time anyone reads the notification, so the
# evidence was gone. Under --auto the deploy log is the only record
# there will ever be, so it carries the tail rather than a pointer to it.
# Indented, so the deploy's own output is still legible, and never last:
# the caller reads the reason off the final line.
LOG_TAIL="${LOG_TAIL:-30}"       # daemon log lines quoted when the wait fails
quote_log() {  # $1 = the log read since the container started
    local shown
    shown="$(printf '%s\n' "$1" | tail -n "$LOG_TAIL")"
    if [ -z "${shown//[[:space:]]/}" ]; then
        printf 'the daemon logged nothing since it was started\n'
        return 0
    fi
    printf -- '--- last %s lines of the daemon log ---\n' "$LOG_TAIL"
    printf '%s\n' "$shown" | sed 's/^/    | /'
    printf -- '--- end of the daemon log ---\n'
}

# The ready loop, as its own function so ops/dogfood/tests can drive it
# against a stub daemon (`deploy.sh --wait-ready <cid> <since> <tag>`)
# without a compose stack. Returns 0 once the daemon is ready; otherwise
# prints what the daemon said and then the reason, on its last line, and
# returns 1.
wait_ready() {  # $1 = container id, $2 = read logs since, $3 = tag being deployed
    local cid="$1" started="$2" tag="$3" fresh="" tick
    for tick in $(seq 1 "$READY_WAIT"); do
        : "$tick"
        fresh="$(docker logs --since "$started" "$cid" 2>&1 || true)"
        if daemon_failed "$fresh"; then
            quote_log "$fresh"
            echo "the daemon failed to start on $tag (docker compose logs fqd)"
            return 1
        fi
        daemon_ready "$fresh" && return 0
        sleep 1
    done
    quote_log "$fresh"
    echo "the daemon did not log 'Runtime ready' within ${READY_WAIT}s (docker compose logs fqd)"
    return 1
}

if [ "${1:-}" = "--wait-ready" ]; then
    [ $# -eq 4 ] || { echo "usage: deploy.sh --wait-ready <container> <since> <tag>" >&2; exit 2; }
    wait_ready "$2" "$3" "$4"
    exit $?
fi

# --- the stack definition a build carries ---------------------------------
# compose.yml and the configs it mounts, versioned with the build. bring_up
# lays the target build's copies over the instance's before `up`. The
# host-authored files — .env, compose.override.yml, .secrets/ — are not in
# this list and are never touched.
TRACKED=(compose.yml infra/nats.conf infra/Caddyfile infra/Caddyfile.internal)

refresh_tracked() {  # $1 = a build's stack dir, $2 = the instance dir → one line per file
    local f n=0
    for f in "${TRACKED[@]}"; do
        if [ ! -f "$1/$f" ]; then printf '    %s: not in this build, left as is\n' "$f"; continue; fi
        if [ -f "$2/$f" ] && cmp -s "$1/$f" "$2/$f"; then continue; fi
        mkdir -p "$2/$(dirname "$f")"
        # The whole file or nothing: compose reads it the moment `up` runs.
        cp "$1/$f" "$2/$f.new" && mv -f "$2/$f.new" "$2/$f"
        printf '    %s: refreshed\n' "$f"; n=$((n + 1))
    done
    [ "$n" -gt 0 ] || echo "    compose.yml and infra/ already match the build"
}

# A build's stack directory, unpacked into $2. Fails for a build from
# before the image carried one: `stack` is then an unknown verb (exit 2),
# and the instance's files are left as they are.
stack_of_build() {  # $1 = tag, $2 = dir
    docker run --rm "$REPO/fq-ops:$1" stack 2>/dev/null | tar -C "$2" -xf - 2>/dev/null
}

if [ "${1:-}" = "--refresh-tracked" ]; then
    [ $# -eq 3 ] || { echo "usage: deploy.sh --refresh-tracked <build stack dir> <instance dir>" >&2; exit 2; }
    refresh_tracked "$2" "$3"
    exit $?
fi

# --- which build: a target on a track → $TAG and $SHA ----------------------
# TAG is what FQ_TAG holds and every image is pulled by: a main build's
# twelve-hex commit, or a release's vX.Y.Z (#1183). SHA is the commit the
# binaries in those images report. For a main build the two are the same.

# The embedded-SHA readers, on an image rather than a file: the binary is
# run through its entrypoint with --version. Every binary prints
# "<name> <semver> (<sha> <target>)" (#1185); the ops image, which holds
# no binary, prints "fq-ops <sha>", and so did the Go adapters and the
# dashboard in builds from before #1185, which a rollback can still meet.
# A "-dirty" suffix names an unclean build tree.
version_line() { docker run --rm "$1" --version 2>/dev/null; }   # $1 = image ref
sha_in() {     # $1 = a --version line → the commit
    case "$1" in
        *"("*) printf '%s' "$1" | sed -nE 's/.*\(([0-9a-f]+(-dirty)?) .*/\1/p' ;;
        *)     printf '%s' "$1" | awk '{print $2}' ;;
    esac
}
semver_in() {  # $1 = a --version line → the release version, or "" (fq-ops)
    case "$1" in *"("*) printf '%s' "$1" | awk '{print $2}' ;; esac
}
version_sha() {  # $1 = image ref
    local out
    out="$(version_line "$1")" || return 1
    sha_in "$out"
}

# The repository's latest published release, as GitHub's API names it:
# never a draft and never a pre-release, so a release workflow's draft is
# not deployed before the maintainer publishes it. Asked of the public API
# without a token; an hourly deploy is one call an hour. No answer is an
# empty line.
latest_release() {
    curl -fsSL "https://api.github.com/repos/$RELEASE_REPO/releases/latest" 2>/dev/null \
        | jq -r '.tag_name // empty' 2>/dev/null || true
}

# A release, by its tag: its daemon image must report that version and a
# clean commit, and the commit is $SHA.
resolve_release() {  # $1 = vX.Y.Z
    local ref line
    [[ "$1" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "'$1' is not a release tag (vX.Y.Z)"
    TAG="$1"
    ref="$REPO/fq-dogfood:$TAG"
    log "Resolving release $TAG"
    if ! docker pull -q "$ref" >/dev/null 2>&1; then
        docker image inspect "$ref" >/dev/null 2>&1 \
            || die "cannot pull $ref and it is not on this host — a release from before #1183 published no images; logged in to the registry? (docker login ghcr.io)"
    fi
    line="$(version_line "$ref")" || die "$ref: --version failed"
    [ "$(semver_in "$line")" = "${TAG#v}" ] || die "$ref reports '$line', not version ${TAG#v} — tag and content disagree; refusing"
    SHA="$(sha_in "$line")"
    [[ "$SHA" =~ ^[0-9a-f]{12}$ ]] || die "$ref reports commit '$SHA', not a clean twelve-hex commit — refusing"
    ok "$TAG is $SHA"
}

resolve_target() {  # $1 = latest, a sha or a prefix of one, or a vX.Y.Z; $2 = the track
    case "$1" in
        latest)
            case "$2" in
                main)
                    log "Resolving $REPO main-latest"
                    docker pull -q "$REPO/fq-dogfood:main-latest" >/dev/null \
                        || die "cannot pull $REPO/fq-dogfood:main-latest — logged in to the registry? (docker login ghcr.io)"
                    SHA="$(version_sha "$REPO/fq-dogfood:main-latest")"
                    [[ "$SHA" =~ ^[0-9a-f]{12}$ ]] || die "main-latest's fqd reports '$SHA', not a twelve-hex commit — refusing"
                    TAG="$SHA"
                    ok "main-latest is $SHA" ;;
                release)
                    log "Resolving the latest release of $RELEASE_REPO"
                    local latest
                    latest="$(latest_release)"
                    [ -n "$latest" ] || die "cannot learn the latest release of $RELEASE_REPO from GitHub's API (FQ_RELEASE_REPO in .env)"
                    resolve_release "$latest" ;;
                *) die "FQ_DEPLOY_TRACK is '$2': it is main or release" ;;
            esac ;;
        v[0-9]*) resolve_release "$1" ;;
        *)
            if [[ "$1" =~ ^[0-9a-f]{12}$ ]]; then
                SHA="$1"
            else
                # A prefix resolves against the images already on this host —
                # the local deploy history — never against the registry.
                [[ "$1" =~ ^[0-9a-f]{4,11}$ ]] || die "'$1' is neither a release tag (vX.Y.Z), a twelve-hex commit nor a hex prefix of one"
                local matches
                mapfile -t matches < <(docker images --format '{{.Tag}}' "$REPO/fq-dogfood" | grep -E "^${1}[0-9a-f]*$" | sort -u)
                [ "${#matches[@]}" -ge 1 ] || die "no local $REPO/fq-dogfood tag starts with '$1' — give the full twelve-hex commit to pull it"
                [ "${#matches[@]}" -eq 1 ] || die "ambiguous prefix '$1': ${matches[*]}"
                SHA="${matches[0]}"
            fi
            TAG="$SHA"
            ok "target is $SHA" ;;
    esac
}

# What an instance follows when its .env names no track, and where releases
# come from when it names no repository. `main` is what every instance did
# before there were releases to follow, so one that says nothing keeps it.
DEFAULT_TRACK=main
DEFAULT_RELEASE_REPO=bricef/factor-q

# The instance's settings, read from its .env and from nowhere else — the
# deploy and every seam below read them through this one function, so a
# dry run answers what the deploy would do. Which channel `deploy` with no
# target, and so `deploy --auto`, follows is FQ_DEPLOY_TRACK: main's newest
# build or the latest release (#1183). It is a setting of the instance,
# not of a build: what a build carries (its compose.yml and infra/, its
# ops image's crontab) changes with every deploy, so a choice carried
# there would flip between builds that disagree. As compose reads .env,
# the last line for a key wins.
instance_setting() {  # $1 = key → its value in $DOGFOOD/.env, or ""
    sed -n "s/^$1=\(.*\)\$/\1/p" "$DOGFOOD/.env" | tail -1
}
load_settings() {  # → REPO, TRACK, RELEASE_REPO, CURRENT
    [ -f "$DOGFOOD/.env" ] || die "no .env in $DOGFOOD — start from ops/dogfood/.env.example"
    REPO="$(instance_setting FQ_IMAGE_REPO)"; REPO="${REPO:-ghcr.io/bricef}"
    TRACK="$(instance_setting FQ_DEPLOY_TRACK)"; TRACK="${TRACK:-$DEFAULT_TRACK}"
    case "$TRACK" in
        main|release) ;;
        *) die "FQ_DEPLOY_TRACK is '$TRACK' in $DOGFOOD/.env: it is main or release" ;;
    esac
    RELEASE_REPO="$(instance_setting FQ_RELEASE_REPO)"; RELEASE_REPO="${RELEASE_REPO:-$DEFAULT_RELEASE_REPO}"
    CURRENT="$(instance_setting FQ_TAG)"
}

# The commit the live tag runs ($CURRENT_SHA): a main build's tag is its
# commit; a release's is read off its daemon image, which is on this host
# because it is running. Empty when nothing has been deployed, or when the
# image cannot say.
current_commit() {
    CURRENT_SHA=""
    if [[ "$CURRENT" =~ ^[0-9a-f]{12}$ ]]; then CURRENT_SHA="$CURRENT"
    elif [ -n "$CURRENT" ]; then CURRENT_SHA="$(version_sha "$REPO/fq-dogfood:$CURRENT" || true)"; fi
}

if [ "${1:-}" = "--resolve" ]; then
    [ $# -eq 2 ] || { echo "usage: deploy.sh --resolve <target>" >&2; exit 2; }
    QUIET=1
    load_settings
    resolve_target "$2" "$TRACK"
    printf '%s %s\n' "$TAG" "$SHA"
    exit 0
fi

# The coherence check deploy.sh always made on a bundle, on the images: the
# binary inside each image the deploy runs, pulled by $TAG, must report the
# commit $SHA, with no -dirty; under a release's tag, every binary must
# report the release's version too (the ops image prints none).
verify_images() {
    local svc ref line got
    log "Verifying every image's binary reports $SHA"
    for svc in "${IMAGE_SERVICES[@]}"; do
        ref="$REPO/${IMAGE_OF[$svc]}:$TAG"
        line="$(version_line "$ref")" || die "$ref: --version failed"
        got="$(sha_in "$line")"
        [ "$got" = "$SHA" ] || die "$ref reports '$got', not $SHA — tag and content disagree; refusing"
        if [ "$TAG" != "$SHA" ]; then
            got="$(semver_in "$line")"
            [ -z "$got" ] || [ "$got" = "${TAG#v}" ] || die "$ref reports version '$got', not ${TAG#v} — tag and content disagree; refusing"
        fi
    done
    ok "fqd, github-watcher, fq-cron, fq-dashboard and fq-ops all report $SHA$([ "$TAG" = "$SHA" ] || printf ' (%s)' "$TAG")"
}

if [ "${1:-}" = "--verify" ]; then
    [ $# -eq 3 ] || { echo "usage: deploy.sh --verify <tag> <sha>" >&2; exit 2; }
    QUIET=1
    load_settings
    TAG="$2" SHA="$3"
    verify_images
    exit 0
fi

# What runs: the image ID of a service's running container, and the ID of
# the image a tag names on this host now. Compared by ID, never by name: a
# tag pushed again keeps its name and changes its image.
running_image_id() {  # $1 = service → the image ID its running container runs, or ""
    local cid
    cid="$(docker compose ps -q --status running "$1" 2>/dev/null | head -1)"
    [ -n "$cid" ] || return 0
    docker inspect --format '{{.Image}}' "$cid" 2>/dev/null || true
}
tag_image_id() {  # $1 = image ref → the ID of the image it names here, or ""
    docker image inspect --format '{{.Id}}' "$1" 2>/dev/null || true
}

# Whether the stack already runs $TAG: FQ_TAG names it, and every service's
# running container runs the image the tag names now (#1212's review: a
# tag pushed again was taken for live by its name, and the old containers
# stayed up until the nightly backup's `up` recreated them with no
# readiness wait and no rollback).
already_live() {
    local svc want
    [ "$CURRENT" = "$TAG" ] || return 1
    for svc in "${IMAGE_SERVICES[@]}"; do
        want="$(tag_image_id "$REPO/${IMAGE_OF[$svc]}:$TAG")"
        [ -n "$want" ] && [ "$(running_image_id "$svc")" = "$want" ] || return 1
    done
}

if [ "${1:-}" = "--live" ]; then
    [ $# -eq 3 ] || { echo "usage: deploy.sh --live <tag> <sha>" >&2; exit 2; }
    QUIET=1
    load_settings
    TAG="$2" SHA="$3"
    if already_live; then echo live; else echo "not live"; fi
    exit 0
fi

# GitHub's answer to how commit $2 stands to commit $1 — ahead, behind,
# identical or diverged — or "" when it cannot be asked. The public API, no
# token, like latest_release.
compare_status() {  # $1 = base, $2 = head
    curl -fsSL "https://api.github.com/repos/$RELEASE_REPO/compare/$1...$2" 2>/dev/null \
        | jq -r '.status // empty' 2>/dev/null || true
}

# Whether an unattended deploy may move the instance from the build it runs
# ($CURRENT_SHA) to $TAG ($SHA); if not, says why and fails. A main build
# always may: `main-latest` only moves forward. A release may only when
# GitHub says it is ahead of the running build (#1212's review). One that is
# behind, or on a line the running build is not on, would put an older
# daemon over state a newer one wrote, which an older reader may refuse —
# switching a main-following instance to releases while main is ahead does
# exactly that, and so would GitHub's "latest release" moving backwards. A
# deploy by hand is the operator's call, and only says so.
may_move() {
    local status
    [ "$TAG" != "$SHA" ] || return 0
    [ -n "$CURRENT" ] || return 0
    [ "$CURRENT_SHA" != "$SHA" ] || return 0
    if [ -z "$CURRENT_SHA" ]; then
        echo "cannot tell whether $TAG ($SHA) is newer than the running build $CURRENT: no commit read off $REPO/fq-dogfood:$CURRENT"
        return 1
    fi
    status="$(compare_status "$CURRENT_SHA" "$SHA")"
    case "$status" in
        ahead|identical) return 0 ;;
        behind|diverged)
            echo "$TAG ($SHA) is $status the running build $CURRENT ($CURRENT_SHA): an unattended deploy never moves the instance to an older build. Deploy it by hand if you mean to (ops/dogfood/README.md, \"Following releases instead of main\")."
            return 1 ;;
        *)
            echo "cannot tell whether $TAG ($SHA) is newer than the running build $CURRENT ($CURRENT_SHA): GitHub's compare answered '${status:-nothing}'"
            return 1 ;;
    esac
}

if [ "${1:-}" = "--may-move" ]; then
    [ $# -eq 3 ] || { echo "usage: deploy.sh --may-move <tag> <sha>" >&2; exit 2; }
    QUIET=1
    load_settings
    TAG="$2" SHA="$3"
    current_commit
    if why="$(may_move)"; then echo yes; else echo "no: $why"; fi
    exit 0
fi

FORCE=0
WANT="latest"
for arg in "$@"; do
    case "$arg" in
        --force) FORCE=1 ;;
        --auto) AUTO=1; QUIET=1 ;;
        -h|--help) awk 'NR>1 && !/^#/ {exit} NR>1 {sub(/^# ?/, ""); print}' "$0"; exit 0 ;;
        -*) die "unknown flag: $arg" ;;
        *) WANT="$arg" ;;
    esac
done

cd "$DOGFOOD" 2>/dev/null || die "dogfood dir not found: $DOGFOOD (set FQ_DOGFOOD)"
# Unattended, this run's lines go to logs/deploy.log on the bind mount,
# not to the scheduler's log the way hygiene's and backup's do: the `up`
# below recreates the scheduler that captured them, and `--rm` removes
# the sibling this runs in when it exits, so a deploy that succeeded
# left nothing behind but its notification (the guest's first deploy
# from the ops service, 2026-09-13). The file outlives both, and
# supercronic's own "job succeeded/failed" line still marks every run
# in `docker compose logs ops`. By hand, the terminal is the log.
if [ "$AUTO" = 1 ]; then
    mkdir -p logs
    exec >> logs/deploy.log 2>&1
fi
[ -f compose.yml ] || die "no compose.yml in $DOGFOOD — copy ops/dogfood/compose.yml here"
[ -f .env ] || die "no .env in $DOGFOOD — start from ops/dogfood/.env.example"
for f in env dashboard.env nats-auth.conf caddy.env; do
    [ -f ".secrets/$f" ] || die "no .secrets/$f in $DOGFOOD — see ops/dogfood/README.md, Bootstrap"
done
command -v docker >/dev/null || die "docker is required"
docker compose version >/dev/null 2>&1 || die "docker compose (v2) is required"

# One deploy at a time. Two concurrent runs would each stop and start the
# stack; the lock is on the instance directory, so it also covers a deploy
# started from another checkout.
exec 9>"$DOGFOOD/.deploy.lock"
if ! flock -n 9; then
    [ "$AUTO" = 1 ] && defer "another deploy holds $DOGFOOD/.deploy.lock — skipping this run"
    die "another deploy holds $DOGFOOD/.deploy.lock"
fi

load_settings
# What a failed deploy rolls back to: the tag that was live before, if it
# differs from the target (a forced redeploy of the live tag has none).
DEPLOY_CMD="docker compose run --rm ops deploy"   # how a human spells this script (ADR-0036)
rollback_hint() { if [ -n "$CURRENT" ] && [ "$CURRENT" != "$TAG" ]; then echo "Roll back: $DEPLOY_CMD $CURRENT"; else echo "Roll back: $DEPLOY_CMD <an earlier tag — docker images $REPO/fq-dogfood>"; fi; }

# --- 1. resolve the build to deploy → $TAG and $SHA ------------------------
resolve_target "$WANT" "$TRACK"
# The live build's commit: for the list of what landed, and for whether an
# unattended deploy may move from it.
current_commit

# --- 2. pull the target and prove it is what it says -----------------------
# Every image, at the target's tag. A pull that fails is fine when the tag
# is already here (a rollback while the registry is unreachable); a tag
# that is neither pullable nor local is not.
log "Pulling $REPO/*:$TAG"
for svc in "${IMAGE_SERVICES[@]}"; do
    ref="$REPO/${IMAGE_OF[$svc]}:$TAG"
    if ! docker pull -q "$ref" >/dev/null 2>&1; then
        docker image inspect "$ref" >/dev/null 2>&1 || die "cannot pull $ref and it is not on this host"
        printf '    (using local %s — pull failed)\n' "$ref"
    fi
done
ok "all five images present"

verify_images

# --- 3. early exit when the target is already live -------------------------
# How many invocations the running daemon has in flight, or "unknown"
# when it cannot be asked (no container, or its fq is not paired yet —
# the README's one-time step). Asked through the container's own client
# over the edge, like every other question to the daemon — of `fq
# doctor`, whose `executions.in_flight` is read from the worker's live
# execution table, which holds a run from its first WAL write until it
# ends. NOT `fq invocation list --status in_flight`: that reads the
# ownership table, which before #721 had no row for a running run, so it
# answered "idle" while agents were mid-tool and the drain killed them.
# A run now has its row from the same first WAL write, but not one whose
# row that write could not make, or one an earlier build started, and
# the doctor's count still holds those. Neither counts a run still in
# setup: the drain stops it before its first WAL write and its trigger
# is delivered again (#974).
# Stuck invocations count too: a deploy waits until an operator drops
# or resumes them, which FQ_DEFER_WARN_HOURS exists to surface.
in_flight() {
    local cid out
    cid="$(docker compose ps -q --status running fqd 2>/dev/null | head -1)"
    [ -n "$cid" ] || { echo 0; return; }
    out="$(docker compose exec -T fqd fq doctor --json 2>/dev/null)" || { echo unknown; return; }
    # -n with `try input`: exactly one answer whatever arrives — a count,
    # or "unknown" for an empty, unparseable or execution-less report.
    printf '%s' "$out" | jq -rn '(try input catch {}) | .executions.in_flight // "unknown"' 2>/dev/null || echo unknown
}

if [ "$FORCE" != 1 ] && already_live; then
    rm -f "$DOGFOOD/.deploy.deferred"
    [ "$AUTO" = 1 ] && defer "already running $TAG"
    ok "already running $TAG — nothing to do (--force to restart anyway)"
    exit 0
fi

# Never back, unattended: a release behind the running build waits for a
# human, who hears about it once (may_move says why). By hand, the
# operator is told and the deploy goes ahead.
if ! why="$(may_move)"; then
    [ "$AUTO" = 1 ] && deferring "$TAG" "$why" "deploy of $TAG refused: not newer than the running build $CURRENT"
    log "Note: $why"
fi

# Unattended, a deploy waits its turn: the drain suspends in-flight work
# at a step boundary and resumes it under the new build, but a run that is
# mid tool-call when the deadline expires becomes ambiguous and can never
# be resumed (the README's "before any restart"). A daemon that cannot be
# asked is not assumed idle. The next cron run tries again.
if [ "$AUTO" = 1 ]; then
    busy="$(in_flight)"
    case "$busy" in
        0) ;;
        unknown) deferring "$TAG" "cannot ask the daemon whether it is idle (not paired? see README) — deferring $TAG" ;;
        *) deferring "$TAG" "$busy invocation(s) in flight — deferring $TAG" ;;
    esac
    rm -f "$DOGFOOD/.deploy.deferred"
    QUIET=0
    log "AUTO DEPLOY ${CURRENT:-<none>} → $TAG (daemon idle; images verified)"
fi

# --- 4. graceful bring-down --------------------------------------------------
# Scheduler first (no new fires mid-drain), then the daemon — SIGTERM is the
# drain, compose's grace period the deadline — then the stateless two.
for svc in "${STACK_SERVICES[@]}"; do
    if [ -n "$(docker compose ps -q --status running "$svc" 2>/dev/null)" ]; then
        log "Stopping $svc"
        t0=$(date +%s)
        docker compose stop "$svc" >/dev/null 2>&1 || die "docker compose stop $svc failed"
        ok "$svc stopped in $(( $(date +%s) - t0 ))s"
    fi
done

# --- 5. point the stack at a tag, bring it up, verify --------------------------
# One function for the deploy and for the rollback: write the tag, up, wait
# for the daemon's "Runtime ready" since the start, then check every
# container's image. Returns non-zero with the reason on stdout's last
# line rather than dying, so --auto can roll back.
bring_up() {  # $1 = tag (FQ_TAG)
    local tag="$1" started cid reason svc want got stack
    # The build's stack definition first, then its tag: `up` reads both.
    # Reported on stderr so it reaches the terminal and, unattended, the
    # deploy log — this function's stdout is the failure reason.
    stack="$(mktemp -d)"
    if stack_of_build "$tag" "$stack"; then
        log "Laying out $tag's compose.yml and infra/" >&2
        refresh_tracked "$stack" "$DOGFOOD" >&2
    else
        printf '    %s ships no stack definition (a build from before the image carried one) — compose.yml and infra/ left as they are\n' "$tag" >&2
    fi
    rm -rf "$stack"
    if grep -q '^FQ_TAG=' .env; then
        sed -i "s/^FQ_TAG=.*/FQ_TAG=$tag/" .env
    else
        printf 'FQ_TAG=%s\n' "$tag" >> .env
    fi
    ok ".env: FQ_TAG=$tag"
    started="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    log "Bringing the stack up at $tag"
    docker compose up -d --remove-orphans >/dev/null 2>&1 || { echo "docker compose up failed (docker compose logs fqd)"; return 1; }

    log "Waiting for the daemon's 'Runtime ready' (up to ${READY_WAIT}s)"
    cid="$(docker compose ps -q fqd | head -1)"
    [ -n "$cid" ] || { echo "no fqd container after up (docker compose ps)"; return 1; }
    if ! reason="$(wait_ready "$cid" "$started" "$tag")"; then
        printf '%s\n' "$reason"; return 1
    fi
    ok "daemon ready"

    # By image ID, as already_live compares: the name a container was
    # created from says nothing once its tag has been pushed again.
    for svc in "${IMAGE_SERVICES[@]}"; do
        want="$(tag_image_id "$REPO/${IMAGE_OF[$svc]}:$tag")"
        got="$(running_image_id "$svc")"
        [ -n "$want" ] && [ "$got" = "$want" ] \
            || { echo "$svc runs image '${got:-nothing}', not $REPO/${IMAGE_OF[$svc]}:$tag (${want:-not on this host}) (docker compose ps)"; return 1; }
    done
    ok "fqd, github-watcher, fq-cron, fq-dashboard and ops run $tag"

    # The other four images carry their own probes (ADR-0035 clause 8):
    # attached to the broker, serving, scheduling. Wait for each to report
    # healthy; an image from before the probes reports nothing and is not
    # waited on. The daemon's probe is not waited on here — it needs the
    # pairing that a fresh instance does not have yet; "Runtime ready" is
    # its signal. The ops probe is the scheduler's own container, not the
    # sibling this deploy runs in (`compose ps` never lists one-offs).
    log "Waiting for the adapters', the dashboard's and the scheduler's probes (up to ${HEALTH_WAIT}s)"
    local pending="" state
    for _ in $(seq 1 "$HEALTH_WAIT"); do
        pending=""
        for svc in github-watcher fq-cron fq-dashboard ops; do
            cid="$(docker compose ps -q "$svc" 2>/dev/null | head -1)"
            [ -n "$cid" ] || continue
            state="$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{end}}' "$cid" 2>/dev/null || true)"
            case "$state" in ""|healthy) ;; *) pending="$pending $svc=$state" ;; esac
        done
        [ -z "$pending" ] && break
        sleep 1
    done
    [ -z "$pending" ] || { echo "not healthy after ${HEALTH_WAIT}s:$pending (docker inspect --format '{{json .State.Health}}' <container>)"; return 1; }
    ok "github-watcher, fq-cron, fq-dashboard and ops probes healthy"
}

[ -n "$CURRENT" ] && [ "$CURRENT" != "$TAG" ] && ok "moving from $CURRENT"
if ! reason="$(bring_up "$TAG")"; then
    printf '%s\n' "$reason" | grep -v '^$' | grep -vE '^\S*(==>|✓)' || true
    reason="$(printf '%s\n' "$reason" | tail -1)"
    # Unattended: the previous build is known good — put it back and say so.
    # By hand: stop here and say what to run; the operator may want to look
    # at the failed container first.
    if [ "$AUTO" = 1 ] && [ -n "$CURRENT" ] && [ "$CURRENT" != "$TAG" ]; then
        log "ROLLING BACK to $CURRENT — $reason"
        if bring_up "$CURRENT" >/dev/null; then
            printf '\033[1;33m%s    ⟲ rolled back to %s after %s failed: %s\033[0m\n' "$(stamp)" "$CURRENT" "$TAG" "$reason" >&2
            notify "rolled back to $CURRENT — $TAG failed" "$reason"$'\n'"The instance is on $CURRENT, the build it was on before. The failed containers went with the rollback; to look at the failure, deploy by hand — $DEPLOY_CMD $TAG stops on the failed container instead of rolling back. The hourly deploy will try $TAG again unless what it follows moves on."
            exit 1
        fi
        die "rollback to $CURRENT ALSO failed — the stack needs a human (docker compose ps; docker compose logs fqd)"
    fi
    die "$reason. $(rollback_hint)"
fi

# --- 7. prune local image history (the registry keeps every tag) ----------
for name in fq-dogfood github-watcher fq-cron fq-dashboard; do
    i=0
    while read -r tag; do
        [ -n "$tag" ] || continue
        case "$tag" in main-latest|"$TAG"|"<none>") continue ;; esac
        i=$((i + 1))
        [ "$i" -le "$KEEP_IMAGES" ] && continue
        docker rmi "$REPO/$name:$tag" >/dev/null 2>&1 && printf '    pruned %s:%s\n' "$name" "$tag"
    done < <(docker images --format '{{.CreatedAt}}\t{{.Tag}}' "$REPO/$name" | sort -r | cut -f2)
done

# --- done ------------------------------------------------------------------------
# What landed, for the message and the terminal alike. GHW_REPO is the
# repository the watcher already follows — the one these builds come
# from — read from where the watcher reads it: the resolved stack, where
# compose.yml declares it under the watcher's `environment:`. (It was
# once looked for in .env, which never carried it, so the list was never
# rendered; then in .secrets/env, which it has since left.)
GHW_REPO="$(docker compose config --format json 2>/dev/null \
    | jq -r '.services["github-watcher"].environment.GHW_REPO // empty' 2>/dev/null || true)"
# The list is between commits, whatever the tags: a release's tag is
# resolved to its commit above, the live one's to CURRENT_SHA.
DEPLOYED="$TAG$([ "$TAG" = "$SHA" ] || printf ' (%s)' "$SHA")"
if [ -z "$CURRENT" ] || [ "$CURRENT" = "$TAG" ]; then
    changes="first deploy of $DEPLOYED on this host, or a redeploy — nothing to compare"
elif [ -z "$CURRENT_SHA" ]; then
    changes="commit list unavailable: no commit read off $REPO/fq-dogfood:$CURRENT"
elif [ -z "$GHW_REPO" ]; then
    changes="commit list unavailable: compose.yml declares no GHW_REPO for the watcher"
elif subjects="$(changes_since "$CURRENT_SHA" "$SHA" "$GHW_REPO")"; then
    changes="$(printf '%s\n' "$subjects" | render_changes "$CURRENT_SHA" "$SHA" "$GHW_REPO")"
else
    changes="$subjects"$'\n'"https://github.com/$GHW_REPO/compare/$CURRENT_SHA...$SHA"
fi
printf '\n\033[1;32m════════════════════════════════════════════════════\n'
printf '  DEPLOYED — factor-q dogfood stack @ %s\n' "$DEPLOYED"
notify "deployed $DEPLOYED" "$changes"$'\n\n'"$(docker compose ps --format '{{.Service}} {{.State}} {{.Health}}' 2>/dev/null | tr '\n' ';' | sed 's/;$//;s/;/; /g')"
printf '%s\n' "$changes" | sed 's/^/    /'
docker compose ps --format '    {{.Service}}\t{{.State}}\t{{.Health}}\t{{.Image}}' 2>/dev/null || true
printf '    rollback: %s %s   history: docker images %s/fq-dogfood\n' "$DEPLOY_CMD" "${CURRENT:-<tag>}" "$REPO"
printf '════════════════════════════════════════════════════\033[0m\n'
