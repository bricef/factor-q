#!/usr/bin/env bash
# scripts/publish-main.sh — publish the rolling `main-latest` pre-release
# from dist/ (#102): the binary-only channel for hosts that are not
# containerised.
#
#   scripts/publish-main.sh <sha>        (normally via `just publish-main <sha>`)
#
# Recreates both the release and its tag so tag, assets, and notes always
# point at the same commit. The channel keeps no history by design — the
# image registry keeps every commit tag, and that is the rollback history
# (ADR-0035; before it, hosts kept releases/<sha>/ dirs, #102).
set -euo pipefail

sha="${1:?usage: publish-main.sh <sha>}"
root="${FQ_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
cd "$root"

gh release delete main-latest --yes || true
git push origin :refs/tags/main-latest || true
gh release create main-latest --prerelease --target "$sha" \
    --title "main @ $sha" \
    --notes "Rolling deploy artifacts from main @ $sha — not a versioned release. Fetched by ops/dogfood/deploy.sh; use the tagged releases for versioned installs." \
    ./dist/*
