#!/usr/bin/env bash
# Power cuts at every write of an edb workload, for a few seeds at once. Needs
# strace, and edb beside this repository.
#
#   referee/edb.sh [seed...]     (default: 1 2 3 4)
set -euo pipefail

cd "$(dirname "$0")/edb"
if [ ! -d ../../../edb/crates ]; then
    echo "no edb beside this repository" >&2
    exit 2
fi
cargo build --release --quiet
program="$PWD/target/release/sqldb-referee-edb"
base="$(mktemp -d "$([ -d /dev/shm ] && echo /dev/shm || echo "${TMPDIR:-/tmp}")/referee-edb-XXXXXX")"
trap 'rm -rf "$base"' EXIT
[ $# -gt 0 ] || set -- 1 2 3 4
pids=()
for seed in "$@"; do
    mkdir "$base/$seed"
    "$program" "$base/$seed" "$seed" &
    pids+=($!)
done
status=0
for pid in "${pids[@]}"; do wait "$pid" || status=$?; done
exit "$status"
