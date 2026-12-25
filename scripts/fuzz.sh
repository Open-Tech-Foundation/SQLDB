#!/usr/bin/env bash
# Run every fuzz target briefly, all at the same time: a regression gate, not a
# discovery campaign. Any crash fails it, and so does a target if under 20% of its
# inputs got as far as what it tests, or if it does not report that. Each says at its
# top what counts. Needs cargo-fuzz and a nightly toolchain.
#
#   scripts/fuzz.sh [seconds] [target...]   (default: 60, all of them)
#
# `--target` is the nightly toolchain's host, passed explicitly: cargo-fuzz
# otherwise defaults to the triple it was itself built for, and a prebuilt
# cargo-fuzz (as CI installs) is static musl, for which no std is installed.
set -euo pipefail

seconds="${1:-60}"
shift || true
host="$(rustc +nightly -vV | sed -n 's/^host: //p')"
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
python3 -I scripts/fuzz-seeds.py fuzz/corpus
cd fuzz
[ $# -gt 0 ] || set -- $(sed -n '/^\[\[bin\]\]/{n;s/^name = "\([a-z_]*\)"$/\1/p}' Cargo.toml)
cargo +nightly fuzz build --target "$host"

pids=()
for name in "$@"; do
    mkdir -p "corpus/$name"
    cargo +nightly fuzz run --target "$host" "$name" "corpus/$name" -- \
        -max_total_time="$seconds" -rss_limit_mb=1024 -timeout=10 -max_len=16384 -mutate_depth=3 \
        >"corpus/$name.log" 2>&1 &
    pids+=($!)
done

status=0
for name in "$@"; do
    if wait "${pids[0]}"; then
        # The runtime can cut into a line of these, so only whole ones count.
        reach="$(sed -nE 's/^reach: ([0-9]+ of [0-9]+ inputs, [0-9]+%)$/\1/p' \
            "corpus/$name.log" | tail -1)"
        percent="${reach##*, }"
        if [ -z "$reach" ]; then
            echo "✗ $name: it did not report its reach" >&2
            status=1
        elif [ "${percent%\%}" -lt 20 ]; then
            echo "✗ $name: only $reach reached what it tests; 20% must" >&2
            status=1
        else
            echo "✓ $name: $reach reached what it tests"
        fi
    else
        echo "✗ $name" >&2
        tail -40 "corpus/$name.log" >&2
        status=1
    fi
    pids=("${pids[@]:1}")
done
exit "$status"
