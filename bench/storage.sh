#!/usr/bin/env bash
# Commits and rows per second of SQLDB's storage beside SQLite (referee/src/speed.rs).
#
#   bench/storage.sh [directory on a real disk, not tmpfs]
set -euo pipefail

cd "$(dirname "$0")/.."
folder="$(realpath -m "${1:-target/bench}")"
cd referee
cargo run --release --quiet -- speed --files "$folder" --report ../target/bench/storage.md
