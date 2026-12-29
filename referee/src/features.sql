## Tables

# `CREATE TABLE`, defaults, `CHECK`, `UNIQUE`
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT NOT NULL UNIQUE, c DEFAULT 7 CHECK (c > 0));
INSERT INTO t(b) VALUES ('x');
/* fails */ INSERT INTO t(b) VALUES ('x');
/* fails */ INSERT INTO t(b, c) VALUES ('y', 0);
SELECT * FROM t;

# `CREATE TABLE … AS SELECT`
CREATE TABLE t AS SELECT 1 AS a, 'x' AS b;
SELECT * FROM t;

# `AUTOINCREMENT`
CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b);
INSERT INTO t(b) VALUES (1), (2);
DELETE FROM t;
INSERT INTO t(b) VALUES (3);
SELECT * FROM t;

# `STRICT` tables
CREATE TABLE t(a INT, b ANY) STRICT;
INSERT INTO t VALUES (1, 'x');
/* fails */ INSERT INTO t VALUES ('x', 1);
SELECT * FROM t;

# `WITHOUT ROWID` tables
CREATE TABLE t(a TEXT, b INT, c, PRIMARY KEY (b, a)) WITHOUT ROWID;
INSERT INTO t VALUES ('x', 2, 1), ('y', 1, 2);
UPDATE t SET c = 9 WHERE b = 2;
DELETE FROM t WHERE b = 1;
SELECT * FROM t;

# Temporary tables
CREATE TEMP TABLE t(a);
INSERT INTO t VALUES (1);
SELECT * FROM t;

# Generated columns
CREATE TABLE t(a, b AS (a * 2), c AS (a + 1) STORED);
INSERT INTO t VALUES (4);
SELECT * FROM t;

# Foreign keys with actions
PRAGMA foreign_keys = ON;
CREATE TABLE p(a INTEGER PRIMARY KEY);
CREATE TABLE c(a REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL);
INSERT INTO p VALUES (1), (2);
INSERT INTO c VALUES (1), (2);
/* fails */ INSERT INTO c VALUES (3);
DELETE FROM p WHERE a = 1;
UPDATE p SET a = 5;
SELECT * FROM c;

# Deferred foreign keys
PRAGMA foreign_keys = ON;
CREATE TABLE p(a INTEGER PRIMARY KEY);
CREATE TABLE c(a REFERENCES p DEFERRABLE INITIALLY DEFERRED);
BEGIN;
INSERT INTO c VALUES (1);
/* fails */ COMMIT;
INSERT INTO p VALUES (1);
COMMIT;
SELECT * FROM c;

# `ALTER TABLE`: rename, add and drop columns
CREATE TABLE t(a, b);
INSERT INTO t VALUES (1, 2);
ALTER TABLE t RENAME TO u;
ALTER TABLE u RENAME COLUMN a TO x;
ALTER TABLE u ADD COLUMN c DEFAULT 3;
ALTER TABLE u DROP COLUMN b;
SELECT x, c FROM u;

# Views
CREATE TABLE t(a);
INSERT INTO t VALUES (1), (2);
CREATE VIEW v(x) AS SELECT a + 1 FROM t;
CREATE VIEW IF NOT EXISTS v(x) AS SELECT 1;
SELECT * FROM v;
DROP VIEW v;

# Indexes: unique, partial, on expressions
CREATE TABLE t(a, b);
INSERT INTO t VALUES (1, 'x'), (2, 'X');
CREATE INDEX i ON t(b COLLATE NOCASE, a DESC);
CREATE UNIQUE INDEX j ON t(a) WHERE b = 'x';
CREATE INDEX k ON t(a || b);
INSERT INTO t VALUES (2, 'z');
/* fails */ INSERT INTO t VALUES (1, 'x');
SELECT a FROM t INDEXED BY i WHERE b = 'x' COLLATE NOCASE ORDER BY a;

# Triggers
CREATE TABLE t(a);
CREATE TABLE log(what);
CREATE TRIGGER r AFTER INSERT ON t WHEN new.a > 1 BEGIN INSERT INTO log VALUES (new.a); END;
INSERT INTO t VALUES (1), (2);
SELECT * FROM log;

# Triggers on views (`INSTEAD OF`)
CREATE TABLE t(a);
CREATE VIEW v AS SELECT a FROM t;
CREATE TRIGGER r INSTEAD OF INSERT ON v BEGIN INSERT INTO t VALUES (new.a * 2); END;
INSERT INTO v VALUES (4);
SELECT * FROM t;

## Writing

# `INSERT`, `UPDATE`, `DELETE`
CREATE TABLE t(a, b);
INSERT INTO t VALUES (1, 1), (2, 2), (3, 3);
UPDATE t SET (a, b) = (b + 1, a) WHERE a > 1;
DELETE FROM t WHERE b = 2;
SELECT * FROM t;

