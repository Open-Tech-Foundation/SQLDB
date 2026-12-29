# SQLDB — Research

What we learned from SQLite, Turso and edb, with sources. Evidence only: the
choices drawn from it are in [DECISIONS.md](DECISIONS.md).

---

## 1. SQLite

### 1.1 Security history

Each becomes a regression test on the day the code it concerns is written. They are in
`crates/otf-sqldb/tests/security.rs`.

| CVE | What happened in SQLite | What prevents it here |
|---|---|---|
| 2026-119371 | Tens of thousands of chained CTEs overflowed the stack; the depth limit did not count them | One nesting counter; no recursion |
| 2026-119376 | The same, with 175,000 chained `COLLATE` | The same |
| 2026-119591 | *Freeing* a deep expression overflowed the stack | Trees are arrays; freeing is flat |
| 2026-119375 | A WAL with a smaller page size exposed old memory | WAL page size must equal the database's; buffers are zeroed |
| 2026-119377 | The permission check covered only the first table of a `USING` column | Checked after resolving, for every source |
| 2025-3277 | Integer overflow computing the size of `concat_ws()` | Checked arithmetic; limits applied before allocating |
| 2025-7709, 2026-119373, -119374 | FTS5 wrote past buffers on a damaged index | Safe Rust; extension data is untrusted too |
| 2026-119378 | R-Tree reused freed memory after its own tables were altered | Extension tables are protected |

Those that are memory errors in C would, at worst, be errors or panics in safe
Rust. A panic is still a bug here: see SPEC §6.2.

### 1.2 The WAL-reset bug

Present in every release from 3.7.0 (2010) to 3.51.2 (January 2026). A checkpoint
that started while another connection restarted the WAL could mark new frames as
already copied. A later checkpoint then skipped them, and the database was
corrupt. The developers could not reproduce it without special test code.

### 1.3 Testing

SQLite has about 590 lines of test for each line of code, four independent
harnesses, and a fuzzer that changes SQL and file together. Its maintainers
now spend most testing time on fuzzing, which they credit for its resistance to
hostile input.

### 1.4 Locking SQLite out with safe locks

A prototype on Linux, against SQLite 3.46.1: two processes each held a shared
lock on the database and on an emptied `-shm` file. SQLite was refused reading,
writing, checkpointing and leaving WAL mode; the files did not change; and it was
still refused after one of the two processes was killed. Most refusals took about
10 seconds. macOS and Windows are untested.

An exclusive lock on the database alone, as SQLDB takes while it does not share,
is enough: `referee/tests/lock.rs` holds the case, for files in both modes, and
runs on all three systems.

### 1.5 A view can make `integrity_check` partial

Found while comparing our check with SQLite's, on 3.46.1 and 3.55.0. The pragma
hands its checker a list of root pages in which a leading 0 means "only these
tables". A view's root page is 0. When the order of the schema's hash table puts
a view first, the checker skips the freelist, unused pages and the pointer map,
and answers `ok` for a file where they are damaged. Dropping the view brings the
report back. SQLDB always checks the whole file;
`a_view_does_not_make_the_check_partial` in `referee/tests/check.rs` holds the
case.

### 1.6 Columns beside `max(DISTINCT …)`

SQLite promises that a plain column beside one `min` or `max` is of a row that holds
that value. With `DISTINCT` it can be of another row: a value seen before skips the
aggregate, and with it the flag that says whether the row is the best so far, which
keeps its last state. On 3.46.1 and 3.55.0, `max(DISTINCT a), n` over the rows (1, 1),
(3, 2), (1, 3) gives 3 and 3, not 3 and 2.
`columns_beside_an_aggregate_are_of_its_row` in
`crates/otf-sqldb-engine/tests/run.rs` holds the case.

### 1.7 Answers that depend on the plan

Found by `tsr referee:results` on 3.55.0. SQL leaves these open, or SQLite is at odds
with itself, so the random queries avoid them. SPEC §2.4 says what SQLDB does.

