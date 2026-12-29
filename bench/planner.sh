#!/usr/bin/env bash
# Queries whose speed depends on the planner, on SQLDB and on SQLite, with the plan of
# each (referee/examples/planner.rs).
#
#   bench/planner.sh [directory] [only queries described with this text]
set -euo pipefail

cd "$(dirname "$0")/.."
folder="$(realpath -m "${1:-target/bench}")"
cd referee
cargo run --release --quiet --example planner -- "$folder" "${2:-}"