# `OR REPLACE`, `OR IGNORE`, `OR FAIL`
CREATE TABLE t(a UNIQUE, b);
INSERT INTO t VALUES (1, 1), (2, 2);
INSERT OR REPLACE INTO t VALUES (1, 9);
INSERT OR IGNORE INTO t VALUES (2, 9), (3, 3);
/* fails */ INSERT OR FAIL INTO t VALUES (4, 4), (1, 1), (5, 5);
SELECT * FROM t ORDER BY a;

# Upsert (`ON CONFLICT … DO UPDATE`)
CREATE TABLE t(a PRIMARY KEY, b);
INSERT INTO t VALUES (1, 1);
INSERT INTO t VALUES (1, 5), (2, 6) ON CONFLICT (a) DO UPDATE SET b = b + excluded.b;
SELECT * FROM t ORDER BY a;

# `RETURNING`
CREATE TABLE t(a INTEGER PRIMARY KEY, b);
INSERT INTO t(b) VALUES ('x') RETURNING a, b || '!';
UPDATE t SET b = 'y' RETURNING *;
DELETE FROM t RETURNING a;

# `UPDATE … FROM`
CREATE TABLE t(a, b);
CREATE TABLE u(a, b);
INSERT INTO t VALUES (1, 0), (2, 0);
INSERT INTO u VALUES (1, 5);
UPDATE t SET b = u.b FROM u WHERE u.a = t.a;
SELECT * FROM t;

# Savepoints
CREATE TABLE t(a);
SAVEPOINT x;
INSERT INTO t VALUES (1);
SAVEPOINT y;
INSERT INTO t VALUES (2);
ROLLBACK TO y;
RELEASE x;
SELECT * FROM t;

## Queries

# Joins: inner, left, right, full
CREATE TABLE t(a, b);
CREATE TABLE u(a, c);
INSERT INTO t VALUES (1, 'x'), (2, 'y');
INSERT INTO u VALUES (2, 'p'), (3, 'q');
SELECT a, b, c FROM t JOIN u USING (a);
SELECT t.b, u.c FROM t LEFT JOIN u ON t.a = u.a ORDER BY 1;
SELECT t.b, u.c FROM t RIGHT JOIN u ON t.a = u.a ORDER BY 2;
SELECT t.b, u.c FROM t FULL JOIN u ON t.a = u.a ORDER BY 1, 2;

# `FULL JOIN … USING`
CREATE TABLE t(a, b);
CREATE TABLE u(a, c);
INSERT INTO t VALUES (1, 'x'), (2, 'y');
INSERT INTO u VALUES (2, 'p'), (3, 'q');
SELECT a, b, c FROM t FULL JOIN u USING (a) ORDER BY a;

# `WHERE` after `FULL JOIN`
CREATE TABLE t(a, b);
CREATE TABLE u(a);
INSERT INTO u VALUES (1);
SELECT u.a FROM t FULL JOIN u ON t.a = u.a WHERE u.a = t.b;

# Grouping, `HAVING`, `FILTER`
CREATE TABLE t(a, b);
INSERT INTO t VALUES (1, 1), (1, 2), (2, 3);
SELECT a, count(*), sum(b) FILTER (WHERE b > 1), total(b) FROM t GROUP BY a HAVING count(*) > 1;

# `DISTINCT` beside an aggregate
SELECT DISTINCT count(*);

# `UNION`, `INTERSECT`, `EXCEPT`
SELECT 1 UNION SELECT 2 UNION SELECT 1 ORDER BY 1;
SELECT 1 INTERSECT SELECT 1.0;
VALUES (1), (2) EXCEPT SELECT 1;

# Subqueries, `EXISTS`, `IN`
CREATE TABLE t(a);
INSERT INTO t VALUES (1), (2), (3);
SELECT a, (SELECT count(*) FROM t AS u WHERE u.a < t.a) FROM t;
SELECT a FROM t WHERE EXISTS (SELECT 1 FROM t AS u WHERE u.a = t.a + 1) AND a IN (SELECT 2 UNION SELECT 1);

# Row values
CREATE TABLE t(a, b);
INSERT INTO t VALUES (1, 2), (2, 1);
SELECT * FROM t WHERE (a, b) > (1, 2);
SELECT (1, 2) = (SELECT a, b FROM t LIMIT 1);

# Common table expressions
WITH t(a) AS (SELECT 1), u AS MATERIALIZED (SELECT a + 1 AS b FROM t) SELECT * FROM t, u;

# Recursive queries
WITH RECURSIVE t(a) AS (SELECT 1 UNION ALL SELECT a + 1 FROM t WHERE a < 5) SELECT group_concat(a) FROM t;

