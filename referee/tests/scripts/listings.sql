-- What the pragmas say about the schema, as tables. One statement a line.
CREATE TABLE person(id INTEGER PRIMARY KEY AUTOINCREMENT, first_name VARCHAR(255) NOT NULL DEFAULT 'x''y', "last name" TEXT COLLATE nocase, gender NOT NULL, up AS (upper(first_name)), kept TEXT AS (gender) STORED, UNIQUE (first_name, "last name"))
CREATE TABLE Pet(name TEXT PRIMARY KEY, owner_id INTEGER NOT NULL REFERENCES person(id) ON DELETE CASCADE, species, at DEFAULT CURRENT_TIMESTAMP, CHECK (species IN ('dog', 'cat')))
CREATE TABLE pair(a INT, b, c, PRIMARY KEY (b DESC, a)) WITHOUT ROWID
CREATE TABLE plain(a, b, PRIMARY KEY (b, a), UNIQUE (a) ON CONFLICT REPLACE)
CREATE TABLE narrow(a INTEGER NOT NULL, b ANY) STRICT
CREATE INDEX pet_owner_id_index ON pet(owner_id DESC)
CREATE UNIQUE INDEX "Odd one" ON person(lower(first_name), "last name" COLLATE rtrim) WHERE gender = 'x'
CREATE INDEX pair_c ON pair(c, a)
CREATE INDEX plain_b ON plain(b)
CREATE VIEW people AS SELECT id, first_name AS name, count(*) AS n, id + 1, CAST(gender AS TEXT) FROM person GROUP BY id
CREATE VIEW named(x, y) AS SELECT owner_id, name FROM pet UNION ALL SELECT a, b FROM plain
CREATE TABLE early(a, g AS (a), b, PRIMARY KEY (b))
CREATE TABLE ""(x)
CREATE VIEW itself AS SELECT name, pk FROM pragma_table_info('itself')
CREATE VIEW casts AS SELECT CAST(a AS INT) AS x, CAST(a AS TEXT) AS y FROM early UNION ALL SELECT rowid, '1' FROM early
CREATE VIEW broken AS SELECT nosuch FROM person
CREATE VIEW of_listing AS SELECT name, pk FROM pragma_table_info('pet')
SELECT * FROM pragma_table_info('person')
SELECT * FROM pragma_table_xinfo('PERSON')
SELECT * FROM pragma_table_info('people')
SELECT * FROM pragma_table_xinfo('named')
SELECT * FROM pragma_table_info('of_listing')
SELECT * FROM of_listing
SELECT * FROM pragma_table_info('broken')
SELECT * FROM pragma_table_info('sqlite_schema')
SELECT * FROM pragma_table_info('sqlite_master')
SELECT * FROM pragma_table_info('sqlite_sequence')
SELECT * FROM pragma_table_info('early')
SELECT * FROM pragma_table_xinfo('early')
SELECT * FROM pragma_table_info('itself')
SELECT * FROM itself
SELECT * FROM pragma_table_info('casts')
SELECT * FROM pragma_table_info('')
SELECT name FROM pragma_table_list(NULL) WHERE schema = 'main'
SELECT name FROM pragma_table_list('') WHERE schema = 'main'
SELECT p.name FROM sqlite_schema a FULL JOIN (SELECT name, type FROM sqlite_schema WHERE type = 'table') b ON a.type = b.type AND a.rowid < 3, pragma_table_info(b.name) p
SELECT * FROM pragma_table_info('nosuch')
SELECT * FROM pragma_table_info(NULL)
SELECT * FROM pragma_table_info(12)
SELECT * FROM pragma_table_info('pet_owner_id_index')
SELECT * FROM pragma_table_info('pet', 'main')
SELECT * FROM pragma_table_list WHERE schema = 'main' AND name <> 'broken'
SELECT name, ncol FROM pragma_table_list('broken')
SELECT * FROM pragma_table_list('Pet')
SELECT * FROM pragma_index_list('person')
SELECT * FROM pragma_index_list('plain')
SELECT * FROM pragma_index_list('people')
SELECT * FROM pragma_index_info('odd ONE')
SELECT * FROM pragma_index_xinfo('Odd one')
SELECT * FROM pragma_index_info('pair')
SELECT * FROM pragma_index_xinfo('pair')
SELECT * FROM pragma_index_xinfo('pair_c')
SELECT * FROM pragma_index_xinfo('pet')
SELECT * FROM pragma_foreign_key_list('pet')
SELECT "from", "to", "table", "match" FROM pragma_foreign_key_list('pet')
SELECT seq, name FROM pragma_collation_list ORDER BY name
SELECT seq, name FROM pragma_database_list
SELECT typeof(cid), cid = '0', name = 'ID', type = 'integer' FROM pragma_table_info('person')
SELECT count(*), max(cid) FROM pragma_table_info('person') AS p WHERE p.type <> ''
SELECT name FROM pragma_table_info('person') WHERE "notnull" ORDER BY name DESC LIMIT 2
SELECT p.name, q.name FROM pragma_table_info('pet') p JOIN pragma_table_info('person') q ON p.cid = q.cid
SELECT p.name, q.name FROM pragma_table_info('person') p LEFT JOIN pragma_table_info('narrow') q ON p.cid = q.cid
SELECT t.name, (SELECT group_concat(name) FROM pragma_table_info(t.name)) FROM sqlite_schema t WHERE type = 'table'
SELECT t.name FROM sqlite_schema t WHERE EXISTS (SELECT 1 FROM pragma_foreign_key_list(t.name))
SELECT i.name, c.name FROM pragma_index_list('person') i, pragma_index_info(i.name) c
SELECT m.name, i.name, c.name FROM sqlite_schema m JOIN pragma_index_list(m.name) i JOIN pragma_index_info(i.name) c WHERE m.type = 'table' ORDER BY 1, 2, c.seqno
SELECT m.name, p.name FROM sqlite_schema m LEFT JOIN pragma_table_info(m.name) p ON p.pk WHERE m.type <> 'index'
-- As Kysely asks.
WITH "table_list" AS (SELECT "name", "sql", "type" FROM "sqlite_master" WHERE "type" IN ('table', 'view') AND "name" NOT LIKE 'sqlite_%' AND "name" <> 'broken' ORDER BY "name") SELECT "tl"."name" AS "table", "p"."cid", "p"."name", "p"."type", "p"."notnull", "p"."dflt_value", "p"."pk" FROM "table_list" AS "tl", pragma_table_info(tl.name) AS "p" ORDER BY "tl"."name", "p"."cid"
