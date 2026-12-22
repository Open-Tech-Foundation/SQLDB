#!/usr/bin/env bash
# Verify that every crate forbids `unsafe` in its own source (D3) and inherits
# the workspace lints. Cargo applies `[workspace.lints]` only to a crate that
# asks for it, and says nothing about one that does not.
#
#   scripts/check-crates.sh [root]
set -euo pipefail

cd "${1:-$(dirname "$0")/..}"
status=0

for manifest in crates/*/Cargo.toml; do
    crate="$(dirname "$manifest")"
    ok=1
    if ! grep -qx '#!\[forbid(unsafe_code)\]' "$crate/src/lib.rs"; then
        echo "✗ $crate/src/lib.rs: no #![forbid(unsafe_code)]" >&2
        ok=0
    fi
    if ! grep -A1 -x '\[lints\]' "$manifest" | grep -qx 'workspace = true'; then
        echo "✗ $manifest: does not inherit the workspace lints" >&2
        ok=0
    fi
    if [ "$ok" = 1 ]; then echo "✓ $crate"; else status=1; fi
done

exit "$status"
