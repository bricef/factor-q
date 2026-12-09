#!/usr/bin/env bash
# Package the release binaries for a target triple into a single bundle:
#   dist/factor-q-<version>-<target>.tar.gz   (+ .sha256)
# The archive holds every requested binary plus LICENSE/README when present.
#
# Usage: scripts/package.sh <target-triple> <spec> [<spec> ...]
# where each <spec> is either
#   <dir>:<bin>         a built binary at <dir>/target/<triple>/release/<bin> —
#                       `.` for the workspace root, where every Rust binary
#                       builds (#194); the Go adapters keep per-adapter dirs
#   <repo-rel-path>     a plain repo file copied into the bundle as-is
#                       (e.g. the dogfood launchers, so they travel with
#                       the binaries they launch — #102)
#   e.g. scripts/package.sh x86_64-unknown-linux-musl .:fq .:fq-cas
# (normally invoked via `just package <target>`, with the justfile's
# `bundle_bins`).
set -euo pipefail

target="${1:?usage: package.sh <target> <crate-dir>:<bin> ...}"
shift
[ "$#" -ge 1 ] || {
    echo "usage: package.sh <target> <crate-dir>:<bin> ..." >&2
    exit 1
}

root="$(cd "$(dirname "$0")/.." && pwd)"
# The release version is the workspace version ([workspace.package] in the
# root Cargo.toml), which `just check-version` ties to the release tag.
version="$(grep -m1 '^version = ' "$root/Cargo.toml" | sed 's/.*"\(.*\)".*/\1/')"

name="factor-q-${version}-${target}"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

# Every binary in the bundle must say it is this build before it goes in:
# "<name> <version> (<sha> <target>)", the commit being the tree's HEAD
# with no -dirty (#1185). Each release runner builds natively, so it can
# run what it packages; a stale build, one from another commit or a dirty
# tree, or one for another target is refused, and nothing is written.
sha="$(git -C "$root" rev-parse --short=12 HEAD)"

for spec in "$@"; do
    if [[ "$spec" != *:* ]]; then
        if [ ! -f "$root/$spec" ]; then
            echo "bundle file not found: $root/$spec" >&2
            exit 1
        fi
        cp "$root/$spec" "$stage/"
        continue
    fi
    crate_dir="${spec%%:*}"
    bin="${spec##*:}"
    bin_path="$root/$crate_dir/target/$target/release/$bin"
    if [ ! -x "$bin_path" ]; then
        echo "binary not found: $bin_path (run 'just build-release $target' first)" >&2
        exit 1
    fi
    want="$bin $version ($sha $target)"
    if ! reported="$("$bin_path" --version 2>&1)"; then
        echo "refusing to package $bin: $bin_path --version failed (built for another platform?): $reported" >&2
        exit 1
    fi
    if [ "$reported" != "$want" ]; then
        echo "refusing to package $bin: it reports '$reported', not '$want' — a stale build, another commit, a dirty tree or another target" >&2
        exit 1
    fi
    cp "$bin_path" "$stage/$bin"
done

# Bundle license + readme when they exist (the LICENSE file lands once the
# license is chosen; packaging tolerates its absence until then).
for f in LICENSE LICENSE-MIT LICENSE-APACHE README.md; do
    [ -f "$root/$f" ] && cp "$root/$f" "$stage/"
done

mkdir -p "$root/dist"
tar -czf "$root/dist/${name}.tar.gz" -C "$stage" .

# Checksum (sha256sum on Linux, shasum on macOS).
(
    cd "$root/dist"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "${name}.tar.gz" >"${name}.tar.gz.sha256"
    else
        shasum -a 256 "${name}.tar.gz" >"${name}.tar.gz.sha256"
    fi
)

echo "packaged dist/${name}.tar.gz ($*)"
