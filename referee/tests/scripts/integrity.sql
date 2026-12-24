CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE, c TEXT);
CREATE INDEX i ON t(c COLLATE NOCASE DESC, b);
INSERT INTO t VALUES (1, 1, 'a'), (2, NULL, 'A'), (9, NULL, NULL)

CREATE TABLE t(a, b TEXT);
INSERT INTO t VALUES (1, 'x'), (NULL, 'y'), (3, NULL);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a NOT NULL, b TEXT NOT NULL CHECK (b <> ''y''))' WHERE name = 't'

CREATE TABLE t(a, b, c, d, e);
INSERT INTO t VALUES ('1', 1, 'x', x'00', 2.5), (1, '1', 5, 'y', '0'), (1.5, 2.5, '7', NULL, NULL);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a INT, b TEXT, c REAL, d BLOB, e ANY) STRICT' WHERE name = 't'

CREATE TABLE t(a, b, c, d);
INSERT INTO t VALUES ('1', 1, '1e3', 5), ('x', '1', ' 7 ', '5'), (x'31', 2.5, '1x', NULL);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a INT, b TEXT, c NUMERIC, d BLOB)' WHERE name = 't'

CREATE TABLE t(a);
INSERT INTO t VALUES (1), (2);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b NOT NULL, c TEXT DEFAULT 5 NOT NULL, d INT DEFAULT ''x'')' WHERE name = 't'

CREATE TABLE t(a, b);
CREATE INDEX i ON t(a);
CREATE UNIQUE INDEX u ON t(b);
INSERT INTO t VALUES (1, 1), (2, 2), (3, NULL);
CREATE TABLE kept AS SELECT * FROM sqlite_schema WHERE type = 'index';
DELETE FROM sqlite_schema WHERE type = 'index'
--
DELETE FROM t WHERE a = 1;
UPDATE t SET b = 7 WHERE a = 3;
INSERT INTO t VALUES (2, 2), (5, 5);
INSERT INTO sqlite_schema SELECT * FROM kept

CREATE TABLE t(a, b, c);
CREATE INDEX i ON t(a) WHERE b > 1;
CREATE INDEX j ON t(lower(c), a + 1);
INSERT INTO t VALUES (1, 1, 'X'), (2, 2, 'Y'), (3, 3, 'z');
UPDATE sqlite_schema SET sql = 'CREATE INDEX i ON t(a) WHERE b > 2' WHERE name = 'i';
UPDATE sqlite_schema SET sql = 'CREATE INDEX j ON t(upper(c), a + 1)' WHERE name = 'j'

CREATE TABLE t(a TEXT, b);
CREATE INDEX i ON t(a COLLATE NOCASE);
INSERT INTO t VALUES ('x', 1), ('Y', 2), ('z ', 3);
CREATE TABLE kept AS SELECT * FROM sqlite_schema WHERE name = 'i';
DELETE FROM sqlite_schema WHERE name = 'i'
--
UPDATE t SET a = 'X' WHERE b = 1;
INSERT INTO sqlite_schema SELECT * FROM kept

CREATE TABLE t(a, b);
CREATE INDEX i ON t(a);
INSERT INTO t VALUES (1, 1), (1, 2), (NULL, 3), (NULL, 4), ('a', 5), ('A', 6);
UPDATE sqlite_schema SET sql = 'CREATE UNIQUE INDEX i ON t(a)' WHERE name = 'i'

CREATE TABLE t(a, b, c, PRIMARY KEY (a, b)) WITHOUT ROWID;
CREATE INDEX i ON t(c);
INSERT INTO t VALUES (1, 'a', 1), (1, 'B', 2), (2, 'x', 1);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b COLLATE NOCASE, c NOT NULL CHECK (c = 1), PRIMARY KEY (a, b)) WITHOUT ROWID' WHERE name = 't'

CREATE TABLE t(a, b, c, PRIMARY KEY (a DESC, b)) WITHOUT ROWID;
INSERT INTO t VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b, c, PRIMARY KEY (a, b)) WITHOUT ROWID' WHERE name = 't'

CREATE TABLE t(a, b INT AS (a || '1'), c TEXT AS (a) STORED);
CREATE INDEX i ON t(b, c);
INSERT INTO t(a) VALUES (1), ('x'), (NULL);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b INT AS (a || ''2'') NOT NULL, c INT AS (a) STORED)' WHERE name = 't'

CREATE TABLE p(a INTEGER PRIMARY KEY, x TEXT COLLATE NOCASE UNIQUE);
CREATE TABLE t(a, b REFERENCES p(x), c REFERENCES p, d INT, FOREIGN KEY (a) REFERENCES gone(z));
INSERT INTO p VALUES (1, 'a'), (2, '5');
INSERT INTO t VALUES (NULL, 'A', 1, 1), (7, 5, '2', 2), (NULL, 'b', 'x', 3), (NULL, NULL, NULL, 4)

CREATE TABLE p(a, b, UNIQUE (b, a));
CREATE TABLE t(x, y, z, PRIMARY KEY (z), FOREIGN KEY (x, y) REFERENCES p(a, b)) WITHOUT ROWID;
INSERT INTO p VALUES (1, 2);
INSERT INTO t VALUES (1, 2, 1), (2, 1, 2), (NULL, 9, 3), (9, NULL, 4)

CREATE TABLE p(a);
CREATE TABLE t(x REFERENCES p(a));
INSERT INTO t VALUES (1)

CREATE TABLE t(a, b);
CREATE VIEW v AS SELECT a FROM t;
CREATE TRIGGER r AFTER INSERT ON t BEGIN DELETE FROM t WHERE a = 5; END;
INSERT INTO t VALUES (1, 1);
CREATE TABLE s(a INTEGER PRIMARY KEY AUTOINCREMENT, b);
INSERT INTO s(b) VALUES (1);
CREATE INDEX i ON t(a);
ANALYZE

CREATE TABLE t(a, b, PRIMARY KEY (a COLLATE NOCASE)) WITHOUT ROWID;
CREATE INDEX i ON t(b);
INSERT INTO t VALUES ('x', 1), ('y', 2);
CREATE TABLE kept AS SELECT * FROM sqlite_schema WHERE name = 'i';
DELETE FROM sqlite_schema WHERE name = 'i'
--
UPDATE t SET a = 'X' WHERE b = 1;
INSERT INTO sqlite_schema SELECT * FROM kept

CREATE TABLE t(a, b, c, PRIMARY KEY (a, c)) WITHOUT ROWID;
CREATE INDEX i ON t(b);
INSERT INTO t VALUES (1, 1, 1), (1, 1, 2);
UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b, c, PRIMARY KEY (a)) WITHOUT ROWID' WHERE name = 't'