- `SELECT * FROM (SELECT 1 UNION ALL SELECT CAST(2 AS REAL))` gives 1.0 and 2.0. With
  `VALUES (1), (CAST(2 AS REAL))` in the brackets it gives 1 and 2.0. A stored row is
  read with the affinity of its column, and one that is passed on is not.
- `x > 2`, where `x` is a column of a compound query whose parts have different
  affinities, compares as text or as a number, by whether the condition was moved into
  the parts.
- `SELECT v.k, (SELECT count(v.k) FROM t) FROM v` without a row in the view `v` gives
  `k` its value if it is a constant there, and `NULL` if it is a column.
- Of values that are equal and differ, `UNION` shows the last, and `INTERSECT`
  and `EXCEPT` the first, but after `UNION ALL` an `ORDER BY` changes that: `SELECT 1 UNION ALL SELECT
  1.0 UNION SELECT 2` begins with 1.0, and with `ORDER BY 1` with 1.

### 1.8 A replaced row and its foreign keys can damage the database

Found by `tsr referee:writes`, on 3.46.1 and 3.55.0. An `UPDATE` that replaces another
row calculates its new row first. If a foreign key then changes the updated row, as it
refers to the one that went, the old values are written back and the wrong index
entries are removed:

```sql
PRAGMA foreign_keys = ON;
CREATE TABLE p(id INTEGER PRIMARY KEY, a UNIQUE ON CONFLICT REPLACE,
               b REFERENCES p(id) ON DELETE SET NULL);
CREATE INDEX pb ON p(b);
INSERT INTO p VALUES (1, 1, NULL), (2, 2, 1);
UPDATE p SET a = 3;
```

This leaves the row (2, 3, 1), which refers to a row that is gone, and
`integrity_check` says that a row is missing from the index `pb`. SQLDB says `FOREIGN
KEY constraint failed` and changes nothing.

### 1.9 One broken view hides the columns of the others

Found by `tsr referee:results`, on 3.46.1 and 3.55.0. `PRAGMA table_list` first works
out the columns of each view, but tries the first one it cannot read again and again
until it has no tries left:

```sql
CREATE TABLE t(a, b);
CREATE VIEW good AS SELECT a, b FROM t;
CREATE VIEW bad AS SELECT * FROM nosuch;
SELECT name, ncol FROM pragma_table_list WHERE type = 'view';
```

This says that `good` has 0 columns. SQLDB says 2.

### 1.10 A condition on a row value and a subquery that groups

SQLite 3.46.1 and 3.55.0 leave out a row for which the condition is true:

```sql
CREATE TABLE q(a TEXT, b TEXT COLLATE nocase, d TEXT);
INSERT INTO q VALUES ('1', 'a', 0);
SELECT (n.d, 'A') = (SELECT count(*), n.b WHERE n.a = n.b) FROM q n;       -- 1
SELECT 1 FROM q n WHERE (n.d, 'A') = (SELECT count(*), n.b WHERE n.a = n.b); -- no row
```

With a `+` before the condition the row is there. SQLDB gives it in both cases.

### 1.11 An index with a generated column and a row that refers to itself

SQLite 3.55.0 refuses an update that changes nothing. 3.46.1 does not:

```sql
PRAGMA foreign_keys = ON;
CREATE TABLE c(id INTEGER PRIMARY KEY, a, g AS (a), p INT REFERENCES c(id));
CREATE INDEX i ON c(p, g);
INSERT INTO c(id, a, p) VALUES (1, 2, 1), (2, 3, 1);
UPDATE c SET id = 1 WHERE id = 1;  -- FOREIGN KEY constraint failed
```

It needs the index with the generated column, a row that refers to itself, and another
that refers to it. SQLDB accepts it.

### 1.12 A sum over a frame that an infinity has left

SQLite 3.46.1 and 3.55.0 take a value that leaves the frame out of the sum again, and
infinity less infinity is no number. Asked to exclude nothing, they add each frame up
anew, and the same query has another result:

