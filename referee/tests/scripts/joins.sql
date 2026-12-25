-- One statement a line. Those that are no queries make the database. SQLite answers all.
-- Several tables.
CREATE TABLE x(a INT, b TEXT)
INSERT INTO x VALUES (1, 'one'), (2, 'two'), (2, 'zwei'), (NULL, 'null'), (4, NULL)
CREATE TABLE y(a INT, c)
INSERT INTO y VALUES (2, 20), (3, 30), (NULL, 0), (4, NULL)
CREATE INDEX ya ON y(a)
CREATE TABLE none(a INT, d)
CREATE TABLE tree(id INTEGER PRIMARY KEY, up INT)
INSERT INTO tree VALUES (1, NULL), (2, 1), (3, 1), (4, 2), (5, 4), (6, 6)
CREATE VIEW both AS SELECT x.a, b, c FROM x JOIN y USING (a)
SELECT * FROM x, y
SELECT * FROM x JOIN y ON x.a = y.a
SELECT * FROM x LEFT JOIN y ON x.a = y.a
SELECT * FROM x RIGHT JOIN y ON x.a = y.a
SELECT * FROM x FULL JOIN y ON x.a = y.a
SELECT * FROM x NATURAL FULL JOIN y
SELECT a, x.a, y.a FROM x FULL JOIN y USING (a) FULL JOIN none USING (a)
-- A condition in ON is not one in WHERE.
SELECT * FROM x LEFT JOIN y ON x.a = y.a AND x.b = 'two'
SELECT * FROM x LEFT JOIN y ON x.a = y.a WHERE x.b = 'two'
SELECT * FROM x LEFT JOIN y ON x.a = y.a AND y.c IS NULL
SELECT * FROM x LEFT JOIN y ON x.a = y.a WHERE y.c IS NULL
SELECT * FROM x RIGHT JOIN y ON x.a = y.a AND x.b = 'two' WHERE y.a > 1
SELECT * FROM x FULL JOIN y ON x.a = y.a AND x.b = 'two' WHERE x.b IS NOT 'one'
SELECT * FROM x LEFT JOIN y ON 0
SELECT * FROM x FULL JOIN none ON 1
SELECT * FROM none FULL JOIN y ON 1
SELECT * FROM none LEFT JOIN (x JOIN y ON x.a = y.a) ON 1
SELECT * FROM x LEFT JOIN (y JOIN none) ON 1
SELECT * FROM none RIGHT JOIN (x LEFT JOIN y ON x.a = y.a) ON x.a = none.a
SELECT * FROM x LEFT JOIN y ON x.a = y.a RIGHT JOIN tree ON tree.id = y.a
SELECT * FROM (x FULL JOIN y ON x.a = y.a) FULL JOIN (tree FULL JOIN none ON 0) ON tree.id = x.a
SELECT count(*), count(x.a), count(y.a), sum(c) FROM x FULL JOIN y ON x.a = y.a
SELECT x.a, count(c), group_concat(b) FROM x LEFT JOIN y ON x.a = y.a GROUP BY x.a
SELECT x.rowid, y.rowid FROM x LEFT JOIN (SELECT 1) LEFT JOIN y ON y.a = x.a + 100
-- Subqueries, and NULL among what they find.
SELECT a IN (SELECT a FROM y), a NOT IN (SELECT a FROM y), a IN (SELECT a FROM y WHERE a > 1), a NOT IN (SELECT a FROM none) FROM x
SELECT (a, 20) IN (SELECT a, c FROM y), (a, 5) IN (SELECT a, c FROM y), (a, NULL) NOT IN (SELECT a, c FROM y) FROM x
SELECT a = '2', a IN (SELECT '2'), '2' IN (SELECT a FROM x), 2 IN (SELECT '2'), (SELECT a FROM x WHERE b = 'two') = '2' FROM x
SELECT b IN (SELECT 'TWO' COLLATE nocase), b COLLATE nocase IN (SELECT 'TWO') FROM x
SELECT * FROM x WHERE a IN (SELECT a FROM y WHERE c > 10)
SELECT * FROM y WHERE a IN (SELECT a FROM x)
SELECT * FROM y WHERE a IN (SELECT a || '' FROM x)
SELECT (SELECT c FROM y WHERE y.a = x.a), (SELECT 1 WHERE 0), (SELECT a FROM y ORDER BY a DESC) FROM x
SELECT * FROM x WHERE EXISTS (SELECT 1 FROM y WHERE y.a = x.a) AND NOT EXISTS (SELECT 1 FROM none)
SELECT (SELECT count(*) FROM y WHERE y.a > (SELECT min(a) FROM x AS z WHERE z.a >= x.a)) FROM x
SELECT (SELECT sum(x.a) FROM none), (SELECT group_concat(x.a) FROM y WHERE y.a = 3) FROM x
SELECT a, (SELECT count(*) FROM (SELECT DISTINCT y.a FROM y WHERE y.a <= x.a)) FROM x ORDER BY (SELECT c FROM y WHERE y.a = x.a), b
SELECT a, count(*) FROM x GROUP BY a HAVING count(*) > (SELECT count(*) FROM none) ORDER BY (SELECT max(c) FROM y WHERE y.a = x.a), a
-- Rows as values.
SELECT (1, 2) = (1, 2), (1, 2) < (1, 3), (1, NULL) = (2, NULL), (1, NULL) = (1, 2), (1, NULL) < (2, 0), (1, 2) >= (1, 2), (NULL, 1) IS (NULL, 1), (NULL, 1) IS NOT (NULL, 2)
SELECT (1, 2) <> (1, NULL), (1, 2) <> (2, NULL), (NULL, 1) < (2, 3), (1, 'b') > (1, 'a'), (1, 2) BETWEEN (1, 1) AND (1, 3), (2, 0) NOT BETWEEN (1, 5) AND (2, NULL)
SELECT CASE (1, 2) WHEN (1, 3) THEN 'a' WHEN (1, 2) THEN 'b' END, (1, 2) = (SELECT 1, 2), (SELECT 1, 2 WHERE 0) IS (NULL, NULL)
SELECT * FROM x WHERE (a, b) > (2, 'two')
SELECT * FROM x WHERE (a, b) = (SELECT a, b FROM x WHERE b = 'zwei')
-- Several queries as one.
SELECT a FROM x UNION SELECT a FROM y
SELECT a FROM x UNION ALL SELECT a FROM y
SELECT a FROM x INTERSECT SELECT a FROM y
SELECT a FROM x EXCEPT SELECT a FROM y
SELECT a FROM x UNION ALL SELECT a FROM y EXCEPT SELECT 2 UNION ALL SELECT 2 ORDER BY 1 DESC
SELECT a FROM x EXCEPT SELECT 1 UNION SELECT a FROM y INTERSECT SELECT id FROM tree ORDER BY 1
SELECT a FROM x UNION SELECT a FROM y ORDER BY a DESC LIMIT 2 OFFSET 1
SELECT NULL UNION SELECT NULL UNION SELECT '1' UNION SELECT 1
SELECT 'a' COLLATE nocase UNION ALL SELECT 'B' UNION ALL SELECT 'c' ORDER BY 1
VALUES (1, 2), (1, 2), (3, 4) INTERSECT VALUES (1, 2)
-- Views and common table expressions.
SELECT * FROM both
SELECT b FROM both WHERE a = 2 ORDER BY c, b DESC
SELECT * FROM both AS one JOIN both AS two USING (a)
WITH w(k) AS (SELECT a FROM x WHERE a > 1) SELECT * FROM w JOIN w AS v USING (k)
WITH w AS MATERIALIZED (SELECT a, count(*) AS n FROM x GROUP BY a), v AS (SELECT * FROM w WHERE n > 1) SELECT * FROM v, w
SELECT (WITH w AS (SELECT x.a AS k) SELECT k + 1 FROM w) FROM x
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5) SELECT * FROM n
WITH n(i) AS (SELECT 1 UNION SELECT i % 4 + 1 FROM n) SELECT * FROM n
WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 4 OFFSET 1) SELECT i, (SELECT count(*) FROM n AS m WHERE m.i <= n.i) FROM n
WITH down(id, deep) AS (SELECT id, 0 FROM tree WHERE up IS NULL UNION ALL SELECT tree.id, deep + 1 FROM down JOIN tree ON up = down.id) SELECT * FROM down
WITH down(id, deep) AS (SELECT 1, 0 UNION ALL SELECT tree.id, deep + 1 FROM tree JOIN down ON up = down.id ORDER BY 2 DESC, 1) SELECT substr FROM (SELECT id AS substr FROM down)
WITH up(id) AS (SELECT 5 UNION SELECT up FROM tree JOIN up USING (id)) SELECT * FROM up
SELECT id, (WITH RECURSIVE above(k) AS (SELECT tree.up UNION ALL SELECT t.up FROM tree AS t JOIN above ON t.id = k WHERE k <> 6) SELECT count(k) FROM above) FROM tree WHERE id < 6
WITH two(a, b) AS (VALUES (1, 2)), f(p, q) AS (SELECT 0, 1 UNION ALL SELECT q, p + q FROM f, two WHERE q < 50) SELECT max(q), count(*) FROM f
-- Nothing is left from the row before, also if not all was used.
SELECT id, 5 IN (SELECT t.id FROM tree AS t WHERE t.id > tree.id) FROM tree
SELECT id, (5, 4) IN (SELECT t.id, t.up FROM tree AS t WHERE t.id > tree.id) FROM tree
SELECT id, (SELECT t.id FROM tree AS t WHERE t.id > tree.id * 3 - 2 GROUP BY t.id LIMIT 1) FROM tree
SELECT id, EXISTS (SELECT t.id FROM tree AS t WHERE t.id > tree.id * 2 GROUP BY t.id) FROM tree
SELECT id, EXISTS (SELECT t.id FROM tree AS t WHERE t.id > tree.id * 2 UNION SELECT 1 WHERE 0) FROM tree
SELECT id, EXISTS (SELECT t.id FROM tree AS t WHERE t.id > tree.id * 2 INTERSECT SELECT id FROM tree) FROM tree
SELECT id, (SELECT count(*) FROM (SELECT DISTINCT 1 FROM tree AS t WHERE t.id > tree.id)) FROM tree
SELECT id, (SELECT group_concat(z.k) FROM x LEFT JOIN (SELECT t.id AS k FROM tree AS t WHERE t.up = tree.id) AS z ON z.k > x.a) FROM tree
SELECT id, (SELECT count(*) FROM (SELECT 1 AS k) FULL JOIN (SELECT t.id FROM tree AS t WHERE t.up = tree.id) AS z ON z.id = 2) FROM tree
-- Of equal values, `UNION` shows the last, and `INTERSECT` and `EXCEPT` the first.
SELECT 1 UNION SELECT 1.0
SELECT * FROM (SELECT 1.0 UNION SELECT 1)
SELECT 0.0 INTERSECT SELECT 0
SELECT 1.0 EXCEPT SELECT 2 UNION SELECT 1
SELECT 0 UNION ALL SELECT 0.0 EXCEPT SELECT 1
VALUES (0.0), (0), (1) EXCEPT SELECT 1
SELECT 0.0 UNION SELECT 0 EXCEPT SELECT 1
SELECT 0 EXCEPT SELECT 1 UNION ALL SELECT 0.0 EXCEPT SELECT 2
SELECT 'a' COLLATE nocase INTERSECT SELECT 'A' INTERSECT SELECT 'a'