# Window functions
CREATE TABLE t(a, b);
INSERT INTO t VALUES (1, 5), (1, 6), (2, 7);
SELECT a, row_number() OVER w, sum(b) OVER w, rank() OVER (ORDER BY a) FROM t WINDOW w AS (PARTITION BY a ORDER BY b);

# Window functions: `lag`, `lead`, `ntile` and frames
CREATE TABLE t(a);
INSERT INTO t VALUES (1), (2), (3);
SELECT lag(a) OVER (ORDER BY a), lead(a, 1, 0) OVER (ORDER BY a), ntile(2) OVER (ORDER BY a) FROM t;
SELECT sum(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t;

# An unknown collation is an error
CREATE TABLE t(a);
INSERT INTO t VALUES (1), (2);
/* fails */ SELECT a FROM t ORDER BY a COLLATE nosuch;

# Text that is not UTF-8 is kept
CREATE TABLE t(a);
INSERT INTO t VALUES (CAST(x'96' AS TEXT));
SELECT CAST(a AS BLOB) FROM t;

## Functions

# Text: `length`, `substr`, `replace`, `trim`, `instr`, `upper`
SELECT length('añb'), substr('hello', -3, 2), replace('aXa', 'a', 'b'), trim('  x '), instr('abc', 'c'), upper('aé');

# Numbers: `abs`, `round`, `sign`, `min`, `max`
SELECT abs(-5), round(2.567, 2), sign(-2.5), min(3, 1, 2), max('a', 1);

# `coalesce`, `nullif`, `iif`, `typeof`, `quote`, `hex`
SELECT coalesce(NULL, 2), nullif(1, 1), iif(0, 'a', 'b'), typeof(1.0), quote('it''s'), hex('ab');

# `printf` and `format`
SELECT printf('%05d|%-5s|%.2f|%x', 42, 'ab', 3.14159, 255), format('%,d', 1234567);

# `LIKE … ESCAPE` and `GLOB`
SELECT 'a_c' LIKE 'A\_C' ESCAPE '\', 'abc' GLOB 'a[a-c]*';

# Date and time
SELECT date('2024-01-31', '+1 month'), time('12:00', '-1 hour'), datetime(0, 'unixepoch'), strftime('%Y week %W', '2024-03-05');
SELECT julianday('2000-01-01'), unixepoch('2024-01-01', 'start of year', 'weekday 0'), timediff('2024-02-01', '2024-01-01');

# Maths
SELECT sqrt(16), pow(2, 10), ln(1), floor(2.7), mod(7, 3), pi() > 3;

# JSON
SELECT json_extract('{"a": [1, 2]}', '$.a[1]'), '{"a": 5}' ->> 'a', json_array(1, 'x'), json_set('{}', '$.b', 2), json_patch('{"a":1}', '{"a":null}'), json(jsonb('[1]'));
SELECT json_group_array(a), json_group_object(a, 1) FROM (SELECT 1 AS a);
SELECT key, value FROM json_each('[10, 20]');

# Aggregates with an order (`group_concat(x ORDER BY y)`)
CREATE TABLE t(a, b);
INSERT INTO t VALUES ('x', 2), ('y', 1);
SELECT group_concat(a, '-' ORDER BY b) FROM t;

## Upkeep and introspection

# `PRAGMA table_info`, `index_list`, `index_info`
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT NOT NULL DEFAULT 'x' UNIQUE);
PRAGMA table_info(t);
PRAGMA index_list(t);
PRAGMA index_info(sqlite_autoindex_t_1);

# `PRAGMA foreign_key_list`
CREATE TABLE t(a INTEGER PRIMARY KEY, c REFERENCES t(a));
PRAGMA foreign_key_list(t);

# Pragmas as tables (`pragma_table_info`)
CREATE TABLE t(a, b);
SELECT name FROM pragma_table_info('t');

# `PRAGMA user_version`
PRAGMA user_version = 5;
PRAGMA user_version;

# `PRAGMA integrity_check`
CREATE TABLE t(a UNIQUE);
PRAGMA integrity_check;

# `PRAGMA foreign_key_check`
PRAGMA foreign_keys = OFF;
CREATE TABLE p(a INTEGER PRIMARY KEY);
CREATE TABLE c(a REFERENCES p);
INSERT INTO c VALUES (1);
PRAGMA foreign_key_check;

# `ANALYZE`
CREATE TABLE t(a);
CREATE INDEX i ON t(a);
INSERT INTO t VALUES (1), (1);
ANALYZE;
SELECT tbl, idx, stat FROM sqlite_stat1;

# `VACUUM`
CREATE TABLE t(a);
INSERT INTO t VALUES (1);
VACUUM;
SELECT * FROM t;

# `REINDEX`
CREATE TABLE t(a UNIQUE);
REINDEX t;

# `ATTACH`
ATTACH ':memory:' AS other;
CREATE TABLE other.t(a);
INSERT INTO other.t VALUES (1);
SELECT * FROM other.t;