```sql
CREATE TABLE t(i INTEGER PRIMARY KEY, x);
INSERT INTO t VALUES (1, -9e999), (2, 2.0), (3, 3.0);
SELECT sum(x) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM t;
-- -Inf, NULL, NULL
SELECT sum(x) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING
  EXCLUDE NO OTHERS) FROM t;
-- -Inf, 5.0, 3.0
```

SQLDB has the second result for both.

### 1.13 A frame that starts further on, with a `FILTER`

SQLite 3.55.0 leaves out rows that are in the frame. 3.46.1 does not:

```sql
CREATE TABLE t(i INTEGER PRIMARY KEY, x);
INSERT INTO t VALUES (1, 0), (2, 2), (3, 3), (4, 4);
SELECT group_concat(x) FILTER (WHERE x) OVER (ORDER BY i
  ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING) FROM t;
-- 3,4 and 3,4 and 4 and NULL, but the first should be 2,3,4
```

It keeps as many rows out of the aggregate as the frame is ahead (`regSkipStep`), but
does not count those that the filter refuses, so the next one is lost in their place.
SQLDB gives the right rows.

## 2. Group commit

Measured on SQLite 3.46.1 with `synchronous = FULL`, one row per commit, using
`bench/group_commit.py` on an NVMe disk. The grouped column imitates group commit
with one writer thread that commits all waiting requests together:

| Clients | One sync per commit | Grouped |
|---:|---:|---:|
| 1 | 245/s | 341/s |
| 8 | 412/s | 1,567/s |
| 32 | 422/s | 4,712/s |

With each transaction held open for 5 ms by the application, 8 clients managed
120 transactions a second. Group commit does not help there; overlapping write
transactions do.

SQLDB's storage beside SQLite 3.55.0 as bundled in the referee, with
`bench/storage.sh` on an NVMe disk, 2026-12-23. The machine was in use (load 2 to 7 on
12 cores), so the ratios mean more than the numbers. Each figure is the middle of
five runs, the engines taking turns. SQLDB has no SQL yet, and SQLite also runs a
prepared statement per row.

| Per second | SQLite | SQLDB | Ratio |
|---|---:|---:|---:|
| Commits of one row, 1 client | 205 | 226 | 1.1 |
| Commits of one row, 8 clients | 190 | 1,489 | 7.8 |
| Commits of one row, 32 clients | 85 | 6,462 | 76 |
| 100,000 rows in one commit, in order | 1,376,120 | 659,340 | 0.5 |
| 100,000 rows in one commit, random order | 201,032 | 83,589 | 0.4 |

Rows in random order: one in five fills its page, whose entries are then shared
out with its neighbours'. That takes about half the time without the cache's
limit, and more than half of it goes into writing the page above anew.

Queries whose speed depends on the planner, with `bench/planner.sh`, 2026-12-29: before
and after it learned covering indexes, those on expressions and of only some rows,
`OR` over several, those made for a join, and groups in the order of an index. 100,000
users and 300,000 orders, all in the cache, each query prepared afresh. The machine was in use
(load 10 on 12 cores), and the two versions ran one after the other, so the ratios to
SQLite, each from its own run, mean more than the numbers.

| Times per second | Before | After | SQLite | Ratio before | Ratio after |
|---|---:|---:|---:|---:|---:|
| A row by its id | 53,942 | 42,910 | 111,241 | 0.51 | 0.39 |
| Ids from a list | 40,803 | 34,768 | 74,531 | 0.59 | 0.47 |
| An index range, only its columns | 142 | 532 | 4,669 | 0.03 | 0.11 |
| An index range, other columns | 120 | 174 | 902 | 0.21 | 0.19 |
| The first of an order | 32,191 | 47,200 | 97,847 | 0.48 | 0.48 |
| The least and the greatest | 54,519 | 47,403 | 98,148 | 0.59 | 0.48 |
| How many | 56 | 16,410 | 45,908 | 0.001 | 0.36 |
| How many of each | 23 | 38 | 237 | 0.11 | 0.16 |
| Each once | 26 | 56 | 401 | 0.08 | 0.14 |
| All rows, added up | 16 | 28 | 169 | 0.11 | 0.17 |
| One or the other | 23 | 28,534 | 80,981 | <0.001 | 0.35 |
| An index of an expression | 25 | 29,412 | 88,723 | <0.001 | 0.33 |
| A partial index | 11 | 36,993 | 89,307 | <0.001 | 0.41 |
| A join by an index | 2 | 15 | 85 | 0.03 | 0.17 |
| A join of a few rows | 26,355 | 20,840 | 72,992 | 0.37 | 0.29 |
| A join without an index | 1 | 219 | 986 | 0.001 | 0.22 |
| A subquery for each row | 93 | 225 | 1,841 | 0.06 | 0.12 |

