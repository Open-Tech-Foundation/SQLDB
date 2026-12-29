"""Write starting inputs for the fuzz targets, cut from a database SQLite makes.

    python3 -I scripts/fuzz-seeds.py fuzz/corpus
"""

import pathlib
import sqlite3
import sys
import tempfile

corpus = pathlib.Path(sys.argv[1])
SIZE = 512


def seed(target: str, name: str, content: bytes) -> None:
    folder = corpus / target
    folder.mkdir(parents=True, exist_ok=True)
    (folder / f"seed-{name}").write_bytes(content)


with tempfile.TemporaryDirectory() as folder:
    path = pathlib.Path(folder) / "a.db"
    db = sqlite3.connect(path)
    db.execute(f"PRAGMA page_size = {SIZE}")
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("CREATE TABLE t(a, b)")
    db.execute("CREATE INDEX i ON t(b, a)")
    for n in range(60):
        db.execute("INSERT INTO t VALUES (?, ?)", (n * 1.5, "x" * (n * 13)))
    db.execute("DELETE FROM t WHERE rowid % 3 = 0")
    db.commit()
    wal = pathlib.Path(f"{path}-wal").read_bytes()
    seed("wal", "whole", wal[: 32 + 6 * (SIZE + 24)])
    db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    data = path.read_bytes()
    seed("header", "first", data[:100])
    for at in range(0, len(data), SIZE):
        first = b"\0" if at == 0 else b"\1"
        seed("page", str(at // SIZE + 1), first + data[at : at + SIZE])
    db.close()

    path = pathlib.Path(folder) / "b.db"
    db = sqlite3.connect(path)
    db.execute(f"PRAGMA page_size = {SIZE}")
    db.execute("CREATE TABLE t(a, b)")
    db.execute("CREATE INDEX i ON t(b)")
    for n in range(14):
        db.execute("INSERT INTO t VALUES (?, ?)", (n, "x" * (n * 11)))
    db.execute("INSERT INTO t VALUES (99, ?)", ("y" * 700,))
    db.commit()
    seed("tree", "whole", path.read_bytes())
    seed("check", "whole", path.read_bytes())
    # Then changes: what to do, in which tree, with which row, how long.
    grow = b"".join(bytes([n % 2, n, 7 * n % 256, 5 * n % 90]) for n in range(120))
    shrink = b"".join(bytes([2, n, 7 * n % 256, 5 * n % 90]) for n in range(120))
    seed("change", "grow", path.read_bytes() + grow)
    seed("change", "both", path.read_bytes() + grow[:320] + shrink)
    db.close()

    path = pathlib.Path(folder) / "d.db"
    db = sqlite3.connect(path)
    db.execute(f"PRAGMA page_size = {SIZE}")
    db.execute("PRAGMA auto_vacuum = INCREMENTAL")
    db.execute("CREATE TABLE t(a)")
    db.execute("INSERT INTO t VALUES (?)", ("x" * 1200,))
    db.execute("INSERT INTO t VALUES (?)", ("y" * 1200,))
    db.execute("DELETE FROM t WHERE rowid = 1")
    db.commit()
    seed("check", "mapped", path.read_bytes())
    db.close()

    path = pathlib.Path(folder) / "c.db"
    db = sqlite3.connect(path)
    db.execute(f"PRAGMA page_size = {SIZE}")
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("CREATE TABLE t(a)")
    db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    for n in range(3):
        db.execute("INSERT INTO t VALUES (?)", ("x" * (n * 300),))
        db.commit()
    data = path.read_bytes()
    wal = pathlib.Path(f"{path}-wal").read_bytes()
    log = bytes([len(data) // SIZE]) + data
    for at in range(32, len(wal), SIZE + 24):
        log += wal[at : at + 8] + wal[at + 24 : at + 24 + SIZE]
    seed("log", "whole", log)
    db.close()

with tempfile.TemporaryDirectory() as folder:
    path = pathlib.Path(folder) / "e.db"
    db = sqlite3.connect(path, isolation_level=None)
    db.execute(f"PRAGMA page_size = {SIZE}")
    db.execute("CREATE TABLE t(a)")
    for n in range(3):
        db.execute("INSERT INTO t VALUES (?)", ("x" * 400,))
    # So that it writes to the database before it commits.
    db.execute("PRAGMA cache_size = 1")
    db.execute("BEGIN")
    db.execute("UPDATE t SET a = replace(a, 'x', 'yz')")
    data = path.read_bytes()
    journal = pathlib.Path(f"{path}-journal").read_bytes()
    pages = min(7, len(data) // SIZE)
    seed("journal", "whole", bytes([pages]) + data[: pages * SIZE] + journal)
    db.close()

seed("record", "types", bytes([8, 0, 1, 2, 8, 9, 17, 14, 255, 1, 2]) + b"hi!")
seed("record", "real", bytes([2, 7, 64, 4, 0, 0, 0, 0, 0, 0]))
statements = pathlib.Path(__file__).parent.parent / "referee/src/syntax.sql"
for number, line in enumerate(statements.read_text().splitlines()):
    seed("sql", str(number), line.encode())
seed("sql", "generated-twice", b"CREATE TABLE n (a, e AS (0)AS (1), f text AS (2))")

SCHEMAS = [
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT COLLATE nocase UNIQUE, c AS (b) STORED)\n"
    "CREATE UNIQUE INDEX i ON t(c DESC, b COLLATE rtrim, a + 1) WHERE a > 1\n"
    "CREATE VIEW v(x) AS SELECT a FROM t\nCREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1; END",
    "CREATE TABLE w(a, b DEFAULT (1 + 2), c REFERENCES w(a) ON DELETE CASCADE, UNIQUE (b, a),"
    " PRIMARY KEY (b DESC, b, a COLLATE nocase)) WITHOUT ROWID\nCREATE INDEX i ON w(c)",
    "CREATE TABLE s(a INT PRIMARY KEY, b ANY, c TEXT CHECK (c > 1), UNIQUE (c)) STRICT\n"
    "CREATE VIRTUAL TABLE f USING fts5(a, b)",
    "CREATE TABLE t(a, b DEFAULT 1, c TEXT UNIQUE)",
    "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b AS (a + 1), CHECK (a > 0))",
    "CREATE TABLE t(a, b, PRIMARY KEY (a, b)) WITHOUT ROWID\nCREATE INDEX i ON t(b DESC)",
    "CREATE TABLE t(a REFERENCES t(b) ON UPDATE SET NULL DEFERRABLE INITIALLY DEFERRED, b UNIQUE)",
    "CREATE TABLE t(a, b)\nCREATE UNIQUE INDEX i ON t(a, b + 1) WHERE b NOT NULL",
    "CREATE VIEW v AS WITH w(x) AS (VALUES (1)) SELECT x, count(*) FROM w GROUP BY x",
    "CREATE TABLE t(a)\nCREATE TRIGGER r BEFORE UPDATE OF a ON t WHEN new.a > 1 BEGIN"
    " DELETE FROM t WHERE a = old.a; INSERT INTO t VALUES (1); END",
]
for number, text in enumerate(SCHEMAS):
    seed("schema", str(number), text.encode())

for name in ("resolve", "resolve_writes", "listings"):
    queries = pathlib.Path(__file__).parent.parent / f"referee/tests/scripts/{name}.sql"
    for number, line in enumerate(queries.read_text().splitlines()):
        if not line.startswith("--"):
            seed("resolve", f"{name}-{number}", line.encode())

for name in ("table_info", "table_xinfo", "index_list", "table_list"):
    seed("run", name, f"SELECT p.* FROM sqlite_schema s, pragma_{name}(s.name) p".encode())
    seed("script", name, f"CREATE VIEW v AS SELECT * FROM t; PRAGMA {name}(v)".encode())
queries = pathlib.Path(__file__).parent.parent / "referee/tests/scripts/results.sql"
for number, line in enumerate(queries.read_text().splitlines()):
    if line.startswith(("SELECT", "VALUES")):
        seed("run", str(number), line.encode())
for number, condition in enumerate(
    ("a = 5", "a IN (6, 4)", "a > 3 AND a <= 6", "id > -1 AND id < 2", "a = 5 AND b IS NULL")
):
    seed("run", f"index-{number}", f"SELECT id, a, b FROM t WHERE {condition}".encode())
for number, query in enumerate(
    (
        "SELECT id, a FROM t ORDER BY a DESC, b LIMIT 3 OFFSET 1",
        "SELECT DISTINCT a, b FROM t ORDER BY id DESC",
        "SELECT a, count(*), sum(b), group_concat(b, a ORDER BY id DESC) FROM t GROUP BY a"
        " HAVING max(id) > 1 ORDER BY 2",
        "SELECT max(a), b, avg(DISTINCT id) FILTER (WHERE a > 3) FROM t",
        "SELECT min(id) FROM t WHERE a > 4",
    )
):
    seed("run", f"sorted-{number}", query.encode())
for number, query in enumerate(
    (
        "SELECT x.id, y.d FROM t AS x LEFT JOIN t AS y ON y.a = x.id AND y.b IS NULL",
        "SELECT * FROM t AS x FULL JOIN (t AS y JOIN t AS z USING (id)) ON x.a > z.a",
        "SELECT * FROM t NATURAL RIGHT JOIN (SELECT id, 1 AS k FROM t WHERE a = 5)",
        "SELECT (SELECT max(y.e) FROM t AS y WHERE y.id < t.id), a IN (SELECT a FROM t) FROM t",
        "SELECT id FROM t WHERE (id, a) IN (SELECT a, id FROM t) OR EXISTS (SELECT 1 WHERE id > 1)",
        "SELECT a FROM t UNION SELECT b FROM t EXCEPT SELECT 1 INTERSECT SELECT id FROM t ORDER BY 1",
        "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + t.id FROM n, t WHERE i < 9 ORDER BY 1 LIMIT 5)"
        " SELECT * FROM n, n AS m",
        "WITH w AS MATERIALIZED (SELECT a, count(*) AS c FROM t GROUP BY a) SELECT * FROM w JOIN t USING (a)",
    )
):
    seed("run", f"joined-{number}", query.encode())
for number, query in enumerate(
    (
        "SELECT row_number() OVER w, rank() OVER w, ntile(3) OVER w, lag(a, 2, b) OVER w FROM t"
        " WINDOW w AS (PARTITION BY b ORDER BY a DESC)",
        "SELECT sum(a) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING EXCLUDE TIES),"
        " nth_value(b, 2) OVER (ORDER BY a GROUPS 1 PRECEDING) FROM t",
        "SELECT max(a) OVER (ORDER BY a RANGE BETWEEN 1.5 PRECEDING AND 2 FOLLOWING),"
        " percent_rank() OVER (ORDER BY b NULLS LAST) FROM t ORDER BY 1 LIMIT 4",
        "SELECT b, count(*), sum(count(*)) FILTER (WHERE b) OVER (ORDER BY b) FROM t GROUP BY b",
        "SELECT id FROM t WHERE a IN (SELECT first_value(a) OVER (PARTITION BY t.b) FROM t AS u)",
    )
):
    seed("run", f"windows-{number}", query.encode())

# A function by its number in `call.rs`, and arguments: `t` is a text.
for number, (function, *arguments) in enumerate([
    (2, "2024-02-30T12:34:56.789+05:30", "+1 month", "floor", "localtime"),
    (2, "now", "start of year", "weekday 3", "-0001-02-03 04:05", "utc", "subsec"),
    (2, "-1234567.89", "auto", "+12.5 hours", "-23:59:59.5"),
    (3, "12:00", "ceiling", "end of month"),
    (5, "%d %e %f %F %G %g %H %I %j %J %k %l %m %M %p %P %R %s %S %T %u %U %V %w %W %Y %%", "9999-12-31"),
    (6, "2024-02-29 12:00", "2023-12-31"),
    (7, "%-+ #!0,12.3lld|%05.1f|%!g|%e|%.*s|%q%Q%w%j%J|%c%r%x", "12", "3.5", "1e5", "7", "é", "'"),
    (8, "héllo", "-3", "2"), (9, "aéb", "b"), (10, "aaa", "aa", "b"), (11, "xax", "x"),
    (15, "41 4a", " "), (16, "\\0041\\+01F600\\\\"), (18, "2.675", "2"),
]):
    seed("call", str(number), bytes([function]) + b"\xfe".join(b"t" + a.encode() for a in arguments))

# How it is walked, a path without its `$`, and JSON or JSONB.
for number, (how, path, json) in enumerate([
    (0, b"", b'{"a": [1, -2.5e3, "x\\u00e9\\n", true, null, {}], "b c": {"d": []}}'),
    (0, b".a[#-1]", b"{a: [.5, 5., +0x1F, 'it\\'s\\x41', Infinity, NaN,], /* c */ $b: 1} // d"),
    (2, b'."b c"[0]', b'{"b c": [[1, 2]]}'),
    (1, b"[1]", bytes.fromhex("cb0c1331175ac7036162630001")),
    (0, b"", b"[[], {}, [1, [2, {'x': -0.0}]], \"\\ud83d\\ude00\"]"),
    (2, b"", b"{a: 1, b: [true, false], c: 'x'}"),
    (0, b".x", b'{"x": "y", "z": 9e99}'),
    (3, b"", bytes.fromhex("4c17611331")),
    *[(4 * place, b".a", b'{"a": {"b": [1, 2]}, "c": null}') for place in range(1, 14)],
    (4 * 5, b"[1]", b'[1, [2], "x"]'),
    (4 * 1, b".a.new[0].x", b'{"a": {}}'),
]):
    seed("json", str(number), bytes([how]) + path + b"\xfe" + json)

# Scripts, each after the byte that says on which database it runs. 0 is a new one,
# and others have tables from `script.rs`, with one byte of the file changed or not.
for number, script in enumerate([
    "CREATE TABLE x(a UNIQUE, b DEFAULT 3); INSERT INTO x VALUES (1, 2), (2, 3);"
    "UPDATE OR REPLACE x SET a = 1; DELETE FROM x WHERE b; DROP TABLE x",
    "INSERT INTO x VALUES (1, 5), (7, 7) ON CONFLICT(a) DO UPDATE SET b = excluded.b WHERE x.b > 1 ON CONFLICT DO NOTHING RETURNING *",
    "BEGIN; INSERT INTO c VALUES (9, 9); SAVEPOINT s; DROP TABLE p; ROLLBACK TO s; COMMIT",
    "CREATE UNIQUE INDEX i ON p(b || a) WHERE a > 1; DELETE FROM p; DROP INDEX i",
    "CREATE TABLE y AS SELECT * FROM p JOIN c; CREATE VIEW v AS SELECT * FROM y;"
    "INSERT INTO y SELECT * FROM v; DROP VIEW v",
    "PRAGMA foreign_keys = OFF; DROP TABLE p; PRAGMA foreign_keys = ON; INSERT INTO c VALUES (1, 1)",
    "SAVEPOINT a; INSERT INTO w VALUES (1, 2); RELEASE a; REPLACE INTO w VALUES (1, 3)",
    "INSERT INTO sqlite_sequence VALUES ('p', 'x'); INSERT INTO p(a) VALUES (1); DELETE FROM sqlite_sequence",
    "INSERT INTO p(a) VALUES (7), (8) RETURNING *, rowid, (SELECT count(*) FROM p);"
    "UPDATE p SET id = id + 9 RETURNING b, id IN (SELECT p FROM c);"
    "DELETE FROM p RETURNING a, (SELECT max(a) FROM p); DELETE FROM w RETURNING *",
    "CREATE TABLE n(a, g1 INT AS (a + 1) UNIQUE, g2 TEXT AS (g1 || a) STORED NOT NULL,"
    " CHECK (g2 > '')); INSERT INTO n(a) VALUES (1), (2); UPDATE n SET a = a + 5 RETURNING *;"
    " ALTER TABLE n ADD COLUMN g3 AS (g1 * 2); UPDATE OR REPLACE n SET a = 1; DELETE FROM n",
    "CREATE VIEW v AS SELECT id, a FROM p; CREATE TRIGGER i INSTEAD OF INSERT ON v BEGIN"
    " INSERT INTO p(a) VALUES (new.a); END; CREATE TRIGGER u INSTEAD OF UPDATE OF a ON v BEGIN"
    " UPDATE p SET a = new.a WHERE id = old.id; END; INSERT INTO v VALUES (1, 2) RETURNING *;"
    " UPDATE v SET a = a + 1 RETURNING (SELECT count(*) FROM v)",
    "PRAGMA recursive_triggers = ON; CREATE TRIGGER r AFTER INSERT ON p WHEN new.id < 9 BEGIN"
    " INSERT INTO p(id) VALUES (new.id + 1); UPDATE c SET p = new.id; SELECT changes(); END;"
    "INSERT INTO p(id) VALUES (4) RETURNING *; REPLACE INTO p(id, a) VALUES (5, 1); DROP TRIGGER r",
    "CREATE TRIGGER r BEFORE DELETE ON c BEGIN SELECT RAISE(IGNORE) WHERE old.p = 1;"
    " INSERT OR REPLACE INTO w VALUES (old.p, 1); END; CREATE TRIGGER s BEFORE UPDATE OF a ON p"
    " BEGIN DELETE FROM p WHERE id = old.id; END; UPDATE p SET a = 1; DELETE FROM p; DROP TABLE p",
    "CREATE TRIGGER r AFTER UPDATE ON p BEGIN SELECT RAISE(FAIL, 'a' || new.a) WHERE old.a = 2; END;"
    "UPDATE OR IGNORE p SET a = a + 1; UPDATE p SET id = -id",
    "ALTER TABLE p RENAME TO q; ALTER TABLE q RENAME a TO \"x y\"; ALTER TABLE q ADD z INT DEFAULT 5;"
    "UPDATE q SET z = 6 WHERE id = 1; ALTER TABLE q DROP b; ALTER TABLE w DROP COLUMN v",
    "CREATE VIEW v AS SELECT p.*, c.p FROM p JOIN c; CREATE TRIGGER r AFTER UPDATE OF a ON p BEGIN"
    " UPDATE c SET p = new.a; END; ALTER TABLE p RENAME id TO n; ALTER TABLE p RENAME a TO b2;"
    "ALTER TABLE c RENAME TO d; SELECT * FROM v; ALTER TABLE d DROP p",
    "ALTER TABLE p ADD CONSTRAINT k CHECK (id > 0); ALTER TABLE p ALTER a SET NOT NULL;"
    "ALTER TABLE p DROP CONSTRAINT k; ALTER TABLE p ALTER a DROP NOT NULL; INSERT INTO p DEFAULT VALUES",
]):
    seed("script", f"new-{number}", b"\0\0\0" + script.encode())
    seed("script", f"made-{number}", b"\1\0\0" + script.encode())
    seed("script", f"hurt-{number}", bytes([2, number * 5, number * 31 % 256]) + script.encode())
