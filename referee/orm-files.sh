#!/usr/bin/env bash
# Leave the databases of the Drizzle, Prisma and Kysely suites as files, for
# `referee read`. The suites work in memory, so copies of them are made that
# open a new file each time instead, and are run here. ES-Runtime is not changed.
#
#   referee/orm-files.sh DIRECTORY
#
# ES_RUNTIME is its checkout, by default beside this repository, with its
# adapters and esrun built. Exit code 2 means the suites could not be run.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
runtime="$(cd "${ES_RUNTIME:-$here/../ES-Runtime}" 2>/dev/null && pwd)" || {
    echo "no ES-Runtime beside this repository; set ES_RUNTIME" >&2
    exit 2
}
esrun="${ESRUN:-$runtime/target/release/esrun}"
[ -x "$esrun" ] || { echo "no esrun at $esrun" >&2; exit 2; }
unset PG_URL MYSQL_URL COCKROACH_URL

mkdir -p "$1"
root="$(cd "$1" && pwd)"
rm -rf "$root/files" "$root/suites"
mkdir -p "$root/files" "$root/suites/node_modules"
cd "$root"

# A file of its own for every connection.
to_files() {
    sed -i "s|\"sqlite::memory:\"|(\"sqlite:./files/$1-\" + crypto.randomUUID() + \".db\")|g; s|\./test/\.generated/pool\.db|./files/$1-pool.db|g" "${@:2}"
}

for pair in drizzle:drizzle-orm kysely:kysely; do
    name="${pair%:*}" library="${pair#*:}"
    from="$runtime/packages/$name"
    [ -d "$from/dist/v0" ] || { echo "$name is not built" >&2; exit 2; }
    mkdir -p "suites/$name"
    cp -r "$from/dist" "$from/test" "suites/$name/"
    cp -rL "$from/node_modules/$library" suites/node_modules/
    to_files "$name" suites/"$name"/test/*.mjs
done
generated="$runtime/packages/prisma/test/.generated"
[ -f "$generated/sqlite.js" ] || { echo "run ES-Runtime's Prisma suite once" >&2; exit 2; }
mkdir -p suites/prisma
cp -r "$generated/sqlite.js" "$generated/assets" suites/prisma/
to_files prisma suites/prisma/sqlite.js

# esrun takes a database's path from the script's directory.
mkdir suites/{drizzle,kysely}/test/files suites/prisma/files

pids=() names=()
for suite in drizzle/test/sqlite.mjs drizzle/test/migrate.mjs kysely/test/sqlite.mjs prisma/sqlite.js; do
    "$esrun" --allow-imports --allow-env --allow-read --allow-write "suites/$suite" \
        >"$(tr / - <<<"$suite").log" 2>&1 &
    pids+=($!) names+=("$suite")
done
status=0
for index in "${!pids[@]}"; do
    if wait "${pids[$index]}"; then
        echo "✓ ${names[$index]}"
    else
        echo "✗ ${names[$index]}: see $root/$(tr / - <<<"${names[$index]}").log" >&2
        status=2
    fi
done
mv suites/{drizzle,kysely}/test/files/* suites/prisma/files/* files/
echo "$(find files -name '*.db' | wc -l) databases in $root/files"
exit "$status"