- The index range used its index before too. It was slow because each row was also
  fetched from the table, though the entry had all that was needed, and because each
  row cost too much: pages parsed again, values copied, conditions asked twice.
- A lookup of one row became slower: to weigh indexes on expressions takes about 2.5 µs
  for each statement on a table that has one, and 0.5 µs on others.
- What is left of the difference is mostly the cost of a row, not the way to it.

## 3. Concurrent writes

| | By page (SQLite's `begin-concurrent` branch) | By row (Turso) |
|---|---|---|
| Changes are kept | As private copies of pages | As row versions in memory |
| Files | The database and a standard WAL | The database, a WAL and a separate log SQLite cannot read |
| Conflict | Two transactions touched the same page | Two transactions changed the same row |
| Extra code | Modest: the WAL and recovery stay as they are | Large: Turso's is about 52,800 lines, 25,000 of them tests |
| Main weakness | False conflicts between unrelated rows on one page | Memory use, a second recovery path, weaker isolation |

Turso documents that under its snapshot isolation a parent row's delete and a
child's insert can both commit, leaving a broken foreign key.

SQLite has not released its version: it is on a branch, and the current
documentation does not mention it.

## 4. Turso

Also a Rust engine for SQLite files, and further along than anyone else. From
its documentation, its source (0.8.4) and our own use:

| What we saw | What we do |
|---|---|
| Unsupported or misread SQL was sometimes accepted: later statements dropped, `foreign_key_check` always clean, unknown collations replaced by the default | Anything unsupported is an error (SPEC §2.4) |
| A 600-part `UNION ALL` ended the process | No recursion on input (D5) |
| Capitals in table names broke `UPDATE`, `DELETE` and triggers | Names folded once (ARCHITECTURE §5) |
| `VACUUM INTO` and temporary files went around our file layer | No way to open a file (D2) |
| Asynchronous from the start; the source has notes about waiting synchronously inside cursors, and its makers wrote in September 2026 that they "haven't fully taken advantage of it yet" | Synchronous engine (D12) |
| Its simulator replaced the real I/O loop, and so missed a bug with partial writes | The real file layer has its own fault tests (TESTING) |
| Many features side by side: concurrent writes, encryption, incremental views, vectors, several of them experimental | One finished core before extensions (PLAN) |
| Tests against SQLite as the referee found "dozens, if not hundreds of bugs" | The referee comes first (M0) |
| Formal models found more than ten bugs in SQLite itself | Locking is modelled before it is written (ARCHITECTURE §4.2) |

**What the referee found** in `turso_core` 0.8.4, on 2026-12-22, with the
features ES-Runtime uses (`tsr turso:diff`, `turso:slt:all`, `turso:crash`):

- *Power cuts:* none lost or damaged anything: six workloads, 400 commits,
  about 19,900 cuts.
- *SQL Logic Test:* 5,935,783 of 5,939,879 records match (99.93 %). Of the 4,096
  others, 3,304 are features it says it lacks, 34 are wrong answers and the rest
  are valid SQL refused. SQLite matches all of them.
- *Random statements:* about 50 kinds of difference in 2,142 cases; many share a
  cause. The smallest form of the main ones is in
  `referee/tests/findings/turso.test`; `tsr turso:findings` shows which remain.

| Wrong without an error | |
|---|---|
| `HAVING` | Takes a name for the alias, not the column: `SELECT -a AS a … HAVING a <= -19` |
| `FULL JOIN` | A `WHERE` that is not true for a filled-in row lets it through |
| `INSERT OR FAIL` | Keeps the earlier rows after a type error in a `STRICT` table |
| Files | `ADD COLUMN … DEFAULT -9223372036854775808` reads back as a real; reals stored as text lose digits; a `REAL` column can be left holding text, which SQLite's `integrity_check` reports |
| Names in the file | The `name` column of the schema is in lower case, whatever the SQL says. SQLite goes by the SQL, and so must we |
| Row numbers in the file | An `INTEGER PRIMARY KEY` is stored twice, as the row number and in its column, which SQLite leaves empty and ignores |
| Foreign keys | A wrongly declared key is not reported. Keys are checked row by row, so another error is reported than SQLite's |

| Valid, but refused | |
|---|---|
| `SELECT DISTINCT count(…)` | "Corrupt database", from its query compiler |
| `FULL JOIN` | When the joined column has an index |
| `INSERT OR IGNORE` | A NULL in the primary key of a `STRICT` table |
| `STRICT` tables | A `CHECK` that compares two types |
| `UPDATE` | Of any column, when a foreign key names a missing table |

ES-Runtime's own suites pass on it: 109 database and durable-worker tests, and
the SQLite suites of the Drizzle, Prisma and Kysely adapters.

## 5. edb

Our own embedded database, with structured requests instead of SQL. It stays a
separate product with its own file format: its trees copy pages on write and
need no WAL, so its pager and B-tree cannot read or write a SQLite file.

| From edb | Use here |
|---|---|
| `IoBackend`: real file, memory and fault-injecting versions | The same three versions, of an interface of our own (D15) |
| Group commit: the writer takes everything waiting and syncs once | The same idea, adapted to a WAL |
| Snapshots kept alive by a count, checked with `loom` | The same, for WAL readers and checkpoints |
| Seeded tests against a simple model; `validate()` for every structure | The same |
| No `unwrap`, `expect` or `panic`, enforced by Clippy; limits per query | The same rules (ARCHITECTURE §2) |

**What edb gains.** Its crash tests make a chosen write or sync fail, but keep
every earlier write, even those never synced. A real power cut can lose or
reorder them. The simulator of M0 covers that. On 2026-12-22 it found nothing:
four workloads, 240 commits, 68,925 power cuts, and each time edb opened, passed
its own check and held every acknowledged commit (`tsr edb:crash`).

## 6. Sources

SQLite's official documentation (sqlite.org), read 2026-12-22:

- *Format:* `fileformat2`, `walformat`, `wal`, `cksumvfs`, `json1` (JSONB)
- *Safety:* `security`, `cves`, `limits`, `howtocorrupt`, `testing`, `isolation`
- *Behaviour:* `quirks`, `stricttables`, `foreignkeys`, `pragma`,
  `optoverview`, `arch`, `releaselog/current`
- *SQL:* the `lang_*` pages, `windowfunctions`
- *Extensions:* `fts5`

From ES-Runtime: the `EmbeddedDb` provider, the durable-workers schema, the
Drizzle, Prisma and Kysely adapters, and its
[decision log](https://github.com/Open-Tech-Foundation/ES-Runtime/blob/main/docs/DECISIONS.md)
(entries 56, 80, 285, 286 and 291), which records the problems met with Turso.

From Turso: `docs/manual.md`, `COMPAT.md` and `docs/testing.md` in its
repository, `docs.turso.tech/tursodb/concurrent-writes`, posts on its blog
(December 2024 to October 2026), and the source of `turso_core` 0.8.4.

SQLite's concurrent-write work: the HC-tree page on sqlite.org, which also
describes the `begin-concurrent` branch. The branch's own page could not be read
automatically and should be read before M8.

From edb: its source, `docs/ARCHITECTURE.md` and `DECISIONS.md` at `2dee01f`.
