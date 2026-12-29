# SQLDB — Specification

What SQLDB does, as seen from outside: files, SQL, guarantees, limits and API.
It describes version 0.1 unless marked **Later**. How it works inside is in
[ARCHITECTURE.md](ARCHITECTURE.md), why it is so in [DECISIONS.md](DECISIONS.md),
and what is built so far in [PLAN.md](PLAN.md).

**Contents:** [1 Scope](#1-scope) · [2 Compatibility](#2-compatibility) ·
[3 Left out](#3-left-out) · [4 SQL](#4-sql) ·
[5 Transactions](#5-transactions) · [6 Security](#6-security) ·
[7 Limits](#7-limits) · [8 Extensions](#8-extensions) · [9 API](#9-api)

---

## 1. Scope

SQLDB is a general-purpose embedded SQL engine for any Rust program: servers,
command-line tools, desktop applications, language runtimes. It reads and writes
SQLite database files.

It belongs to no runtime. The host supplies files, locks, clock, randomness and
limits.

| A server needs | SQLDB provides |
|---|---|
| Many requests reading at once | Readers never wait for the writer (§5.1) |
| Writes from many requests | A fair queue with a time limit, and commits that share a disk sync (§5.3) |
| Old and new version overlapping in a deploy; several worker processes | Several programs on one file (§5.4) |
| Backup without stopping | `backup()` (§9) |
| One bad query must not take the server down | Limits, deadlines, cancelling (§7) |
| Surviving a crash or power cut | Every committed transaction, by default (§5.2) |

**Not provided**

- A C API, or loadable extensions.
- A server, replication, or a network protocol.
- SQLite's bytecode, `EXPLAIN` output, or error text.
- Writing from several machines. That needs a database server.

When requirements conflict, the order is: data safety, security, correct
answers, compatibility, speed, size.

## 2. Compatibility

### 2.1 Files

| File | Read | Write |
|---|---|---|
| WAL mode, UTF-8, schema format 4 | Yes | Yes |
| Rollback-journal mode (what `sqlite3` creates by default) | Yes | Yes: switched to WAL at the first write |
| With a hot rollback journal, left by a crash | After recovery | After recovery |
| `auto_vacuum` or `incremental_vacuum` | Yes | No: `ReadOnlyFormat` |
| Schema formats 1–3 | Yes | No |
| Schema formats above 4 | No | No |
| Any page size, 512–65536; any reserved size that leaves 480 usable bytes | Yes | Yes |
| UTF-16 text | No | No |
| Read version above 2 | No | No |
| Holds virtual tables whose extension is absent | Yes, except those tables | Yes, except those tables and any table with a trigger that uses them |

- New files are WAL, UTF-8, schema format 4, 4096-byte pages, no auto-vacuum.
- **Switching a file to WAL** changes header bytes 18 and 19, as part of the first
  commit, and needs the exclusive lock. If another program has the file open, it
  is a busy error.
- **A hot journal** is rolled back by the rules of the file format, under the
  exclusive lock. A journal that names a super-journal, from a transaction over
  several files, is refused.
- **A read-only connection** never changes a file. If it finds one needing
  recovery that it may not perform, it says so.
- **`auto_vacuum` files** are read-only. The error tells the user how to turn
  `auto_vacuum` off.
- Header bytes 96–99 get one documented SQLite version number, the version whose
  behaviour SQLDB follows. `sqlite_version()` returns the same. `sqldb_version()`
  returns SQLDB's own.

### 2.2 Using a file with other programs

| Situation | Result |
|---|---|
| Nobody has the file open | Any SQLite tool can use it |
| SQLDB has it open, a SQLite tool tries | Refused as locked |
| A SQLite tool has it open, SQLDB tries | A busy error |
| Two programs using SQLDB | Work together, when both ask for sharing (§5.4) |

To look at live data with a SQLite tool, take a `backup()` and open the copy.

**Network drives** are not supported for writing, as their locks often do not
hold. `otf-sqldb-os` does not detect them yet. A host with its own storage must make `lock` fail where locks do not hold.

### 2.3 Types

SQLite's storage classes, column affinity, comparison and sort order are kept
exactly.

- **`STRICT` tables** are fully supported.
- **Ordinary tables** are the default, as in SQLite.
- **Opt-in:** `strict_tables` refuses to create a table that is not
  `STRICT`.

### 2.4 Intended differences from SQLite

| SQLite | Here |
|---|---|
| `PRAGMA table_info` without a name, or `collation_list` with one, gives something or nothing | An error |
| `pragma_table_info` can use a table that `RIGHT` or `FULL JOIN` reads after it | An error |
| A view that makes no sense can hide the columns of others in `table_list` (RESEARCH §1.9) | Only it has none |
| Foreign keys off unless enabled | On. `PRAGMA foreign_keys = OFF` still works, for migrations |
| `"text"` becomes a string when no column has that name | An error naming the column. Accepted only when read from an existing schema |
| An unknown `PRAGMA` is ignored | An error |
| `PRAGMA defer_foreign_keys` outside a transaction does nothing | An error |
| Only the first statement of a text is prepared | An error, unless run as a script |
| A condition or order that cannot matter is not checked: `nosuch AND 0`, `x IN ()`, the order in `EXISTS`, the `ON` of a `LEFT JOIN` that adds nothing to `DISTINCT` | Names and shapes are always checked |
| `COLLATE nosuch` is accepted where nothing is compared | An error |
| Aggregates beside window functions are refused in some sound queries, such as `HAVING` on one inside `OVER` | Accepted |
| An aggregate that is only in the `ORDER BY` of a query without `FROM` is accepted, unless its `WHERE` has an `EXISTS` that becomes a join | An error, as with a `FROM` |
| Two tables of one name in brackets are sometimes refused | An error only where a name could mean either |
| Around a join in brackets that has a name, a column that `NATURAL` or `USING` joined further inside is ambiguous. So is one of brackets within brackets under `FULL JOIN`, and in `UPDATE … FROM` | It is one column, as without the name or the inner brackets |
| A name for a join in brackets changes how `VALUES` with several rows compares: `(VALUES (w.a), (1)) = '1'` | As without the name |
| In the `ORDER BY` of a compound query, `1 IS NOT NULL` means a result written as `1` | Only one written the same way |
| Names of a result can change to `a:1`, `column1` or `_ROWID_`, for joins in brackets and an `ORDER BY` with `COLLATE` after `UNION` | Those that the first `SELECT` gives |
| Before an outer join, `ON` can use a table to its right through the name of a result | An error, as it is by the column's own name |
| An aggregate in `VALUES` with several rows is accepted before `UNION` | An error, as it is alone |
| The permission check is not asked about every column of `USING` | It is |
| Beside `max(DISTINCT x)` or `min(DISTINCT x)`, other columns can be of a row without that value | Of a row that has it |
| A refused column can read as `NULL` | The statement is an error |
| The permission check is not asked about what a generated column reads | It is, when the column is read |
| Names and shapes after `ON CONFLICT … DO UPDATE` are not checked where nothing can conflict, nor for a second clause on one constraint | Always checked |
| A query in `DO UPDATE` that does not depend on the row runs once, also if it reads the table being changed. So three rows that each set `n = (SELECT max(n) FROM t) + 1` add 1 | One that reads the table sees it as the rows before left it. They add 3 |
| Some values that `UPDATE` overwrites, or that have a `FROM` beside them, can be a row value or an aggregate | An error |
| A view's row number can be given a value, which is lost | An error |
| `RETURNING` on a view that no trigger lets you write to is accepted, and does nothing | An error |
| `RETURNING` of an `INSERT` into a view can show a value as `1.0` and calculate with it as `1`, or find that it is not `IN` a list that has it | It calculates with what it shows |
| `INSTEAD OF UPDATE OF` a column that the view does not have is accepted, and never runs | An error |
| The alias of a view that is written to is unknown in `WHERE` | Known |
| A trigger for `UPDATE OF` a column that is not there is accepted, and never runs | An error |
| A table with a stored generated column that needs its own value can be made. No row can be put into it, but that column can be read | An error naming the column |
| `ADD COLUMN` of a generated column with `REFERENCES` leaves rows without their parent | An error if the column is not `NULL` in some row |
| Where a foreign key would change a generated column, no key of the parent can be changed or deleted | An error if a row refers to that key |
| A foreign key that a trigger keeps from acting, or whose row a `BEFORE` trigger changes, can fail though no key is broken, as SQLite counts them | It fails if a row is left without its parent |
| A row that a trigger does not let go is overwritten by `REPLACE`, if the conflict is about the key of a `WITHOUT ROWID` table | An error, as for any other key |
| A trigger may not delete from a table while `UPDATE OR REPLACE` replaces a row of it | It may |
| `total_changes()` counts what triggers did in a statement that was undone | Only what stays |
| `changes()` after `DROP TABLE` can be the number of rows that others could refer to | Only `INSERT`, `UPDATE` and `DELETE` change it |
| Statistics tables other than `sqlite_stat1` can be written to | An error (§6.2) |
| Whether `1` is read as `1.0` where another part of a compound query has reals depends on the plan | It stays `1` |
| Whether a column of a compound query is compared as text or as a number, where its parts differ in affinity, depends on the plan | It has no affinity, whatever the plan |
| Beside an aggregate over no rows, a column of a view that is a constant can keep that value | `NULL` |
| What an expression reads of a table that the same `UPDATE` changes, or an action of a foreign key does, depends on how far it has come | What was there before the statement |
| Whether a query in `RETURNING` sees what an action of a foreign key changes in another table depends on the plan | One that does not depend on the row runs once, for the first row |
| Where several keys lead from one column to one row, and one says `RESTRICT`, another can still act first | `RESTRICT` fails |
| Foreign keys can act through at most 1000 rows, one after another | No such limit |
| A foreign key that makes no sense, as without a unique key to refer to, is also an error for some statements that need not look at it | An error where it has to be looked at |
| In a `STRICT` table a row that is ignored for its row number may have a value of a wrong type | An error |
| Without a free row number, `AUTOINCREMENT` undoes the whole transaction | Only the statement |
| A replaced row's foreign keys can damage the indexes of the row that replaces it (RESEARCH §1.8) | Its foreign keys are checked, and its indexes are right |
| `asinh`, `acosh` and `atanh` are those of the C library | Those of Rust; the last digits can differ |
| `NULL` allowed in most primary keys | Refused in tables SQLDB creates, whose stored SQL says `NOT NULL` for it; kept for existing ones |
| `DROP NOT NULL` works on a column of the primary key | An error |
| `ALTER TABLE` can change what a name in a view or trigger stands for, or break one, such as a trigger that gives the dropped column a value | An error that names the view or trigger |
| `ALTER TABLE` works beside a trigger that inserts a wrong number of values | An error that names the trigger, which has to be put right or dropped first |
| `ALTER TABLE` works while a deferred foreign key of the table, or to it, is broken | An error. One mended since is no hindrance, unless `ROLLBACK TO` could break it again |
| Of several rows that refer to one, a foreign key acts on that with the lowest number first, if a trigger can see it | In the order of the index that finds them; none is promised |
| `INSERT OR REPLACE … SELECT` can read rows that its own delete triggers add | Only those that were there before the statement |
| `integrity_check` names a row by how many came before it, and can stay silent about an index out of order and an integer that a `REAL` column cannot hold exactly | By its row number, if it has one; both are reported |
| `integrity_check` can skip the freelist and unused pages when there is a view (RESEARCH §1.5) | Always checked |
| `integrity_check(0)` means 100 problems | An error |
| A wrong JSON path is an error only where something is on the way to the wrong part | Always an error |
| `json_each` and `json_tree` without JSON find nothing | An error |
| `PRAGMA busy_timeout = N` gives a row, and takes what is no number, or below 0, as 0 | No row, as for any setting. Those are errors |
| JSONB is checked only as far as it is read | All of it, before it is used |
| JSONB that `jsonb_set` and the like have changed can have larger headers than it needs | The smallest, so equal JSON changed in different ways is mostly equal as JSONB |
| `json_error_position` counts from where its reader stopped, such as the start of an array that ends wrongly | From the value or sign that is wrong; 0 means the same in both |
| In a query with `GROUP BY`, the value of a `json_each` row is a text to `json_group_array` | JSON, as without `GROUP BY` |
| The hidden columns `json` and `root`, and `rowid`, of `json_each` and `json_tree` can be read | They are not there |
| The definition of a table made from a query is stored over several lines if it is long | Always on one line, with every name in quotes |
| The distance of a frame that is not constant, such as `ROWS abs(1) PRECEDING`, is an error only if there are rows | Always an error |
| JSON from a window function is a text to `json_array` if the query has another window before it | JSON |
| `nth_value` with a place that is no positive integer is an error only for a row whose frame has something left after `EXCLUDE` | Always an error |
| A sum over a frame that an infinity has left is `NULL` from then on, unless the window has an `EXCLUDE` | The sum of what is in the frame |
| `json_type` of JSON that has just been made can depend on what is remembered of it, for a hexadecimal number of 64 bits or more | As for the same text |

Any other difference is a bug. Anything unsupported is an error that names it;
nothing is accepted and then ignored, with one exception: `PRAGMA foreign_keys = …`
within a transaction or savepoint does nothing, as in SQLite (D23). Reading it back
says what holds.

## 3. Left out

Each of these is an error that names it.

| Left out | Instead |
|---|---|
| Journal modes `DELETE`, `TRUNCATE`, `PERSIST`, `MEMORY`, `OFF` | WAL |
| `ATTACH`, `DETACH` | Another connection. The error has a code of its own, `Attach` |
| `VACUUM INTO` | `backup()`, to a writer the host opened (§9) |
| `load_extension()` | Extensions built in (§8) |
| `writable_schema` | — |
| UTF-16 databases and functions | UTF-8 |
| Shared-cache mode, `read_uncommitted` | Readers and the writer do not block each other (§5.1) |
| Memory-mapped database files | The page cache |
| FTS3 and FTS4 | FTS5 (§8) |
| Reading or writing `sqlite_stat2`, `sqlite_stat3` | `sqlite_stat1`; `sqlite_stat4` later |
| Temporary files | Temporary data in memory, within the limit (§7) |
| `soundex()`, `sqlite_offset()`, compile-option functions, deprecated pragmas | — |

## 4. SQL

**Must** is part of version 0.1. **Later** is reserved: it gets a clear error until
it is built.

A NUL character anywhere in the text of a statement is an error. SQLite takes it for
the end of the text and ignores the rest. Values bound to parameters may hold one.

### 4.1 Statements

| Area | Must | Later |
|---|---|---|
| Tables | `CREATE`/`DROP TABLE`, `IF [NOT] EXISTS`, `AS SELECT`, `STRICT`, `WITHOUT ROWID`, `AUTOINCREMENT`, `TEMP` | |
| `ALTER TABLE` | `RENAME TO`, `RENAME COLUMN`, `ADD COLUMN`, `DROP COLUMN`, `ALTER COLUMN … SET/DROP NOT NULL`, `ADD … CHECK`, `DROP CONSTRAINT` | |
| Constraints | `PRIMARY KEY`, `UNIQUE`, `NOT NULL`, `CHECK`, `DEFAULT`, `COLLATE`, `ON CONFLICT`; foreign keys with every action, composite and deferred | |
| Columns | Generated, stored and virtual | |
| Indexes | Unique, multi-column, `DESC`, partial, on expressions; `REINDEX` | |
| Views | `CREATE`/`DROP VIEW`, `INSTEAD OF` triggers | |
| Triggers | `BEFORE`, `AFTER`, `UPDATE OF`, `WHEN`, `RAISE`, recursive when enabled | |
| Writing | `INSERT`, `REPLACE`, `OR …`, upsert with several targets, `UPDATE … FROM`, `DELETE`, `RETURNING`, row values | |
| Transactions | `BEGIN DEFERRED/IMMEDIATE/EXCLUSIVE`, `COMMIT`, `ROLLBACK`, savepoints | `BEGIN CONCURRENT` (§5.5) |
| Upkeep | `VACUUM` in place, `ANALYZE`, `PRAGMA optimize`, `EXPLAIN QUERY PLAN` | `EXPLAIN` (our own format) |
| Virtual tables | `CREATE VIRTUAL TABLE` for built-in extensions | |

### 4.2 Queries

Every join (inner, left, right, full, cross, natural, `USING`); subqueries,
correlated ones included; `EXISTS`, `IN`; `GROUP BY`, `HAVING`, `DISTINCT`;
`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`; `ORDER BY` with `NULLS FIRST/LAST`;
`LIMIT`, `OFFSET`; `VALUES`; common table expressions, recursive and with
`MATERIALIZED` hints; window functions with every frame type, `EXCLUDE`,
`FILTER` and named windows. All **Must**.

### 4.3 Functions

| Group | Must |
|---|---|
| Core | `abs`, `changes`, `char`, `coalesce`, `concat`, `concat_ws`, `format`/`printf`, `glob`, `hex`, `if`/`iif`, `ifnull`, `instr`, `last_insert_rowid`, `length`, `like`, `likelihood`/`likely`/`unlikely`, `lower`, `ltrim`, `max`, `min`, `nullif`, `octet_length`, `quote`, `random`, `randomblob`, `replace`, `round`, `rtrim`, `sign`, `sqlite_version`, `substr`/`substring`, `total_changes`, `trim`, `typeof`, `unhex`, `unicode`, `unistr`, `unistr_quote`, `upper`, `zeroblob` |
| Date and time | `date`, `time`, `datetime`, `julianday`, `unixepoch`, `strftime`, `timediff`, with every modifier |
| Aggregate | `avg`, `count`, `group_concat`/`string_agg`, `max`, `min`, `sum`, `total`, with `DISTINCT` and `ORDER BY` inside |
| Window | `row_number`, `rank`, `dense_rank`, `percent_rank`, `cume_dist`, `ntile`, `lag`, `lead`, `first_value`, `last_value`, `nth_value` |
| Maths | The set in SQLite's `lang_mathfunc` |
| JSON | All `json_*` and `jsonb_*` functions, `->`, `->>`, `json_each`, `json_tree`, JSON5 input |

The host gives the clock, the time zone and the randomness (`Options::host`). Without
one of its own, `random()` and `randomblob()` are not made for secrets, and
`'localtime'` and `'utc'` are errors (D22). `lower()`,
`upper()`, `NOCASE` and `LIKE` fold ASCII only, as in SQLite; full Unicode
folding would change indexes on disk, so it comes as an extension.

### 4.4 Pragmas

- **Schema:** `table_info`, `table_xinfo`, `table_list`, `index_list`,
  `index_info`, `index_xinfo`, `foreign_key_list`, `function_list`,
  `collation_list`, `pragma_list`, `database_list`; also as `pragma_*` table
  functions, which Kysely uses. There the name can be a value of a table before it.
  `file` in `database_list` is always empty, as the engine knows no path (§2.4 has
  what else differs).
- **Checks:** `integrity_check`, `quick_check`, `foreign_key_check` (§4.5).
- **Settings:** `foreign_keys`, `defer_foreign_keys`, `recursive_triggers`,
  `busy_timeout`, `cache_size`, `synchronous` (`FULL`, `NORMAL`), `query_only`,
  `secure_delete`, `ignore_check_constraints`.
- **File:** `user_version`, `application_id`, `page_size` (new files),
  `page_count`, `freelist_count`, `max_page_count`, `schema_version` and
  `data_version` (read), `encoding` (read), `wal_checkpoint`,
  `wal_autocheckpoint`, `journal_mode` (answers `wal`).
- **Upkeep:** `optimize`, `analysis_limit`.

`synchronous = OFF` is refused except for in-memory databases, because a power
cut can then corrupt the file.

### 4.5 Checks

| Pragma | Finds |
|---|---|
| `integrity_check` | Damaged, lost and doubly used pages; rows and index entries out of order; rows without their index entry, and entries without a row; equal entries in a unique index; values that `NOT NULL`, `CHECK`, `STRICT` or a column's type rule out |
| `quick_check` | The same, but not whether each row's entries are in the indexes. The number of entries is still compared |
| `foreign_key_check` | Rows whose foreign key refers to nothing: the table, the row number, the table referred to, and which key |

- The first two give one line for each problem, or `ok`. They stop at 100 problems, or
  at the number given: `integrity_check(10)`.
- With the name of a table, they check only that table and its indexes.
- Damage is an answer, not an error, even where the schema cannot be read. A table that
  cannot be checked, as when its `CHECK` calls an unknown function, is a line too.
- Broken foreign keys are no damage: only `foreign_key_check` finds them.
- They see what the transaction has changed so far. They count towards the limits of §7
  and can be cancelled. The permission check is asked about the pragma, and `ReadOnly`
  allows it.
- They are not tables: there is no `pragma_integrity_check`.

## 5. Transactions

### 5.1 Isolation

- Many readers, and one commit at a time. A reader sees the database as it was
  when its transaction began. Readers and the writer do not block each other.
- A reader that tries to write after another writer committed gets
  `BusySnapshot` at once. Waiting could not help; it must start again.
- Waiting for the writer is in arrival order within a program, and by retrying
  between programs, up to `busy_timeout`.

### 5.2 Durability

| `synchronous` | After a power cut |
|---|---|
| `FULL` (default) | Every transaction whose `COMMIT` returned is there |
| `NORMAL` | The last few may be missing. The database is intact |

If a sync fails, the commit gives `Io` and the database stops: every later write, on any
of its connections, gives `Stopped`, and `db.is_stopped()` says so. Trying again cannot
help, as the system may have dropped what it could not write. Reading goes on, from the
last commit that was synced. To write again, drop the `Database` with its connections and
open it anew; that recovers it. A write that fails without a failed sync stops nothing.

### 5.3 Group commit

Commits that are waiting at the same time share one disk sync. `COMMIT` still
returns only after a sync that covers it, and readers see a commit only once it
is synced. If that sync fails, every commit it covered fails. Like any commit
whose sync failed, it can still be there when the database is opened again.

### 5.4 Several programs

- Off unless asked for with `sharing: true`. Without it, a second program gets a
  busy error at once.
- With it, programs using SQLDB on the same machine read and write one file.
  A program that dies releases its locks.
- SQLite tools stay locked out. Most wait about 10 seconds and then report
  "locking protocol". On Windows, one that opens the file meanwhile reports
  "disk I/O error", as a lock there also keeps others from reading. For the same
  reason the file cannot be copied there while it is open.
- A host must not open the database's files itself while a connection is open: on
  POSIX systems, closing any handle to a file drops its locks. Opening it again
  through `otf-sqldb-os` is safe, and a busy error.
- A program that ignores locks, or opens the file as `immutable`, cannot be kept
  out.

### 5.5 Concurrent write transactions (Later)

`BEGIN CONCURRENT` starts a write transaction without waiting for others. It is
serializable: if a page it read or changed was changed by a transaction that
committed meanwhile, `COMMIT` fails with `BusySnapshot`, and the application runs
it again. Transactions on unrelated rows can conflict when the rows share a page.
Schema changes and `VACUUM` run alone. `BEGIN` behaves as in SQLite.

## 6. Security

### 6.1 Threats

| # | Attacker | Must hold |
|---|---|---|
| T1 | **Controls the SQL** (injection, or an app that runs users' queries) | No crash. No file, network or process access. Cannot exceed the limits. Cannot corrupt the file |
| T2 | **Controls the file** (an upload, or a file another user can write) | No crash, hang or out-of-bounds read. No code runs on opening. Damage is reported |
| T3 | **Both at once** | The same as T1 and T2 |
| T4 | **Another program** changes the file while it is open | No crash. Damage is detected where checks allow |
| T5 | **Steals the disk** | With page encryption: learns sizes and access patterns, not content |

Not covered: an attacker inside the host process; a disk that lies about syncing;
someone who swaps in an older copy of an encrypted file; timing attacks.

### 6.2 Guarantees

1. **No way to open a file.** The engine receives handles, never paths. SQL that
   would need another file is an error.
2. **No `unsafe`** in any SQLDB crate.
3. **No panic from input.** Hostile SQL, or a hostile file, is an error.
4. **No unbounded nesting.** One counter covers expressions, subqueries, CTEs,
   views, generated columns and `COLLATE` chains (§7).
5. **Nothing in a file is trusted.** Damage is reported as `Corrupt`.
6. **A schema is data, not code.** Views, triggers, defaults, checks, generated
   columns and indexes can call only built-in functions without side effects. A
   function the host adds is unavailable to them unless the host marks it safe.
7. **SQL cannot corrupt the file.** The schema table and an extension's own
   tables are protected. `sqlite_sequence` and `sqlite_stat1` can be written to,
   so that a dump can be restored: a wrong value there changes the next row
   numbers, or the speed of a query, and never its result.
8. **No leftover memory** is ever returned as data.
9. **Errors do not leak values.** They name tables, columns and constraints. The
   offending value is a separate field, for the host to use or drop.
10. **Permissions.** The host can supply a policy deciding, per connection, which
    statements, tables, columns, functions and pragmas are allowed. It covers
    every column reference, in views, triggers and `USING` too, and says which
    of them a question comes from. What a statement only maintains, such as
    indexes and checks, is not asked about. Ready-made: `ReadOnly`, which allows
    queries, transactions and pragmas that only read, and `NoSchemaChanges`.

### 6.3 Encryption

Optional, and experimental until its format has been reviewed from outside.

- AES-256-GCM on every page, in the database and the WAL alike. A changed or
  moved page is an error.
- The caller supplies the key. Each file uses its own key derived from it.
- After a set number of page writes the engine asks for a new key.
- SQLite tools cannot open an encrypted file.

A separate checksum option adds 8 bytes to each page in SQLite's `cksumvfs`
format, to detect failing disks.

## 7. Limits

All are per connection. SQL cannot raise them. SQLite's are the defaults of 3.55.

| Limit | Default | `untrusted` preset | SQLite's default |
|---|---:|---:|---:|
| Statement text | 8 MiB ¹ | 100 kB | 1 GB |
| String, blob or row | 256 MiB ² | 1 MB | 1 GB |
| Nesting, all kinds together | 1,000 ³ | 100 | 1,000 for expressions, 2,500 for the parser |
| Terms in a compound `SELECT` | 500 | 10 | 500 |
| CTEs in a statement | 500 ⁴ | 10 | 50,000 |
| Tables in a join | 64 | 8 | 64 |
| Columns | 2,000 | 100 | 2,000 |
| Tables, queries and expressions in a statement, with those of its views | 1,000,000 ⁸ | 25,000 | none |
| Function arguments | 1,000 | 8 | 1,000 |
| Parameters | 32,766 | 100 | 32,766 |
| `LIKE`/`GLOB` pattern | 50 kB | 50 B | 50 kB |
| Trigger depth | 100 ⁵ | 10 | 1,000 |
| Statements in a trigger | none, but for its text | the same | 65,000 |
| Objects in the schema | 100,000 ⁶ | 100 | 10,000,000 |
| Program instructions | 10,000,000 ⁷ | 25,000 | 250,000,000 |
| Working memory per connection | 256 MiB ⁸ | 16 MiB | none |
| Instructions run per statement | none | host's choice | none |
| Time per statement | none | host's choice | none |
| Attached databases | 0 ⁹ | 0 | 10 |
| Nesting of JSON, fixed | 1,000 | 1,000 | 1,000 |
| Depth of a B-tree, fixed | 20 | 20 | 20 |

Where ours is lower, this is why:

1. **Statement text:** the tree made from it takes memory that working memory does not
   count, so its size is what limits that.
2. **String, blob or row:** a statement has to hold it, and may hold no more than its
   working memory.
3. **Nesting:** SQLite counts expressions and its parser's stack apart. Ours is one
   count for expressions, brackets, subqueries, CTEs and views, so that nothing nested
   goes uncounted (§6). A mix of them reaches it sooner.
4. **CTEs:** each can use the one before it, so a long chain is a deep query. SQLite
   counts them after copying them to where they are used; ours counts those written, and
   the copies count towards the limit for tables, queries and expressions.
5. **Trigger depth:** each level can multiply the work of the one above, and a chain
   this deep is nearly always one without an end. Rows that foreign keys change in turn
   are not counted: there, only memory is the limit, where SQLite stops at 1,000.
6. **Objects in the schema:** the whole schema is read and kept in memory, which working
   memory does not count.
7. **Program instructions:** the program is built whole before it runs, in memory that
   working memory does not count.
8. **Where SQLite has none:** a short and legal statement can otherwise use all the
   memory there is.
9. **Attached databases:** SQL never opens another file (§6).

More about them:

- The `untrusted` preset starts from SQLite's own high-security suggestions,
  loosened where those would refuse ordinary queries.
- **Memory** covers the values a statement holds, sorts, hash tables, temporary
  tables, materialised results and recursive CTEs. Exceeding it fails the statement, not the process.
- **Cancelling and deadlines** are checked after every so much work, and inside
  long operations such as `integrity_check`, large sorts and pattern matching.

## 8. Extensions

An extension is a Rust crate the host registers when it opens a connection. SQL
can use only what is registered. Nothing is ever loaded from a file.

| Kind | Example |
|---|---|
| Scalar, aggregate and window functions | `uuid7()`, decimal arithmetic |
| Collations | Unicode order |
| Table functions | `generate_series` |
| Virtual tables, with storage of their own | FTS5, R-Tree, vectors |
| Page codecs | Encryption, checksums |

- **An extension declares** whether it is deterministic, whether a schema may
  call it, and which tables it owns. Only deterministic functions may be used in
  indexes and generated columns.
- **Its data lives in ordinary tables,** so transactions, recovery, limits,
  encryption and backup cover it.
- **It shares the connection's budget** for memory and time, and has no file
  access.

**Full-text search (Later)** follows SQLite's FTS5, on-disk structures included,
so existing search tables work in both: tokenisers `unicode61`, `ascii`, `porter`
and `trigram`; `bm25`, `highlight`, `snippet`; external-content tables.

## 9. API

```rust
let db = Database::open(storage, Options::default())?;
let mut conn = db.connect();

conn.execute("INSERT INTO users (name) VALUES (?1)", &params!["Ada"])?;

let mut rows = conn.query("SELECT id, name FROM users WHERE id > ?1", &params![0])?;
while let Some(row) = rows.next()? {
    let name: &str = row.get(1)?;
}
drop(rows);

let mut tx = conn.begin(Mode::Write)?;   // BEGIN IMMEDIATE; dropping it rolls back
tx.execute("DELETE FROM users", &[])?;
tx.commit()?;
```

- `execute` and `query` take one statement. `execute_script` takes several, without
  parameters, and stops at the first that fails.
- A statement with `RETURNING` goes to `query`, and `execute` refuses it. All is
  written, and outside a transaction committed, before the first row is given. Each row
  is as it was just written, or before it was deleted. A query in `RETURNING` that reads
  the table being changed sees it as it is after that row. Rows that were ignored or
  replaced are not given.
- `row.get` converts nothing that could lose something: a text is no number, and
  `NULL` needs an `Option`.
- The rows of a query outside a transaction are of the moment it was asked. Others can
  write meanwhile.
- A statement that fails leaves nothing behind, and its transaction goes on, unless
  `ON CONFLICT` says otherwise.
- A `COMMIT` that finds a deferred foreign key broken fails, and the transaction stays
  open.
- `conn.interrupt_handle()` cancels from another thread.
- `db.backup(&mut writer)` streams a consistent copy, WAL included, while others
  read and write.
- `Options`: limits, policy, host, codec, extensions, `strict_tables`, `read_only`,
  cache size, `busy_timeout`.
- **Errors** carry a stable code (`UniqueViolation`, `Busy`, `BusySnapshot`,
  `Corrupt`, `Stopped`, `LimitExceeded`, `Unsupported`, `Attach`, …), the table,
  columns and constraint as fields, and the position in the SQL.
