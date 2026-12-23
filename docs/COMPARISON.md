# SQLDB — Comparison

Where SQLDB stands beside SQLite and [Turso](https://github.com/tursodatabase/turso),
the other database in Rust for SQLite files. Compared are this repository, SQLite 3.55.0
and `turso_core` 0.8.4 as a program gets it, without its experimental flags. All of it
was run or read on 2026-12-24; both others move on.

## 1. In short

- **SQLite** is the one to use for a proven database, in nearly every language.
- **Turso** is ahead of SQLDB in features and in use: it runs in production, although
  its makers do not call it 1.0 yet. It also has things that neither SQLite nor SQLDB
  has, such as concurrent writers and vectors.
- **SQLDB** is not finished, and not for real data. It has about half of the features
  below. What it has gives SQLite's answers: no wrong one is known on the tests below.
  It is stricter than both about what it takes, and about what SQL can reach.

## 2. Test results

| | SQLite | SQLDB | Turso |
|---|---|---|---|
| **SQL Logic Test**, 5,939,879 records | 100 % | 99.970 % | 99.931 % |
| … of which wrong answers | 0 | 0 | 34 |
| … of which refused | 0 | 1,780 | 4,062 |
| **Power cuts**, one at each write | nothing lost | nothing lost in 73,539 | nothing lost in about 19,900 |
| **Files** that SQLite reads the same | — | all 6,823 | not measured |

- SQLDB refuses 1,747 of those records for `abs()`, which it did not have
  when this was measured, and 5 because
  they run for longer than the test allows. The rest is triggers, temporary tables and
  `REINDEX`.
- To repeat them: `tsr sqldb:slt:all`, `referee:crash:sqldb` and `referee:read:all`, and
  for Turso `tsr turso:slt:all` and `turso:crash`. How they work is in
  [TESTING](TESTING.md), and what was found in Turso in [RESEARCH](RESEARCH.md) §4.
- Speed has only been compared with SQLite, and below the level of SQL
  ([RESEARCH](RESEARCH.md) §2): many clients that commit at once are far faster, and large
  transactions about half as fast.

## 3. Features

Each is used on a new database, and the measure is what SQLite gives. ✅ is the same
rows and errors, and — is an error. `tsr compare` runs them and writes these tables.

<!-- features: written by `tsr compare` -->
Of 53 features, SQLDB has 33 and Turso 43.

| Tables | SQLDB | Turso |
|---|---|---|
| `CREATE TABLE`, defaults, `CHECK`, `UNIQUE` | ✅ | ✅ |
| `CREATE TABLE … AS SELECT` | ✅ | ✅ |
| `AUTOINCREMENT` | ✅ | ✅ |
| `STRICT` tables | ✅ | ✅ |
| `WITHOUT ROWID` tables | ✅ | 🧪 behind a flag |
| Temporary tables | — | ✅ |
| Generated columns | — | 🧪 behind a flag |
| Foreign keys with actions | ✅ | ✅ |
| Deferred foreign keys | ✅ | ✅ |
| `ALTER TABLE`: rename, add and drop columns | — | ✅ |
| Views | ✅ | ✅ |
| Indexes: unique, partial, on expressions | ✅ | ✅ |
| Triggers | — | ✅ |
| Triggers on views (`INSTEAD OF`) | — | — |

| Writing | SQLDB | Turso |
|---|---|---|
| `INSERT`, `UPDATE`, `DELETE` | ✅ | ✅ |
| `OR REPLACE`, `OR IGNORE`, `OR FAIL` | ✅ | ✅ |
| Upsert (`ON CONFLICT … DO UPDATE`) | — | ✅ |
| `RETURNING` | — | ✅ |
| `UPDATE … FROM` | ✅ | ✅ |
| Savepoints | ✅ | ✅ |

| Queries | SQLDB | Turso |
|---|---|---|
| Joins: inner, left, right, full | ✅ | ✅ |
| `FULL JOIN … USING` | ✅ | — |
| `WHERE` after `FULL JOIN` | ✅ | ⚠️ another answer |
| Grouping, `HAVING`, `FILTER` | ✅ | ✅ |
| `DISTINCT` beside an aggregate | ✅ | ✅ |
| `UNION`, `INTERSECT`, `EXCEPT` | ✅ | ✅ |
| Subqueries, `EXISTS`, `IN` | ✅ | ✅ |
| Row values | ✅ | ✅ |
| Common table expressions | ✅ | ✅ |
| Recursive queries | ✅ | ✅ |
| Window functions | — | ✅ |
| Window functions: `lag`, `lead`, `ntile` and frames | — | ✅ |
| An unknown collation is an error | ✅ | ✅ |
| Text that is not UTF-8 is kept | ✅ | ⚠️ another answer |

| Functions | SQLDB | Turso |
|---|---|---|
| Text: `length`, `substr`, `replace`, `trim`, `instr`, `upper` | ✅ | ✅ |
| Numbers: `abs`, `round`, `sign`, `min`, `max` | ✅ | ✅ |
| `coalesce`, `nullif`, `iif`, `typeof`, `quote`, `hex` | ✅ | ✅ |
| `printf` and `format` | ✅ | ✅ |
| `LIKE … ESCAPE` and `GLOB` | ✅ | ✅ |
| Date and time | ✅ | ✅ |
| Maths | ✅ | ✅ |
| JSON | — | ✅ |
| Aggregates with an order (`group_concat(x ORDER BY y)`) | ✅ | — |

| Upkeep and introspection | SQLDB | Turso |
|---|---|---|
| `PRAGMA table_info`, `index_list`, `index_info` | — | ✅ |
| `PRAGMA foreign_key_list` | — | ✅ |
| Pragmas as tables (`pragma_table_info`) | — | ✅ |
| `PRAGMA user_version` | — | ✅ |
| `PRAGMA integrity_check` | — | ✅ |
| `PRAGMA foreign_key_check` | — | ⚠️ another answer |
| `ANALYZE` | — | ✅ |
| `VACUUM` | — | 🧪 behind a flag |
| `REINDEX` | — | ✅ |
| `ATTACH` | — | 🧪 behind a flag |
<!-- /features -->

## 4. Design

| | SQLite | SQLDB | Turso |
|---|---|---|---|
| Written in | C | Rust, `unsafe` forbidden | Rust, with `unsafe` |
| Used from | Nearly every language | Rust | Rust, JavaScript, Python, Go, Java, .NET, partly C |
| Input and output | Synchronous | Synchronous | Asynchronous, `io_uring` on Linux |
| Journal | Rollback or WAL | WAL | WAL, or its own log for concurrent writes |
| Writers at one time | One | One; commits that wait share a sync | Several, with `BEGIN CONCURRENT` |
| Several programs on one file | Yes | Not yet: refused | Experimental |
| Encryption | A paid extension | Planned | Experimental |
| Full-text search | FTS5 | Planned, in FTS5's format | Experimental, in its own format |
| Vectors | By extensions | Planned | Yes |
| Other SQL | — | — | PostgreSQL, experimental |
| State | Decades in use | In development | In production use, before 1.0 |

## 5. What SQL can do to the host

| | SQLite | SQLDB | Turso |
|---|---|---|---|
| Open another file | `ATTACH`, `VACUUM INTO` | Never | `VACUUM INTO`; `ATTACH` behind a flag |
| Load a library | `load_extension()`, if allowed | Never | `load_extension()` |
| Limit on memory by default | None | 256 MiB for each connection | None documented |
| Permission check | An authorizer | A policy, which is also asked about views and `USING` | None documented |

## 6. Defaults

| | SQLite | SQLDB | Turso |
|---|---|---|---|
| Foreign keys | Off | On | Off |
| `NULL` in a `TEXT PRIMARY KEY` | Taken | Refused in new tables | Taken |
| `"nosuch"`, which is no column | The text `nosuch` | An error | The text `nosuch` |
| An unknown `PRAGMA` | Ignored | An error | Ignored |

Everything that SQLDB does unlike SQLite on purpose is in [SPEC](SPEC.md) §2.4, and what
it leaves out for good in [SPEC](SPEC.md) §3.
