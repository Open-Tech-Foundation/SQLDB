#!/usr/bin/env bash
# Download the SQL Logic Test corpus to target/slt: 622 scripts, 110 MB packed
# and 1.1 GB unpacked. A mirror of sqlite.org/sqllogictest at a pinned commit,
# checked by its hash. Does nothing if it is there already.
set -euo pipefail

commit=c93ac416f05635ff5cc490009add936d9753d01d
sha256=0b02c1f4ab85a6c3fc69ace07bb05d24a2b256b99503f78700b2832fb1296b80

cd "$(dirname "$0")/.."
mkdir -p target/slt
cd target/slt
if [ "$(cat corpus/.commit 2>/dev/null)" = "$commit" ]; then
    exit 0
fi
if ! echo "$sha256  corpus.tar.gz" | sha256sum --check --status 2>/dev/null; then
    curl -fsSL -o corpus.tar.gz "https://codeload.github.com/gregrahn/sqllogictest/tar.gz/$commit"
    echo "$sha256  corpus.tar.gz" | sha256sum --check --quiet
fi
mkdir -p corpus
tar xzf corpus.tar.gz -C corpus --strip-components=1
echo "$commit" >corpus/.commit
