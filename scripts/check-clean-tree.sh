#!/usr/bin/env bash
# Fail unless the working tree matches HEAD exactly: no modified, staged or
# untracked (non-ignored) files.
#
# `cargo publish` normally refuses a dirty tree, but Cargo cannot read this
# repository's SHA-256 object format and skips that check
# without a word, so releases run this first.
set -euo pipefail
cd "$(dirname "$0")/.."

status="$(git status --porcelain --untracked-files=normal)"
if [[ -n "$status" ]]; then
    echo "✗ the working tree has uncommitted changes:" >&2
    echo "$status" | sed 's/^/    /' >&2
    exit 1
fi
echo "✓ working tree clean at $(git rev-parse --short HEAD)"
