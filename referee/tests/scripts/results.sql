-- One statement a line. Those that are no queries make the database.
CREATE TABLE t(a INT, b TEXT COLLATE nocase, c, r REAL)
INSERT INTO t VALUES (1, 'abc', 'ABC', 5), (2, 'x ', x'78', 0.1), (NULL, NULL, NULL, NULL), ('1x', '10', 10, '1e3')
CREATE TABLE late(a)
INSERT INTO late VALUES (1)
ALTER TABLE late ADD COLUMN big TEXT DEFAULT 9223372036854775808
ALTER TABLE late ADD COLUMN less TEXT DEFAULT -9_223_372_036_854_775_809
ALTER TABLE late ADD COLUMN real TEXT DEFAULT 1e3
ALTER TABLE late ADD COLUMN plain DEFAULT 1e3
ALTER TABLE late ADD COLUMN number INT DEFAULT ' 12 '
ALTER TABLE late ADD COLUMN zero DEFAULT -0.0
ALTER TABLE late ADD COLUMN word DEFAULT abc
ALTER TABLE late ADD COLUMN truth DEFAULT TRUE
ALTER TABLE late ADD COLUMN lie DEFAULT (false)
ALTER TABLE late ADD COLUMN quoted DEFAULT 'true'
INSERT INTO late(a) VALUES (2)
CREATE TABLE g(a, d AS (a || 1), e AS (d || d), f REAL AS (a), s INT AS (a || '0') STORED)
INSERT INTO g(a) VALUES (1), ('x'), (NULL)
CREATE TABLE k(a, b, c, PRIMARY KEY (c, b DESC, c)) WITHOUT ROWID
INSERT INTO k VALUES (1, 2, 3), (4, 5, 3), (7, 8, 1)
SELECT * FROM t NOT INDEXED
SELECT * FROM late
SELECT * FROM g
SELECT * FROM k
SELECT rowid, r / 2, r || '' FROM t
-- A column without a collation has one all the same.
SELECT a, c = b, b = c, 'ABC' = b, c = 'abc' COLLATE nocase FROM t
SELECT b BETWEEN 'ABC' AND 'ABD', 'ABC' BETWEEN b AND c, a BETWEEN 1 AND b FROM t
-- Affinities change what is compared, and only that.
SELECT a = '1', a IS '1', c = 10, c = '10', b = 10, r = '1000', '10' = 10, typeof(a) FROM t
SELECT CASE a WHEN '1' THEN 'one' WHEN 1 THEN 'two' ELSE typeof(a) END FROM t
SELECT a IN ('1', 2), a NOT IN (3, NULL), b IN ('ABC', 10), c IN ('abc'), a IN () FROM t
SELECT a IN (a), NULL IN (1), NULL IN (), 1 IN (NULL, 1), 1 IN (NULL, 2), 1 NOT IN (2, NULL)
SELECT NULL AND 0, NULL AND 1, NULL OR 1, NULL OR 0, NOT NULL, 'x' OR 0, '1x' AND 2, 0.4 OR 0
SELECT NULL IS NULL, 1 IS NULL, NULL IS NOT 1, NULL = NULL, 1 IS TRUE, 2 IS TRUE, NULL IS NOT FALSE
SELECT 7 / 2, -7 / 2, 7 % -3, -7 % 3, 7.5 / 2, 7.5 % 2, 1 / 0, 1 % 0, 1.0 / 0, '7' / '2', '7.0' / 2
SELECT 9223372036854775807 + 1, -9223372036854775808 - 1, 9223372036854775807 * 2, - -9223372036854775808
SELECT -9223372036854775808 / -1, -9223372036854775808 % -1, 9e999 - 9e999, 9e999 * 0, -9e999
SELECT 1 << 63, 1 << 64, 1 << -1, -1 >> 70, -1 >> 1, 1 >> -2, 5 & '3x', 5 | 2.9, ~5, ~'x', 1 << -9223372036854775808
SELECT 1 || 2, 1.0 || '', 1e100 || '', x'61' || 'b', NULL || 1, typeof(x'61' || x'62'), 9e999 || ''
SELECT 1e15 || '', 1e16 || '', 1e17 || '', 1e-4 || '', 1e-5 || '', 0.1 + 0.2 || '', 1504391922655377.1271 || '', 130658835204.5678 || ''
SELECT '-0' / 2.5, '-0' * 1, '-0' * 1.0, x'2d30' * 1.0, '9223372036854775807' + 1, '9007199254740993' * 1.0
SELECT -(+0.0), - + + 0.0, + - 0.0, typeof(-(+9223372036854775808)), - - 0.0
SELECT -0.0, - 0.0, 0.0 || '', -0.0 || '', 0 - 0.0
SELECT CAST('12abc' AS INT), CAST('1e3' AS INT), CAST('1e3' AS NUMERIC), CAST('1.0' AS NUMERIC), CAST('abc' AS REAL)
SELECT CAST(9e999 AS INT), CAST(-9e999 AS INT), CAST(1.9 AS INT), CAST('9223372036854775808' AS INT), CAST(9223372036854775807.0 AS INT)
-- From 2^51 on, a real stays one.
SELECT CAST(2251799813685247.0 AS NUMERIC), CAST('2251799813685247.0' AS NUMERIC), CAST(2251799813685248.0 AS NUMERIC), CAST('2251799813685248.0' AS NUMERIC), CAST(4503599627370497.0 AS NUMERIC), CAST('4503599627370497.0' AS NUMERIC), CAST(-2251799813685248.0 AS NUMERIC), CAST('-2251799813685248.0' AS NUMERIC), CAST(-2251799813685249.0 AS NUMERIC), CAST('-2251799813685249.0' AS NUMERIC)
SELECT CAST(x'3132' AS INT), CAST(12 AS BLOB), CAST(1.5 AS TEXT), CAST(NULL AS TEXT), CAST('9223372036854775808' AS NUMERIC), CAST('' AS NUMERIC)
SELECT 'inf' + 0, '-Inf' + 1, 'infinity' + 1, 'nan' + 1, '0x10' + 0, ' 1 ' + 1, '1e' + 1, '.5' + 0, '5.' + 0, '.' + 0
SELECT 12345678901234567890.5, 0.1234567890123456789012, 9007199254740993.0001, 1e400, 1e-400, 123456789012345678901234567890
SELECT 'abc' LIKE 'A%', 'a%c' LIKE 'a\%c' ESCAPE '\', 'é' LIKE 'É', 'x' LIKE '_', '' LIKE '%', NULL LIKE 'a', 10 LIKE '1%'
SELECT 'a_b' LIKE 'a__b' ESCAPE '_', '%x' LIKE '%%x' ESCAPE '%', 'abc' LIKE 'ab\' ESCAPE '\', 'a' LIKE 'a' ESCAPE NULL
SELECT 'abc' GLOB 'a*', 'abc' GLOB 'A*', 'a]c' GLOB 'a[]]c', 'b' GLOB '[^a-c]', '-' GLOB '[a-]', 'a[' GLOB 'a[', 'xay' GLOB '*[a-c]y'
SELECT x'c361' || 'x' LIKE '_ax', CAST(x'ff61' AS TEXT) GLOB '?a', CAST(x'610062' AS TEXT) LIKE 'a'
SELECT 'a' LIKE 'a' ESCAPE ''
SELECT 'a' LIKE 'a' ESCAPE 'ab'
SELECT nullif(1, 1.0), nullif('a', 'A' COLLATE nocase), nullif(1, '1'), nullif(NULL, 1), nullif(1, NULL)
SELECT nullif(b, 'ABC'), nullif('ABC', b), nullif(c, b) FROM t
SELECT coalesce(NULL, NULL, 3), ifnull(NULL, 2), iif(0, 1), iif(1, 2, 3), iif(0, 1, 0, 2, 5), iif(NULL, 1, 1, 7), likely(3), likelihood(4, 0.5)
SELECT CASE WHEN NULL THEN 1 END, CASE NULL WHEN NULL THEN 1 ELSE 2 END, CASE 1 WHEN 1.0 THEN 'same' END, CASE WHEN 'x' THEN 1 ELSE 0 END
SELECT 9223372036854775807 = 9223372036854775807.0, 9007199254740993 > 9007199254740992.0, 1 = 1.0, 'a' < x'61', 1 < 'a', NULL < 1
SELECT ' ' = '' COLLATE rtrim, 'a ' = 'a', 'a ' = 'a' COLLATE rtrim, 'A' < 'a', 'B' < 'a' COLLATE nocase
SELECT ?1, ?2, ?3, ?4, ?5, ?1 = '3', ?3 = 1.5, ?3 + 0
SELECT a FROM t LIMIT 1 OFFSET 1
SELECT a FROM t LIMIT -1 OFFSET 2
SELECT a FROM t LIMIT 9223372036854775807 OFFSET 9223372036854775807
SELECT a FROM t LIMIT '2'
SELECT a FROM t LIMIT 0 / -1.0
SELECT a FROM t LIMIT 1.5
SELECT a FROM t LIMIT NULL
VALUES (1, 2), (3, 4) UNION ALL SELECT a, b FROM t UNION ALL SELECT 5, 6 LIMIT 6 OFFSET 1
SELECT e, d, f, s, e || d FROM g WHERE d <> 'x1' OR d IS NULL
SELECT type, name FROM sqlite_schema WHERE name = 'g'
-- Through indexes, whose order is not always that of the comparison.
CREATE TABLE x(n INT, s TEXT, y TEXT COLLATE nocase, r REAL, z, id INTEGER PRIMARY KEY, v AS (n * 2))
INSERT INTO x VALUES (1, '1', 'a', 1, 1, 1), (2, '10', 'A', 2.5, '1', 2), (NULL, NULL, NULL, NULL, NULL, 3), ('x', '9', 'b', 'y', x'31', 4), (9007199254740993, '1.0', 'B', 9007199254740993, 1.0, 5), (1, 'a', 'a ', 0.1, 'a', -6)
CREATE INDEX xn ON x(n, s DESC)
CREATE INDEX xs ON x(s)
CREATE INDEX xy ON x(y, n)
CREATE INDEX xr ON x(r DESC)
CREATE INDEX xz ON x(z)
CREATE INDEX xv ON x(v)
CREATE TABLE w(a INT, b TEXT COLLATE nocase, c, PRIMARY KEY (b DESC, a)) WITHOUT ROWID
INSERT INTO w VALUES (1, 'a', 3), (2, 'B', 3), (1, 'b', 4), (3, 'c', NULL)
CREATE INDEX wc ON w(c, a)
SELECT id FROM x WHERE n = '1'
SELECT id FROM x WHERE n = 1 AND s < 5
SELECT id FROM x WHERE n = 1 AND s > '1'
SELECT id FROM x WHERE n > 1
SELECT id FROM x WHERE n < 'x'
SELECT id FROM x WHERE n IS NULL
SELECT id FROM x WHERE n IS ?5
SELECT id FROM x WHERE n = ?5
SELECT id FROM x WHERE n IN (1, 1.0, '1', NULL, 9007199254740992)
SELECT id FROM x WHERE n > NULL
SELECT id FROM x WHERE s = 1
SELECT id FROM x WHERE s = 1.0
SELECT id FROM x WHERE s < 5
SELECT id FROM x WHERE s = CAST('1' AS INT)
SELECT id FROM x WHERE s IN (1, '10', 1.0)
SELECT id FROM x WHERE s = 'A' COLLATE nocase
SELECT id FROM x WHERE y = 'A'
SELECT id FROM x WHERE y IN ('a', 'A', 'b') AND n IN (1, 2)
SELECT id FROM x WHERE y = 'a' COLLATE binary
SELECT id FROM x WHERE y COLLATE rtrim = 'a'
SELECT id FROM x WHERE r = 9007199254740993
SELECT id FROM x WHERE r > '2'
SELECT id FROM x WHERE r BETWEEN 0 AND 3
SELECT id FROM x WHERE r < 1
SELECT id FROM x WHERE z = 1
SELECT id FROM x WHERE z = '1'
SELECT id FROM x WHERE z = CAST('1' AS INT)
SELECT id FROM x WHERE z = CAST(1 AS TEXT)
SELECT id FROM x WHERE z > 1
SELECT id FROM x WHERE v = 2 AND id < 1
SELECT id FROM x WHERE id > -6.5 AND id < '2'
SELECT id FROM x WHERE id = 'x' OR 0
SELECT id FROM x WHERE id < 'x' AND rowid >= 4.0
SELECT id FROM x WHERE id > x''
SELECT id FROM x WHERE id > 9e999
SELECT id FROM x WHERE id >= -9223372036854775808 AND id <= 9223372036854775807
SELECT * FROM w WHERE b = 'B'
SELECT * FROM w WHERE b > 'a' AND b < 'C'
SELECT * FROM w WHERE b = 'b' AND a > 1
SELECT * FROM w WHERE c = 3
SELECT * FROM w WHERE c = 3 AND a = 2
SELECT * FROM w INDEXED BY wc
SELECT * FROM w NOT INDEXED WHERE c > 3
SELECT * FROM w WHERE b IN ('b', 'x', 'A', 'B') AND a IN (3, 1, 2, 1)
SELECT * FROM w WHERE b IN ('b', 'A') AND a >= 1 AND a < 2
-- A row from before a column was added to a table that is its own index.
ALTER TABLE w ADD COLUMN late INT DEFAULT 5
SELECT * FROM w WHERE b = 'a' AND a = 1 AND c = 3 AND late = 5
SELECT * FROM w WHERE b = 'a' AND a = 1 AND c IS 3 AND late > 4
-- Sorting: ties stay in the order of the table, and `NULL` goes where it is told.
SELECT id, r FROM x ORDER BY r, id
SELECT id, r FROM x ORDER BY r DESC NULLS LAST, id DESC
SELECT id, y FROM x ORDER BY y COLLATE nocase, id
SELECT id AS m FROM x ORDER BY -m
SELECT id FROM x ORDER BY 1 DESC LIMIT 2 OFFSET 1
SELECT id FROM x ORDER BY id LIMIT 0
SELECT id FROM x ORDER BY id LIMIT 2 OFFSET -1
SELECT id FROM x UNION ALL SELECT a FROM w ORDER BY 1
SELECT y FROM x UNION ALL SELECT b FROM w ORDER BY 1 COLLATE binary DESC, 1
VALUES (3), (1), (NULL), (2) ORDER BY 1 DESC
SELECT a, b FROM w ORDER BY b, a
SELECT a, b FROM w ORDER BY b DESC, a DESC
SELECT DISTINCT typeof(r) FROM x ORDER BY 1
SELECT DISTINCT b COLLATE nocase IS 'a' AS k FROM w ORDER BY k
SELECT DISTINCT a FROM w ORDER BY a LIMIT 1 OFFSET 1
-- Groups.
SELECT count(*), count(r), min(r), max(r), typeof(sum(r)) FROM x
SELECT max(id), y FROM x
SELECT min(id), y, r FROM x
SELECT min(r), max(r), count(DISTINCT typeof(r)) FROM x WHERE 0
SELECT y, count(*) FROM x WHERE 0
SELECT typeof(r), count(*) AS n FROM x GROUP BY 1 ORDER BY 1
SELECT typeof(r) AS k, count(*) FROM x GROUP BY k HAVING count(*) > 1 ORDER BY k
SELECT b, count(*) FROM w GROUP BY b ORDER BY count(*) DESC, b
SELECT 1 FROM w GROUP BY 'x'
SELECT count(*) FROM w HAVING 0
SELECT DISTINCT count(*) > 0 FROM w GROUP BY b
SELECT group_concat(a, '-' ORDER BY a DESC) FROM w
SELECT string_agg(b, a ORDER BY b, a) FROM w
SELECT group_concat(DISTINCT a) FROM w NOT INDEXED WHERE a = 1
SELECT count(*) FILTER (WHERE a > 1), count(*) FROM w
SELECT sum(9223372036854775807), total(9223372036854775807) FROM w WHERE a = 1 LIMIT 0
SELECT min(a), max(c), b FROM w NOT INDEXED
SELECT max(c), min(a), min(a) + 1, b FROM w NOT INDEXED
SELECT max(NULL), id FROM x NOT INDEXED
SELECT b, max(a), c FROM w NOT INDEXED GROUP BY b
SELECT CAST(x'610062' AS TEXT) = CAST(x'410063' AS TEXT) COLLATE nocase
SELECT CAST(x'610062' AS TEXT) < CAST(x'41006161' AS TEXT) COLLATE nocase
-- An index of which only the start can give an order.
CREATE TABLE e(a, b)
INSERT INTO e VALUES (1, 3), (1, 2), (1, 1), (0, 4)
CREATE INDEX ee ON e(a, a + 1)
SELECT b FROM e INDEXED BY ee ORDER BY a, b
SELECT b FROM e INDEXED BY ee ORDER BY a DESC, b DESC
-- Functions of texts and blobs.
SELECT substr('abc', 0), substr('abc', 0, 2), substr('abc', -2, 1), substr('abc', -5, 3), substr('abc', 2, -1), substr('abc', 4, -2)
SELECT substr('héllo', 2, 2), substr(x'0102030405', -2), substr(12345, 2, 3), substr('abc', NULL), substr('abc', 1, NULL)
SELECT substr('abc', -9223372036854775808, 9223372036854775807), substr('abc', 9223372036854775807, -9223372036854775807), substr(x'01', 1, -9223372036854775808)
SELECT instr('héllo', 'l'), instr(x'68c3a96c', x'6c'), instr('', ''), instr(NULL, 'a'), instr('abc', x'63'), instr(12345, 34)
SELECT replace('aaa', 'aa', 'b'), replace('abc', '', 'x'), replace('abc', 'b', NULL), replace('abc', NULL, 1), replace(1.50, 1, 2)
SELECT trim('  a '), ltrim('xxay', 'xy'), rtrim('xxay', 'xy'), trim('éaé', 'é'), trim('abc', ''), trim('abc', NULL)
SELECT hex(NULL), hex(12.5), hex('é'), unhex('4g'), unhex('41 42', ' '), unhex('4 142', ' '), unhex('', NULL), unhex('')
SELECT unicode(''), unicode('é'), char(), char(65, 233, 1114112, -1, NULL), length(char(0)), unistr('\00e9\+01F600\U0001F601'), 1
SELECT unistr('a\\b\0041')
SELECT unistr('\x')
SELECT length('é'), length(x'c3a9'), octet_length('é'), length(12.0), length(NULL), length(CAST(x'610062' AS TEXT))
SELECT quote('it''s'), quote(x'0aff'), quote(1.0), quote(9e999), quote(-9e999), quote(0.1), quote(NULL), unistr_quote('a' || char(10) || '\')
SELECT concat(1, NULL, 'a'), concat_ws('-', 1, NULL, 2), concat_ws(NULL, 1), concat(NULL)
-- Functions of numbers.
SELECT round(2.5), round(-2.5), round(1.005, 2), round(1e300, 5), round(4503599627370497.5), round(-0.4), round(5, -3), round('x'), round(NULL), round(1, NULL)
SELECT abs(-9223372036854775808)
SELECT abs('-5'), abs('x'), abs(x'31'), abs(NULL), sign('x'), sign('-3'), sign(0.0), ceil(7), ceil('7.5'), floor(-7.5), trunc(-7.5)
SELECT min(1, 'a', NULL), max(1, 'a', x'00'), min('B', 'a' COLLATE nocase), max('a' COLLATE nocase, 'A'), min('a' COLLATE nocase, 'A'), max(1, 1.0), min(1, 1.0)
SELECT log(100), log(2, 8), log(1, 8), log(0.5, 8), log(-1), log(10, 0), ln(0), log2(8), sqrt(-1), pow(0, 0), pow(-8, 1.0 / 3), mod(5, 0), mod(-7, 3), acos(2), pi()
-- Texts that `format` writes.
SELECT format('%d|%5d|%-5d|%05d|%+d|% d|%,d', 1, 2, 3, 4, 5, 6, 1234567), format('%d', -9223372036854775808)
SELECT format('%x %X %#x %o %#o %u %r %r %r', 255, 255, 255, 8, 8, -1, 1, 12, 103), format('%p', -1)
SELECT format('%f|%.2f|%e|%g|%G|%.0f|%#.0f|%!.20f|%!g', 1.5, 2.675, 12345.678, 1e-5, 1e20, 2.5, 2.5, 0.1, 100)
SELECT format('%s|%5s|%-5s|%.2s|%!.2s|%!5s|%c|%.3c|%5.2c', 'é', 'é', 'é', 'éa', 'éab', 'é', 'éa', 'xy', 'é')
SELECT format('%q|%Q|%w|%Q|%q|%#q|%#Q', 'it''s', 'it''s', 'a"b', NULL, NULL, 'a\', 'a' || char(1)), format('%j|%J|%J', 'a"', 'b\', NULL)
SELECT format('%*d|%-*d|%.*f', 5, 1, 5, 2, 2, 3.14159), format('%*d', -5, 1), format('%d%%'), format('%'), format('a%yb'), format(NULL), format('')
SELECT format('%f %f %05f', 9e999, -9e999, 9e999), format('%.3d', 5), format('%,.2f', 1234567.891), format('%n%s', 'a'), printf('%z', 1)
-- Dates and times.
SELECT date('2024-01-31', '+1 month'), date('2024-01-31', '+1 month', 'floor'), date('2023-02-29'), date('2023-02-30', '+0 days'), date('2024-02-29', '+1 year', 'floor')
SELECT datetime('2024-01-01T10:20:30.999Z'), datetime('2024-01-01 24:00'), datetime('2024-01-01 24:01'), datetime('10:20'), datetime('2024-01-01 10:20:30+05:30')
SELECT date(0), date(2460000.5), datetime(0, 'unixepoch'), datetime(1e10, 'auto'), datetime(-1, 'unixepoch'), date(5373484.5), date(-1), datetime(5373484.499999)
SELECT time('12:00', '+90 minutes'), time('12:00', '-13:00'), datetime('2024-03-01', '-0001-01-01 01:00:00'), date('2024-01-01', 'weekday 0'), date('2024-01-01', 'weekday -1')
SELECT date('2024-05-15', 'start of month'), datetime('2024-05-15', 'end of year'), date('2024-05-15', 'start of year', '+1 day'), date('2024-05-15', 'start of week')
SELECT julianday('2000-01-01 12:00'), unixepoch('1970-01-02'), unixepoch('2024-01-01 00:00:00.5', 'subsec'), datetime('2024-01-01 00:00:00.5', 'subsec'), unixepoch('-4713-11-24')
SELECT strftime('%d %e %f %F %G %g %H %I %j %J %k %l %m %M %p %P %R %s %S %T %u %U %V %w %W %Y %%', '2024-12-30 15:04:05.678')
SELECT strftime('%x', 0), strftime('%', 0), strftime('', 0), strftime(NULL, 0), strftime('a', NULL), strftime('%s', '2024-01-01', 'subsec'), strftime('%Y-%m', '-0001-05-06')
SELECT timediff('2024-02-29', '2023-02-28 12:00'), timediff('2023-02-28 12:00', '2024-02-29'), timediff('2024-01-01', '2024-01-01'), timediff('x', 0)
SELECT datetime('2024-07-01 12:00', 'localtime'), datetime('2024-01-01 12:00', 'localtime'), datetime('2024-07-01 12:00', 'utc'), datetime('1800-07-01', 'localtime'), datetime('2500-07-01', 'utc')
SELECT datetime('2024-07-01 12:00Z', 'utc'), datetime('2024-07-01 12:00', 'localtime', 'localtime'), datetime('2024-03-10 02:15', 'utc'), datetime('2024-07-01', 'localtime', 'utc', 'subsec')
-- What a fraction of a second rounds to, months that end early, and the last character.
SELECT strftime('%f', '2024-01-01 12:00:59.9999'), strftime('%f', '2024-01-01 12:00:10.9996'), time('12:00:59.9999', 'subsec'), time('12:00:59.9999'), strftime('%f', 0.9999999999)
SELECT unixepoch('2024-01-01 12:00:00.9999', 'subsec'), strftime('%s', '12:00:59.9999'), strftime('%f', 2460311.0006944, 'subsec'), strftime('%f %f', 2460310.999999999)
SELECT date('2000-01-31', '+1 month', 'floor'), date('1900-01-31', '+1 month', 'floor'), hex(char(1114111)), hex(char(1114112))
SELECT datetime('1960-02-29 12:00', 'localtime'), datetime('2050-07-01 12:00', 'localtime')
-- Where only true matters, `NULL` ends an `AND` early, and what follows cannot fail.
CREATE TABLE halt(z, c)
INSERT INTO halt VALUES (NULL, -9223372036854775807 - 1)
SELECT 1 FROM halt WHERE 5 BETWEEN z AND abs(c)
SELECT 1 FROM halt WHERE (z AND abs(c)) OR z
SELECT 1 FROM halt WHERE (5 BETWEEN z AND abs(c)) OR c
SELECT 1 FROM halt WHERE (1, 5) BETWEEN (1, z) AND (abs(c), 1)
SELECT CASE WHEN z AND abs(c) THEN 1 ELSE 2 END, iif(z AND abs(c), 1, 2) FROM halt
SELECT count(*) FILTER (WHERE z AND abs(c)) FROM halt
SELECT max(z) FROM halt GROUP BY c HAVING max(z) AND abs(c)
SELECT 1 FROM halt WHERE 5 NOT BETWEEN 9 AND abs(c)
SELECT 1 FROM halt WHERE NOT (0 AND abs(c))
-- Window functions: ranks, tiles and rows at a distance.
CREATE TABLE w1(id INTEGER PRIMARY KEY, g, v, r REAL, t TEXT)
INSERT INTO w1 VALUES (1, 'a', 3, 1.5, 'x'), (2, 'a', 1, 2.5, 'X'), (3, 'b', 3, NULL, 'y'), (4, 'a', 3, 1e300, NULL), (5, 'b', NULL, -0.5, 'z'), (6, 'b', 2, 7, 'xy'), (7, 'c', 5, 0.1, '')
SELECT id, row_number() OVER w, rank() OVER w, dense_rank() OVER w, percent_rank() OVER w, cume_dist() OVER w FROM w1 WINDOW w AS (ORDER BY v)
SELECT id, row_number() OVER (), rank() OVER (), dense_rank() OVER (), percent_rank() OVER (), cume_dist() OVER () FROM w1
SELECT id, ntile(1) OVER w, ntile(2) OVER w, ntile(3) OVER w, ntile(5) OVER w, ntile(7) OVER w, ntile(100) OVER w FROM w1 WINDOW w AS (ORDER BY id)
SELECT ntile(0) OVER () FROM w1
SELECT ntile(NULL) OVER () FROM w1
SELECT ntile('x') OVER () FROM w1 WHERE 0
SELECT id, lag(v) OVER w, lead(v) OVER w, lag(v, 2, 'none') OVER w, lead(v, 0) OVER w, lead(v, -1, id) OVER w, lag(v, id) OVER w FROM w1 WINDOW w AS (PARTITION BY g ORDER BY id)
SELECT id, lag(v, 9223372036854775807) OVER w, lead(v, -9223372036854775807 - 1, 'd') OVER w, lead(v, 1.0) OVER w, lead(v, 1.5, 'd') OVER w, lead(v, NULL, 'd') OVER w, lead(v, 'x') OVER w FROM w1 WINDOW w AS (ORDER BY id)
SELECT id, first_value(v) OVER w, last_value(v) OVER w, nth_value(v, 2) OVER w, nth_value(v, id) OVER w, nth_value(v, '2') OVER w, nth_value(v, 2.0) OVER w FROM w1 WINDOW w AS (PARTITION BY g ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)
SELECT nth_value(v, 0) OVER () FROM w1
SELECT nth_value(v, 1.5) OVER () FROM w1
SELECT nth_value(v, NULL) OVER () FROM w1
-- Each kind of frame, and what is excluded.
CREATE TABLE w2(id INTEGER PRIMARY KEY, v)
INSERT INTO w2(v) VALUES (1), (1), (2), (4), (4), (5), (9), (NULL), ('a'), ('B'), (x'00'), (2.5)
SELECT id, group_concat(id) OVER (ORDER BY v, id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING), group_concat(id) OVER (ORDER BY v, id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), group_concat(id) OVER (ORDER BY v, id ROWS BETWEEN 1 PRECEDING AND 2 PRECEDING), group_concat(id) OVER (ORDER BY v, id ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM w2
SELECT id, group_concat(id) OVER (ORDER BY v GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING), group_concat(id) OVER (ORDER BY v GROUPS BETWEEN 2 PRECEDING AND 1 PRECEDING), group_concat(id) OVER (ORDER BY v GROUPS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING), group_concat(id) OVER (ORDER BY v GROUPS CURRENT ROW) FROM w2
SELECT id, group_concat(id) OVER (ORDER BY v RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING), group_concat(id) OVER (ORDER BY v RANGE BETWEEN 3 PRECEDING AND 1 PRECEDING), group_concat(id) OVER (ORDER BY v RANGE BETWEEN 0.5 FOLLOWING AND 3 FOLLOWING), group_concat(id) OVER (ORDER BY v RANGE BETWEEN 1 PRECEDING AND 3 PRECEDING), group_concat(id) OVER (ORDER BY v RANGE BETWEEN 3 FOLLOWING AND 1 FOLLOWING) FROM w2
SELECT id, group_concat(id) OVER (ORDER BY v DESC RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING), group_concat(id) OVER (ORDER BY v DESC RANGE BETWEEN 3 PRECEDING AND 1 PRECEDING), group_concat(id) OVER (ORDER BY v DESC RANGE BETWEEN 0.5 FOLLOWING AND 3 FOLLOWING) FROM w2
SELECT id, group_concat(id) OVER (ORDER BY v NULLS LAST RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING), group_concat(id) OVER (ORDER BY v NULLS LAST RANGE BETWEEN UNBOUNDED PRECEDING AND 1 FOLLOWING), group_concat(id) OVER (ORDER BY v DESC NULLS FIRST RANGE BETWEEN 1 PRECEDING AND UNBOUNDED FOLLOWING), group_concat(id) OVER (ORDER BY v NULLS LAST RANGE BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM w2
SELECT id, group_concat(id) OVER (ORDER BY v ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE CURRENT ROW), group_concat(id) OVER (ORDER BY v ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE GROUP), group_concat(id) OVER (ORDER BY v ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE TIES), group_concat(id) OVER (ORDER BY v ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING EXCLUDE TIES), group_concat(id) OVER (ORDER BY v GROUPS UNBOUNDED PRECEDING EXCLUDE NO OTHERS) FROM w2
SELECT id, first_value(id) OVER x, last_value(id) OVER x, nth_value(id, 2) OVER x, nth_value(id, 4) OVER x FROM w2 WINDOW x AS (ORDER BY v ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING EXCLUDE TIES)
SELECT id, min(v) OVER x, max(v) OVER x, count(*) OVER x, count(v) OVER x, sum(v) OVER x, avg(v) OVER x, total(v) OVER x FROM w2 WINDOW x AS (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)
SELECT id, min(v) FILTER (WHERE id % 2) OVER x, max(v) FILTER (WHERE id % 2) OVER x, count(*) FILTER (WHERE id % 2) OVER x, sum(v) FILTER (WHERE id % 2) OVER x, group_concat(v, id) FILTER (WHERE NULL) OVER x FROM w2 WINDOW x AS (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)
SELECT sum(id) OVER (ROWS -1 PRECEDING) FROM w2
SELECT sum(id) OVER (ROWS 1.5 PRECEDING) FROM w2
SELECT sum(id) OVER (ORDER BY id RANGE 'x' PRECEDING) FROM w2
SELECT sum(id) OVER (ORDER BY id RANGE NULL PRECEDING) FROM w2
SELECT sum(id) OVER (ORDER BY id GROUPS BETWEEN CURRENT ROW AND NULL FOLLOWING) FROM w2
SELECT sum(id) OVER (ORDER BY id RANGE BETWEEN CURRENT ROW AND -0.5 FOLLOWING) FROM w2
SELECT sum(id) OVER (ROWS -1 PRECEDING) FROM w2 WHERE 0
SELECT sum(id) OVER (ORDER BY id ROWS (SELECT 1) PRECEDING) FROM w2
SELECT sum(id) OVER (ORDER BY id ROWS abs(1) PRECEDING) FROM w2
SELECT sum(id) OVER (ORDER BY id ROWS id PRECEDING) FROM w2
SELECT sum(id) OVER (ORDER BY id ROWS CAST(1 + 1 AS TEXT) PRECEDING), sum(id) OVER (ORDER BY id RANGE ?1 PRECEDING) FROM w2
-- Sums that leave the integers and come back, and equal values that look different.
CREATE TABLE w3(id INTEGER PRIMARY KEY, v, t TEXT COLLATE nocase)
INSERT INTO w3 VALUES (1, 9223372036854775807, 'a'), (2, 1, 'A'), (3, -5, 'b'), (4, 0.5, 'B'), (5, 7, 'a'), (6, -9223372036854775807 - 1, 'A'), (7, 7.0, 'c')
SELECT id, total(v) OVER (ORDER BY id ROWS 1 PRECEDING), avg(v) OVER (ORDER BY id ROWS 1 PRECEDING) FROM w3
SELECT id, sum(v) OVER (ORDER BY id ROWS 1 PRECEDING) FROM w3 WHERE id > 2
SELECT id, sum(v) OVER (ORDER BY id ROWS 1 PRECEDING) FROM w3 WHERE id < 3
SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 2 FOLLOWING) FROM w3 WHERE id IN (1, 3, 5, 6)
SELECT id, min(t) OVER x, max(t) OVER x, min(v) OVER x, max(v) OVER x FROM w3 WINDOW x AS (ORDER BY id ROWS 3 PRECEDING)
SELECT id, count(*) OVER (PARTITION BY t), count(*) OVER (PARTITION BY t COLLATE binary), rank() OVER (ORDER BY t), rank() OVER (ORDER BY t COLLATE binary) FROM w3
-- Windows beside everything else a query can have.
CREATE TABLE w4(id INTEGER PRIMARY KEY, g, v)
CREATE TABLE wu(k, n)
INSERT INTO w4 VALUES (1, 'a', 3), (2, 'b', 1), (3, 'a', 2), (4, 'b', 9), (5, 'c', 4)
INSERT INTO wu VALUES ('a', 10), ('b', 20), ('b', 30)
SELECT g, sum(v), rank() OVER (ORDER BY sum(v) DESC), sum(sum(v)) OVER (ORDER BY g), sum(v) * 100 / sum(sum(v)) OVER () FROM w4 GROUP BY g
SELECT g, count(*) OVER () FROM w4 GROUP BY g HAVING count(*) > 1
SELECT count(*), sum(count(*)) OVER () FROM w4 WHERE 0
SELECT row_number() OVER (ORDER BY count(*)) FROM w4
SELECT id, g, row_number() OVER (PARTITION BY g ORDER BY v) AS n FROM w4 ORDER BY n DESC, id
SELECT id FROM w4 ORDER BY row_number() OVER (ORDER BY v), id
SELECT id, sum(v) OVER (ORDER BY id) FROM w4 ORDER BY id DESC LIMIT 2 OFFSET 1
SELECT id, sum(v) OVER (ORDER BY id) FROM w4 LIMIT 2
SELECT DISTINCT count(*) OVER (PARTITION BY g) FROM w4 ORDER BY 1
SELECT id, k, n, sum(n) OVER (PARTITION BY k ORDER BY n, id) FROM w4 LEFT JOIN wu ON k = g ORDER BY id, n
SELECT * FROM (SELECT id, row_number() OVER (PARTITION BY g ORDER BY v DESC) AS n FROM w4) WHERE n = 1
SELECT id, (SELECT sum(n) OVER (ORDER BY n) FROM wu WHERE k = w4.g ORDER BY n DESC LIMIT 1) FROM w4
SELECT id, sum((SELECT max(n) FROM wu WHERE k = w4.g)) OVER (ORDER BY id), (SELECT count(*) FROM wu WHERE k = w4.g) + count(*) OVER () FROM w4
SELECT id FROM w4 WHERE id IN (SELECT max(id) OVER (PARTITION BY g) FROM w4)
WITH c AS (SELECT id, lag(v) OVER (ORDER BY id) AS p, v FROM w4) SELECT id, v - p FROM c
SELECT count(*) OVER () FROM w4 UNION SELECT sum(v) OVER (PARTITION BY g) FROM w4
SELECT row_number() OVER (), 1 + sum(2) OVER ()
VALUES (row_number() OVER ())
SELECT iif(count(*) OVER () > 3, 'many', 'few'), sum(v) OVER (ORDER BY id) + sum(v) OVER (ORDER BY id DESC) FROM w4
SELECT sum(v) OVER a, sum(v) OVER b, sum(v) OVER (a ROWS 1 PRECEDING) FROM w4 WINDOW a AS (PARTITION BY g), b AS (a ORDER BY id)
SELECT json_group_array(v) OVER (ORDER BY id), json_group_object(g, v) OVER (ORDER BY id ROWS 1 PRECEDING), json_group_array(v) FILTER (WHERE id > 3) OVER (ORDER BY id) FROM w4
-- A partition knows nothing of the one before.
CREATE TABLE w5(g, v REAL)
INSERT INTO w5 VALUES (1, 43.4952), (1, 0.3), (2, 1.0), (2, 0.1), (3, 5825829776023.3931), (4, 0.7)
SELECT g, sum(v) OVER (PARTITION BY g ORDER BY v RANGE BETWEEN 2 PRECEDING AND 0 PRECEDING), sum(v) OVER (PARTITION BY g ORDER BY v GROUPS BETWEEN 1 FOLLOWING AND 1 FOLLOWING), max(v) OVER (PARTITION BY g ORDER BY v ROWS 1 PRECEDING) FROM w5
-- Ends of the ranges of numbers, rows that come and go, and what is JSON.
CREATE TABLE w7(id INTEGER PRIMARY KEY, g INT, v, t TEXT COLLATE nocase)
INSERT INTO w7 VALUES (1, 1, -9223372036854775807 - 1, 'b'), (2, 1, -5, 'B'), (3, 1, 9223372036854775807, 'a'), (4, 1, 4, NULL), (5, 2, NULL, 'A'), (6, 2, 0.1, 'c'), (7, 2, 0.7, 'C'), (8, 2, 1e16, 'b'), (9, 2, -1e16, NULL), (10, 2, 3, 'a')
SELECT id, sum(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING), total(v) OVER (ORDER BY id ROWS 1 PRECEDING), avg(v) OVER (ORDER BY id ROWS 2 PRECEDING) FROM w7 WHERE g = 1
SELECT id, sum(v) OVER (ORDER BY id ROWS 1 PRECEDING), sum(v) OVER (ORDER BY id ROWS 2 PRECEDING), sum(v) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), avg(v) OVER (ORDER BY id ROWS 1 PRECEDING) FROM w7 WHERE g = 2
SELECT id, sum(v) OVER (ORDER BY id GROUPS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), sum(v) OVER (ORDER BY id RANGE BETWEEN 1 FOLLOWING AND 3 FOLLOWING), sum(v) OVER (ORDER BY id RANGE BETWEEN 3 PRECEDING AND 1 PRECEDING), sum(v) OVER (ORDER BY id GROUPS BETWEEN 3 PRECEDING AND 1 PRECEDING) FROM w7 WHERE g = 2
SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id RANGE BETWEEN 2 PRECEDING AND 1 PRECEDING), sum(v) OVER (PARTITION BY g ORDER BY id GROUPS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) FROM w7 WHERE id <> 1 AND id <> 3
SELECT id, count(v) OVER (ORDER BY id ROWS 1 PRECEDING), avg(g) OVER (ORDER BY id ROWS 1 PRECEDING), count(t) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM w7
SELECT id, min(t) OVER (ORDER BY id ROWS 3 PRECEDING), max(t) OVER (ORDER BY id ROWS 3 PRECEDING), min(t) OVER (ORDER BY id), max(t) OVER (ORDER BY id), min(t) OVER (ORDER BY id ROWS 3 PRECEDING EXCLUDE CURRENT ROW) FROM w7
SELECT id, min(t COLLATE binary) OVER (ORDER BY id ROWS 3 PRECEDING), max(t COLLATE binary) OVER (ORDER BY id ROWS 3 PRECEDING) FROM w7
SELECT id, count(*) OVER (ORDER BY t), count(*) OVER (ORDER BY t COLLATE binary), count(*) OVER (ORDER BY t DESC), count(*) OVER (ORDER BY t NULLS LAST) FROM w7
SELECT id, rank() OVER (ORDER BY t ROWS 1 PRECEDING), row_number() OVER (ORDER BY t RANGE UNBOUNDED PRECEDING), dense_rank() OVER (ORDER BY t GROUPS BETWEEN 1 FOLLOWING AND 2 FOLLOWING EXCLUDE GROUP) FROM w7
SELECT id, nth_value(id, 3) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING EXCLUDE CURRENT ROW), nth_value(id, 4) OVER (ORDER BY g ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING EXCLUDE GROUP), nth_value(id, 2) OVER (ORDER BY g ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING EXCLUDE TIES) FROM w7
SELECT id, ntile(3) OVER (ORDER BY id), ntile(4) OVER (ORDER BY id), ntile(4) OVER (PARTITION BY g ORDER BY id) FROM w7
SELECT id, json_array(json_group_object(id, t) OVER (PARTITION BY g)) FROM w7
SELECT id, json_array(json_group_array(v) OVER (ORDER BY id ROWS 1 PRECEDING)), json_group_array(json_array(id)) OVER (ORDER BY id ROWS 1 PRECEDING), json_group_array(json_array(id)) OVER (ORDER BY id DESC) FROM w7
SELECT id, count(*) OVER (ORDER BY v RANGE BETWEEN 9223372036854775807 PRECEDING AND 9223372036854775807 FOLLOWING), count(*) OVER (ORDER BY v RANGE BETWEEN 1e-3 PRECEDING AND 1e-3 PRECEDING), count(*) OVER (ORDER BY v RANGE BETWEEN 1e-3 FOLLOWING AND 0.5 FOLLOWING), count(*) OVER (ORDER BY v DESC RANGE BETWEEN 1 FOLLOWING AND 9223372036854775807 FOLLOWING) FROM w7
SELECT id, count(*) OVER (ORDER BY v RANGE BETWEEN 5 PRECEDING AND 1 PRECEDING), count(*) OVER (ORDER BY v RANGE BETWEEN 1 PRECEDING AND 5 PRECEDING), sum(id) OVER (ORDER BY v RANGE BETWEEN 5 FOLLOWING AND 1 FOLLOWING) FROM w7 WHERE g = 2
CREATE TABLE w8(id INTEGER PRIMARY KEY, v)
INSERT INTO w8 VALUES (1, 9007199254740991), (2, 9007199254740992), (3, 9007199254740993), (4, 9007199254740995), (5, 9007199254740997), (6, -9007199254740993)
SELECT id, count(*) OVER (ORDER BY v RANGE BETWEEN 0.5 PRECEDING AND 0.5 FOLLOWING), count(*) OVER (ORDER BY v RANGE BETWEEN 0.0 PRECEDING AND 0.0 FOLLOWING), count(*) OVER (ORDER BY v DESC RANGE BETWEEN 0.5 PRECEDING AND 0.5 FOLLOWING), group_concat(id) OVER (ORDER BY v RANGE BETWEEN 0.5 PRECEDING AND 0.5 PRECEDING) FROM w8
SELECT id, rank() OVER (ORDER BY v % 2 ROWS 1 PRECEDING), dense_rank() OVER (ORDER BY v % 2) FROM w8
SELECT rank() OVER (ORDER BY v % 2 ROWS 1 PRECEDING), row_number() OVER (ORDER BY id DESC), group_concat(id) OVER (ORDER BY v % 2 ROWS 1 PRECEDING) FROM w8
CREATE TABLE w9(id INTEGER PRIMARY KEY, k, v)
INSERT INTO w9 VALUES (1, 1, -6558387730346215611), (2, 2, 0.0001), (3, 2, 1e16), (4, 3, 0.3), (5, 4, -1e16), (6, 5, 0.7), (7, 5, 3), (8, 6, 1e-7)
SELECT id, sum(v) OVER (ORDER BY k GROUPS BETWEEN 1 FOLLOWING AND 1 FOLLOWING), sum(v) OVER (ORDER BY k GROUPS BETWEEN 1 FOLLOWING AND 2 FOLLOWING), sum(v) OVER (ORDER BY k GROUPS BETWEEN 2 FOLLOWING AND 4 FOLLOWING), sum(v) OVER (ORDER BY k GROUPS BETWEEN 0 FOLLOWING AND 1 FOLLOWING), sum(v) OVER (ORDER BY k GROUPS BETWEEN 2 FOLLOWING AND 1 FOLLOWING) FROM w9
SELECT id, sum(v) OVER (ORDER BY k GROUPS BETWEEN 2 FOLLOWING AND UNBOUNDED FOLLOWING), sum(v) OVER (ORDER BY k RANGE BETWEEN 1 FOLLOWING AND 1 FOLLOWING), sum(v) OVER (ORDER BY k RANGE BETWEEN 1 FOLLOWING AND 3 FOLLOWING), sum(v) OVER (ORDER BY k ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING), sum(v) OVER (ORDER BY k GROUPS BETWEEN CURRENT ROW AND 1 FOLLOWING) FROM w9
SELECT id, sum(v) OVER (ORDER BY k GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING), sum(v) OVER (ORDER BY k GROUPS BETWEEN 3 PRECEDING AND 1 PRECEDING), sum(v) OVER (ORDER BY k RANGE BETWEEN 3 PRECEDING AND 1 PRECEDING), sum(v) OVER (ORDER BY k RANGE 1 PRECEDING), sum(v) OVER (ORDER BY k ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING) FROM w9
CREATE TABLE w10(id INTEGER PRIMARY KEY, g, v)
INSERT INTO w10 VALUES (1, 1, 1e16), (2, 1, 1e17), (3, 2, 0.1), (4, 2, 0.2), (5, 2, 0.7), (6, 3, -9223372036854775807 - 1), (7, 3, 0.5), (8, 3, 1), (9, 3, 2)
SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id RANGE BETWEEN 2 PRECEDING AND 1 PRECEDING), sum(v) OVER (PARTITION BY g ORDER BY id RANGE BETWEEN 1 FOLLOWING AND 2 FOLLOWING), sum(v) OVER (PARTITION BY g ORDER BY id ROWS 1 PRECEDING), sum(v) OVER (PARTITION BY g ORDER BY id GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING), avg(v) OVER (PARTITION BY g ORDER BY id GROUPS BETWEEN 1 FOLLOWING AND 1 FOLLOWING) FROM w10
