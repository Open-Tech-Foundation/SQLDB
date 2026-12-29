# Changelog

All notable changes to this project will be documented in this file.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/);
versioning: [SemVer](https://semver.org/).

## [Unreleased]

### Added
- The design: specification, architecture, decisions, milestone plan, testing
  methods and research.
- `tsr docs:check`, which verifies links, section numbers and decision numbers.
- `tsr bench:commit`, which measures durable commits per second on SQLite, one by
  one and grouped.
- The Rust workspace: six empty crates, lints that forbid `unsafe` and deny
  panics, unchecked arithmetic and lossy casts, `tsr` tasks, and CI on Linux,
  macOS and Windows.
- `tsr deny`, which fails on any dependency not on the list in `deny.toml`, and
  `tsr crates`, which checks that every crate forbids `unsafe` and inherits the
  lints.
- The release configuration. Nothing is published while the version is 0.0.0.
- `Storage`, the trait a host implements, with in-memory and file versions.
- `tsr referee:crash:sqldb`, power cuts at every write of SQLDB on real files, and
  `tsr bench:storage`, its speed beside SQLite.
- `Schema`: the tables, columns, indexes, keys, views and triggers of a database,
  read from the SQL in its file. Damaged definitions are errors that name them.
- `otf-sqldb-syntax`: the SQL parser, which reads all statements that SQLite does,
  within limits, and writes a tree as SQL again. `ATTACH`, `DETACH`, `VACUUM INTO`
  and `BEGIN CONCURRENT` are errors that name them.
- `resolve`: what every name in a query means, with its type and collation.
  A `Policy` from the host is asked about each table, column and
  function, in views and `USING` too, and one refusal fails the query.
- `resolve` for `INSERT`, `UPDATE` and `DELETE`, with upserts, `RETURNING`, the
  triggers they set off, and the defaults, checks, generated columns and index
  values of their tables. The `ReadOnly` and `NoSchemaChanges` policies.
  `sqlite_sequence` and `sqlite_stat1` can be written to, as dumps do.
- `compile` and `Program::run`: queries, with every operator, `CASE`,
  `LIKE`, `GLOB`, `LIMIT` and `UNION ALL`, within limits on size, memory and work,
  and stopped when the host asks. What is missing is an error that names it.
- `INSERT`, `UPDATE` and `DELETE`, run by `Program::write` in a transaction, with
  defaults, `NOT NULL`, `CHECK`, `UNIQUE`, `STRICT`, `AUTOINCREMENT`, every kind of `ON
  CONFLICT`, and foreign keys with all their actions. `tsr referee:writes` compares
  random ones with SQLite.
- `docs/COMPARISON.md`: SQLDB beside SQLite and Turso. `tsr compare` runs each feature
  on all three and writes the tables, and `tsr sqldb:slt` runs the SQL Logic Test on
  SQLDB.
- `Database` and `Connection` in `otf-sqldb`: statements with parameters, queries,
  scripts, transactions, savepoints, foreign keys checked at the end, stopping from
  another thread, and errors with codes. `Options::untrusted()` for SQL from others.
- `PRAGMA table_info`, `table_xinfo`, `table_list`, `index_list`, `index_info`,
  `index_xinfo`, `foreign_key_list`, `function_list`, `collation_list`, `pragma_list` and
  `database_list`, also as tables such as `pragma_table_info('t')`.
- `PRAGMA integrity_check`, `quick_check` and `foreign_key_check`: rows against their
  constraints, indexes against their tables, keys against their parents, and all pages.
  `tsr referee:integrity` compares them with SQLite's.
- `CREATE` and `DROP` for tables, indexes and views, and `CREATE TABLE … AS`. The primary
  key of a new table is `NOT NULL`, which its stored definition says too.
- `ALTER TABLE`: renaming tables and columns, also in the views, triggers, indexes and
  foreign keys that name them; adding and dropping columns, `CHECK` constraints and
  `NOT NULL`. A change that would break a view or trigger, or give a name in it another
  meaning, is an error.
- `INSERT … ON CONFLICT … DO UPDATE` and `DO NOTHING`, with several clauses, `excluded`,
  `WHERE`, and in triggers.
- `json_each` and `json_tree`, for JSON, JSON5 and JSONB. `tsr fuzz` has a target for them.
- All other functions of JSON: `json_*` and `jsonb_*`, with `json_group_array` and
  `json_group_object`, and `->` and `->>`.
- `PRAGMA foreign_keys = …` within a transaction does nothing, as in SQLite, and is no
  error any more. Migrations of `drizzle-kit` need that.
- `PRAGMA busy_timeout`: how long one connection waits for others that write.
- A basic planner: conditions with `=`, `IN`, `IS`, `BETWEEN`, `<` and the like find
  rows by number, by primary key or in an index. `INDEXED BY` and `NOT INDEXED` are
  followed. `Program::plan` says what was chosen.
- `INSTEAD OF` triggers, and with them `INSERT`, `UPDATE` and `DELETE` on views.
- Generated columns, stored and virtual, in new tables and with `ALTER TABLE … ADD
  COLUMN`. Rows of tables that have them can be written.
- The planner reads an index alone if that has all that is needed, uses indexes on
  expressions and with a `WHERE`, one for each side of an `OR`, and makes one for a
  join without. `GROUP BY` and `DISTINCT` can use the order of an index, and
  `count(*)` of a table counts pages. `tsr bench:planner` measures it.
- `ORDER BY`, `DISTINCT`, `GROUP BY`, `HAVING`, and the aggregates `count`, `sum`,
  `total`, `avg`, `min`, `max` and `group_concat`, with `DISTINCT`, `FILTER` and
  `ORDER BY` inside. An index gives the order where it can; sorting stays within the
  memory limit.
- Joins of every kind, subqueries, `EXISTS`, `IN` with a query, row values, views,
  common table expressions, recursive ones too, and `UNION`, `INTERSECT` and `EXCEPT`.
  Tables are joined in the order that seems cheapest, with lookups in the inner ones.
- `tsr referee:results`, the answers to random queries beside SQLite's, on one table
  and on several.
- `tsr referee:resolve`, what random queries and writes mean to us and to SQLite.
- `tsr referee:syntax`, our parser beside SQLite's.
- Faster large transactions: entries are changed in place, and a transaction larger
  than the cache writes over its own frames in the WAL, which no longer grows with
  every change.
- The exclusive lock on real files, on Linux, macOS and Windows, which keeps out
  SQLite and other programs. On Linux it needs `rustix`.
- `otf-sqldb-sim`, a test tool: a disk that loses, reorders and tears writes that
  were not synced, planned faults, and a contract any `Storage` can be checked
  against.
- The referee, in a workspace of its own: tools that compare an engine with
  SQLite on random statements (`tsr referee:diff`) and the SQL Logic Test corpus
  (`tsr referee:slt`), and that cut the power at every write of an unmodified
  engine (`tsr referee:crash`).
- Runners for edb (`tsr edb:crash`) and for the ES-Runtime, Drizzle, Prisma and
  Kysely suites (`tsr consumers`), and the first findings in Turso
  (`tsr turso:findings`).
- `otf-sqldb-format` reads the file header, B-tree, overflow and freelist pages,
  cells, records, and WAL headers and frames. Damaged bytes are an error that
  names the broken rule.
- SQLite's order of values and its three text collations, in `otf-sqldb-format`.
- `Reader` and `Cursor` in `otf-sqldb-storage`: scan a table or index both ways,
  and find a row number or key. A database with an unfinished transaction in a
  rollback journal is refused for now.
- `Reader` reads a database through its WAL, up to the last valid commit. What a
  power cut left after it is ignored.
- `Reader::check`, the part of `integrity_check` that needs no SQL: it finds
  damaged, lost and doubly used pages, rows out of order, and a wrong freelist or
  pointer map.
- A page cache in `otf-sqldb-storage`, bounded, that a large scan does not empty,
  and `Changes`: a transaction's own copies of the pages it changes, with a
  record of those it read.
- Changing tables and indexes in `otf-sqldb-storage`, in memory: adding, replacing
  and removing entries, making and dropping trees, overflow chains and the
  freelist.
- `Database` in `otf-sqldb-storage`: snapshots for readers, one writer at a time,
  commits to the WAL that share syncs, transactions larger than memory,
  checkpoints, and recovery when it is opened.
- Undoing a transaction that SQLite left unfinished in a rollback journal, and
  switching a file to WAL with the first commit.
- `tsr referee:read` and `tsr referee:read:all`, which read whole databases with
  SQLDB and compare every table and index with SQLite.
- `tsr fuzz`, which fuzzes each parser, and cursors on any bytes as a database.
- `Changes::savepoint`, `roll_back` and `release`: a transaction can undo a part of
  what it did, also after a change that failed halfway.
- The core, maths and date functions, with `format()` and `strftime()`, and
  `CURRENT_TIMESTAMP` and its like. `Options::host` gives the clock, the time zone and
  the randomness.
- `RETURNING` on `INSERT`, `UPDATE` and `DELETE`, through `query`.
- Triggers on tables: `CREATE TRIGGER`, before or after a row, with `UPDATE OF`, `WHEN`
  and `RAISE`. `PRAGMA recursive_triggers`, or `Options::recursive_triggers`, lets one
  set off itself. `RunLimits::triggers` says how deep they may go.
- `ErrorCode::Attach`: a refused `ATTACH` or `DETACH` has a code of its own, apart from
  what is only not supported yet.
- `ErrorCode::Stopped` and `Database::is_stopped`: after a failed sync a database stops
  writing until it is opened again, and says so.
- `tsr fuzz` fails a target when under a fifth of its inputs reach what it tests.
- Window functions, with every kind of frame, `EXCLUDE`, `FILTER` and named windows.
  Every aggregate can be one too.

### Fixed
- `CREATE TABLE` and `ALTER TABLE` with a generated column that needs its own value
  call the statement wrong, and no longer the file damaged.
- A WAL with pages of another size than the database's is always an error, also when it
  brings a page 1 of its own.
- An aggregate that is only in the `ORDER BY` of a query without `FROM` is always an
  error, and one in a query inside `RETURNING` belongs to the query it stands in.
- `(1, 2) IN (…)` in the `ORDER BY` of a compound query never means a result of it.
- `ALTER TABLE` no longer fails because of a trigger that writes to a column that was
  not there before either.
- Of equal values that differ, such as `0` and `0.0`, `EXCEPT` keeps the first.
- In a condition, a `NULL` ends an `AND` or `BETWEEN` early, so that what follows cannot
  fail.
- A foreign key whose column has another type than its parent's is compared as the
  parent does. Deleting a parent `'1'` could delete the rows of a parent `1`, and
  children without a type were not found for a parent of type `TEXT`.
- After a statement that failed, `changes()` is what it changed that stays, so mostly 0.

