#!/usr/bin/env bash
# Run the suites of what will be built on SQLDB, against the engine ES-Runtime
# has now: its own database and durable-workers tests, and the SQLite suites of
# its Drizzle, Prisma and Kysely adapters.
#
#   referee/consumers.sh [suite...]     (default: all four)
#
# ES_RUNTIME is its checkout, by default beside this repository. ESRUN is the
# program to test, by default its release build, or for the database tests the
# debug build Cargo makes. The four run at the same time, each with a log.
#
# A suite passes only if it says so: one that ran no checks has not passed.
# Exit code 1 means a suite failed; 2, that they could not be run.
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
runtime="${ES_RUNTIME:-$here/../ES-Runtime}"
logs="${CONSUMER_LOGS:-$here/target/referee/consumers}"

if [ ! -d "$runtime/packages" ]; then
    echo "no ES-Runtime at $runtime; set ES_RUNTIME" >&2
    exit 2
fi
mkdir -p "$logs"
logs="$(cd "$logs" && pwd)"
# The servers of other databases are not our subject.
unset PG_URL MYSQL_URL COCKROACH_URL

suite() {
    case "$1" in
        database)
            # A directory of our own: another run of its tests may be under way.
            export ESRUN_TEST_TMPDIR="$logs/tmp"
            [ -z "${ESRUN:-}" ] || export ESRUN_TEST_BIN="$ESRUN"
            mkdir -p "$ESRUN_TEST_TMPDIR"
            cd "$runtime" && cargo test -p es-runtime-cli --test database --test durable_workers
            ;;
        drizzle | prisma | kysely) "$runtime/packages/$1/test/run.sh" ;;
        *) echo "no suite named $1" && return 2 ;;
    esac
}

suites=("$@")
[ $# -gt 0 ] || suites=(database drizzle prisma kysely)
pids=()
for name in "${suites[@]}"; do
    (suite "$name") >"$logs/$name.log" 2>&1 &
    pids+=($!)
done

status=0
for index in "${!suites[@]}"; do
    name="${suites[$index]}"
    log="$logs/$name.log"
    wait "${pids[$index]}"
    code=$?
    # `test result: ok. 45 passed` from Cargo, `ok sqlite (26 checks` from the rest.
    passed="$(grep -cE '^test result: ok\. [1-9]|^ok .*\([1-9][0-9]* checks' "$log")"
    if [ "$code" = 0 ] && [ "$passed" -gt 0 ]; then
        echo "✓ $name"
    else
        [ "$code" = 0 ] && echo "✗ $name: ran no checks ($log)" || echo "✗ $name: exit code $code ($log)"
        grep -E '^(not ok|FAIL|test .* FAILED|test result: FAILED)|[1-9][0-9]* failed' "$log" | head -20 | sed 's/^/    /'
        status=1
    fi
    grep -E '^test result:|^ok ' "$log" | sed 's/^/    /'
done
exit "$status"
