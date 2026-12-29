# SQLDB — Architecture

How SQLDB is built inside. What it promises is in [SPEC.md](SPEC.md); the reasons
and rejected options are in [DECISIONS.md](DECISIONS.md).

---

## 1. Layers

```
SQL text ─► parse ─► resolve ─► plan ─► compile ─► verify ─► run
             │          │         │                            │
             └ limits   └ schema, └ statistics                 ▼
                          policy                     B-trees ─► pager ─► codec
                                                                  │
                                               WAL · recovery · checkpoints
                                                                  │
                              ═══════ Storage trait (no paths) ═══╪═══════
                                                                  ▼
                                              host: files, locks, clock, random
```

| Crate | Holds | `unsafe` |
|---|---|---|
| `otf-sqldb-format` | Header, pages, cells, records, varints, WAL frames, checksums. Pure functions over bytes | Forbidden |
| `otf-sqldb-storage` | Page cache, B-trees, freelist, WAL, recovery, checkpoints, the `Storage` trait | Forbidden |
| `otf-sqldb-syntax` | Tokeniser, parser, syntax tree, printer | Forbidden |
| `otf-sqldb-engine` | Schema, resolver, planner, compiler, machine, functions, JSON, extension traits | Forbidden |
| `otf-sqldb` | The public API, the in-memory database, the row writer hosts use | Forbidden |
| `otf-sqldb-os` | `Storage` over real files, for Linux, macOS and Windows. Optional: a host may bring its own | Forbidden |
| `otf-sqldb-fts` | FTS5, after the first release | Forbidden |
| `otf-sqldb-sim` | Crash simulator and fault injection (D15). For tests; never published | Forbidden |

Dependencies point one way: `format ← storage ← engine ← otf-sqldb`, and
`syntax ← engine`. No crate depends on a host. The engine crates have no outside
dependencies; adding one needs a recorded decision. Rust edition 2024,
`rust-version` 1.98.1, fuzz targets in their own workspace.

**The storage trait**, in outline:

```rust
/// One database, already opened by the host. There is no way to name another.
pub trait Storage: Send + Sync {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize>;
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()>;
    fn sync(&self, file: Role) -> Result<()>;
    fn size(&self, file: Role) -> Result<Option<u64>>;
    fn truncate(&self, file: Role, size: u64) -> Result<()>;
    fn remove(&self, file: Role) -> Result<()>;
    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool>;
}

pub enum Role { Database, Wal, Journal }
pub enum Lock { Whole, Writer, Checkpoint, Readers(u8) }
```

Its rules, such as when a read may be short and what a sync covers, are in the
trait's own documentation. `otf-sqldb-sim` checks any implementation against them.

The clock, randomness and waiting come through a second small trait, so tests
control them and every run can be repeated from a seed.

## 2. Input safety

These rules make the guarantees of SPEC §6.2 hold.

- **Lints** deny `unwrap`, `expect`, `panic`, slice indexing and unchecked
  arithmetic in the storage and SQL crates. Sizes from a file use checked
  conversion.
- **No recursion that input controls,** in parsing, planning, running or freeing.
  The parser keeps its own stack: its functions are `async`, and one that needs a
  nested part awaits it from a loop that holds the unfinished ones in a `Vec`. The
  compiler refuses an `async fn` that calls itself. Syntax trees are arrays of
  nodes addressed by number, so building, walking and freeing them are loops.
- **Files are checked on every read:** page numbers, offsets, lengths, cell
  counts, record headers, serial types. B-trees have a depth
  limit, a scan may not load more pages than the database has, and an overflow
  chain may not be longer than its record. So a loop in the file is an error.
- **The WAL's page size must equal the database's.** Page buffers are zeroed, and
  never shown beyond what was read into them.
- **Limits are applied before allocating.**
- **Files and locks** go through Rust's standard library and, on Linux, `rustix`
  (D19), whose functions here are safe to call.

## 3. Storage

### 3.1 Pages and B-trees

- Table and index B-trees, overflow chains and the freelist, exactly as the file
  format defines them, including the payload thresholds that decide what spills.
- A B-tree page is checked in full the first time it is used as one, and that is
  remembered with it in the cache: type, cell count, cell bounds, overlaps,
  freeblock chain. Later reads rely on it, until the page is changed.
- One entry of a leaf is changed in place, where the page has room and no free
  blocks are in the way. The page stays without gaps, and counts as checked.
- Otherwise a page that changes is written anew as a whole. One that is too
  full, or less than a third full after a removal, shares its entries out with up
  to two neighbours. The page above is then treated the same way.
- Sequential inserts split pages unevenly to keep them full.
- A root keeps its page number while its tree grows and shrinks.
- What a page held is not written when it becomes free. A page taken from the
  freelist starts as zeros.
- A change that fails halfway leaves its transaction unusable until it goes back to
  a savepoint, so a half-changed tree cannot be committed.
- The page cache is bounded and evicts by the S3-FIFO rules: a page must be used
  again soon after it was read to stay, so one full table scan does not empty it.
- A page in memory is shared and never changed. A transaction copies those it
  changes, so nobody else sees a half-done change and undoing one is dropping it.
- A savepoint (`savepoint.rs`) remembers what each page was before it first changed
  after that. Going back restores those and the end of the WAL. Frames from before
  the latest savepoint are not written over while it is there.
- Page 1 and the lock-byte page (at 1 GiB) have their special cases tested by
  name.

### 3.2 Writing and recovery

1. A write transaction changes copies of pages in memory. If they exceed the
   cache, they go to the WAL early, without a commit mark. If it is undone, the
   next one writes over them. A page that goes there again is written over its own
   frame, and the checksums are put right at the commit.
2. Commit appends the changed pages as frames; the last carries the commit mark
   and the new size. With `synchronous = FULL`, the WAL is synced before
   `COMMIT` returns.
3. Opening reads the WAL to the last valid commit, checking each frame's salts
   and running checksum. Anything after it never happened. The WAL is then
   written again over itself and synced, and a checkpoint empties it: after a
   sync that failed, the system may still show what the disk never got. A database
   of one page is written again for the same reason.
4. A checkpoint syncs the WAL, copies pages into the database in order, syncs
   that, and only then allows the WAL to restart.
5. The WAL restarts with a new header, with other salts, which is synced before
   the first old frame is overwritten. Otherwise a power cut could keep the old
   header and some old frames, which would pass for a newer state.
6. A file in rollback mode needs no step of its own to switch: the first commit
   has page 1 with the new mode in the WAL. A WAL counts whatever mode the file
   itself still says, in SQLite too. Before that, the database is synced, and then
   that its journal is gone, as the program before may have done neither: a
   journal that came back after a power cut would undo pages below the WAL.
7. A hot journal is undone before anything else is read. It is synced first, as
   the program may have died before that; then the pages are put back and synced;
   and only then is the journal removed.
8. A new database is one page, written and synced before there is a WAL. If a
   power cut leaves only zeros of it, it is made again.

macOS uses `F_FULLFSYNC`. A failed sync is never retried: the system may have
dropped the data it could not write, so a second attempt can report success for
something that was lost.

### 3.3 Page codec

The pager has one hook that transforms a page on its way to and from storage. It
uses the reserved bytes the file format sets aside.

- **Encryption:** 12 bytes of nonce and 16 of tag per page. The page number and a
  per-file salt are authenticated, so pages cannot be swapped. Random nonces
  limit how many pages one key may write; the engine counts them. The cipher
  comes from the host's cryptography crate. The full format needs its own
  document.
- **Checksums:** the first use of the hook, in SQLite's `cksumvfs` format.

### 3.4 Integrity check

`integrity_check` verifies every page, tree order, index against table, freelist,
unreferenced pages, `NOT NULL`, `CHECK`, `UNIQUE` and `STRICT` types. It must
find whatever SQLite's finds.

The structure is checked in the storage crate, without SQL: pages, the order of
row numbers, depths, overflow chains, the freelist, the pointer map and
unreferenced pages. Each page is visited once, from a list instead of by
recursion. What the schema's SQL demands is checked by the engine, table by table. A
compiled program gives each row as it is stored, whether a `CHECK` fails, and the
entry each index should have for it. Each entry is looked up. Then each index is
read once from end to end: its entries must be in order, unique where the index is,
and as many as the rows that belong in it. With every row found and the numbers equal,
no entry can be left over.

## 4. Concurrency

### 4.1 Within one program

Connections and threads coordinate through ordinary memory. Writers wait in a
queue. For group commit, a writer appends its frames, hands the writer lock on,
and waits; one sync then covers all waiting commits. A commit is published to
readers after that sync. The next writer builds on it before, so if the sync
fails, all writing stops.

Each version of a page has a number that is never used twice, and the cache keeps
pages by it. A snapshot is a number too: it sees the versions before it. So one
cache serves all snapshots.

A checkpoint keeps the writers waiting, and starts when no snapshot is older than
the last commit. The WAL restarts when no snapshot has pages in it. Neither waits
for readers, until the WAL is ten times as long as it should be: then a commit
waits up to 50 ms for them.

### 4.2 Checkpoints

The most dangerous part of WAL. SQLite's **WAL-reset bug**
([RESEARCH](RESEARCH.md) §1.2) shows how a checkpoint can lose committed data.

- The WAL's identity (its salts) is read again *after* taking the checkpoint
  lock, and compared before progress is recorded.
- The locking protocol is written as a small state model, and every ordering of
  two and three connections is explored by a model checker, with that bug as the
  first case it must catch.
- Only then is it written in Rust, where the same orderings are replayed with
  the storage layer under test control.

A read transaction left open stops the WAL from shrinking. Connections report
the WAL's size and the age of the oldest reader, so a host can warn about it.

### 4.3 Between programs

Inside one process, connections and threads coordinate through ordinary memory.
Separate programs cannot see each other's memory, yet must agree on who is
writing, which snapshots are being read, and where the newest pages are.

SQLite answers with a `-shm` file that every program maps into memory. Rust
treats that as `unsafe`, since another program can change the memory at any
moment. We use locks and ordinary reads instead:

- **Who may do what:** small lock files beside the database, one lock each for
  the writer, the checkpointer and two groups of readers, using the standard
  library's file locks. The system releases them if a program dies.
- **Where the newest pages are:** each program keeps its own index of the WAL.
  When a transaction begins it takes a reader lock, reads the WAL header, and
  then any frames added since last time, checking salts and checksums.
- **What is safely on disk:** after each sync, the writer records how far the WAL
  is synced in its lock file. Programs read no further than that, so none acts on
  a commit that a power cut could still undo.
- **Checkpoints:** new readers switch to the other group, so the checkpointer
  waits only for readers that began before the switch. The WAL restarts only
  when neither group holds an older snapshot.
- **Keeping SQLite out:** every program holds a shared lock on the database and
  on an emptied `-shm` file. SQLite then cannot get the locks it needs.

The whole protocol goes into the model of §4.2 before it is written.

### 4.4 Concurrent write transactions

1. `BEGIN CONCURRENT` takes a snapshot and no lock. Changed pages stay private.
   The pages it read are remembered.
2. At commit it takes the writer lock and looks at the pages committed since its
   snapshot.
3. If it read or changed none of them, its frames are appended as usual.
   Otherwise it fails with `BusySnapshot`, and the application runs it again.

- **It is serializable.** Pages that were *read* are checked too, so two
  transactions cannot each act on something the other has just changed.
- **It works between programs** (§4.3), since the WAL holds all it needs.
- **Pages every transaction needs** — page 1, the freelist, new page numbers —
  are assigned at commit, or everything would conflict.
- **Its known weak spot** is several clients adding rows to the end of one table,
  since they share the last page. The next step is to check by key at commit and
  re-apply the changes when the keys do not clash. Whether that is needed is
  decided by measuring.
- **Schema changes** and `VACUUM` still run alone.

## 5. Query engine

**Resolve.** Names, types, affinity and collation are settled once, with the
permission check, and never looked up by text again. A name is folded once, when
read, and shown as it was written.

- The result is a set of flat lists: expressions, queries and sources, which refer
  to each other by number. Views and common table expressions are copied in at each
  use, against a limit, since each view can use the last one twice.
- A column that `USING` shares becomes the column of the table that has a row: the
  first, for a right join the last, for a full join the first that is not `NULL`.
- An aggregate belongs to the innermost query that a column in it is of.
- Nested queries are resolved by a loop with its own stack, never by recursion.
- A statement that writes brings what its tables calculate (generated columns,
  defaults, checks, index values) and the triggers it can set off. Each is a job in
  a queue, done once per statement, so triggers that set each other off are no loop
  here. Generated columns that need each other are found afterwards.

**Plan.**

- *Rewrites:* flatten subqueries, push conditions down, simplify outer joins,
  propagate constants, `OR` to `IN` or a union of indexes, `LIKE` prefix to a
  range, drop unused joins.
- *Access:* full scan, rowid lookup, index range, covering index, partial index,
  skip-scan, automatic index, hash join.
- *Join order:* a cost-based search that keeps the best few partial orders, so
  time stays bounded up to 64 tables.
- *Costs* come from `sqlite_stat1`, read and written in SQLite's format.
- *So far* (`access.rs`): a table by row number or in one index, chosen by fixed
  guesses of how many rows a condition leaves. What tables before it in a join and
  queries around it say counts as known. If an index has all that is needed, the
  table is not read; otherwise its row is fetched when something else is first needed.
- *An index on an expression* serves the same expression, written in the same way. *One
  with a `WHERE`* serves if each part of that is among the conditions, or follows from
  one: `x IS NOT NULL` from any comparison with `x`, an `OR` from one of its sides.
- *`OR`:* each side finds row numbers in an index of its own, and a set of them is then
  read in order. Only for tables with row numbers, and only if every side has a way.
- *An index for a join that lacks one* is a set of keys and row numbers, made when the
  first row is looked for. Either set may take half the memory limit. If that is not
  enough, the table is read from end to end instead, so no query fails for it.
- *Join order so far* (`compile/from.rs`): each table is tried as the first, and then
  the cheapest next one is taken. `CROSS JOIN` and outer joins keep their order.
- *Conditions* are asked as early as they can be: before an outer join if they are only
  about its left side, and what is in its `ON` never leaves out a row of that side.
- *Order:* an index that gives the order of `ORDER BY`, from either end, or the row
  of a lone `min` or `max`, counts as cheaper by what sorting costs. If rows come in
  the order of `GROUP BY` or `DISTINCT`, only the current group is kept.
- *`count(*)` of a whole table* adds up the entries of the pages of its smallest index.
- *Checks* of rows read the table itself and use no index, as that may be damaged.
- *The whole condition is still asked of each row found*, so a lookup can only leave
  rows out by mistake, never add any. An index is used only where its order is that
  of the comparison: the same collation, and values that the comparison would not
  change.
- Every rewrite can be switched off in tests. Results must be the same with any
  combination ([TESTING](TESTING.md)).

**Compile and run.** A flat list of typed instructions over registers and
cursors. Before its first run a **verifier** confirms every register, cursor and
jump is in range, so a fault in the compiler is an error and no worse. Every
instruction counts as work, and a long value as more, so that limits and cancelling
need no points of their own. A generated column is a routine too, called where it is
used and done once for each row. Subqueries are
routines with an explicit stack, so depth is a counter.

**Joins** (`compile/from.rs`) are loops in loops. `RIGHT` is `LEFT` with the sides
swapped. For `FULL`, the rows of the right side are kept, with a mark on those that
found a partner, and the others come last. The code for a row is there once: where an
outer join needs it again, with `NULL`s, it jumps there, and a register says where to
go on.

**Queries in queries** (`compile/query.rs`) are routines. One that does not depend on
the rows around it runs once, when it is first needed. In `FROM` its rows are given
one by one if they are gone through only once, and kept otherwise. `UNION` and the
like collect rows in a set. A recursive query has a queue that is a set too, in the
order asked for, or else first in, first out. Whatever is kept counts as memory, and is
given back before a routine starts again.

**Sort and group** (`sort.rs`, `aggregate.rs`). Rows are sorted in small runs that are
merged step by step, so that a sort can be stopped, and equal rows keep their order.
With `LIMIT`, no more rows are kept than it and `OFFSET` need. Groups are kept by key
in a tree, with what each aggregate knows so far. All of it counts as memory.

**Windows** (`compile/window.rs`, `window.rs`). The rows of the query are collected
with all that its window functions need, after `GROUP BY` and before `DISTINCT` and
`ORDER BY`. Functions with the same partitions, order and frame are calculated
together. The windows are gone through one by one, each sorting the rows anew, and the
first in the query comes last, since its order is that of the rows if nothing else is
asked for. That one is calculated row by row, so `LIMIT` ends it early.

- A frame that moves on is not added up anew: what enters is added and what leaves is
  taken out. Where that would not be exact, as after an infinity, and with `EXCLUDE`,
  it starts again.
- A sliding `min` or `max` keeps only the values that can still become the result.

**Writing** (`compile/write.rs`, `machine/change.rs`). `UPDATE` and `DELETE` find all
their rows first, with the planner, and only then change them, so they never meet a row
they changed. If a query in the statement reads a table that changes, the new values
are calculated in that first step too, and the rows of an `INSERT` are kept before any
is written. For each row the order is: `NOT NULL`, types, `CHECK`, what is unique, and
then the changes to the table and its indexes.

- Rows that `REPLACE` removes go through one routine for each table.
- Each trigger is a program of its own, and so is what a foreign key does to the rows
  that refer to one. The program of the statement holds them all, and they call each
  other. The machine keeps those that wait in a list, with their registers and cursors,
  so a chain costs memory that is counted, and no stack. Those of triggers are counted
  too, against a limit.
- `OR` in the statement goes before `OR` in its triggers. So a trigger is resolved and
  compiled once for each way it is called.
- A trigger sees copies of the old and the new row. After a `BEFORE` trigger the row is
  looked for again, and the columns that do not change are read again.
- A row that refers to a key is found by comparing the two columns as SQL does, and then
  asked if it is equal as the parent has it. An index on the child's column is of use
  for the first.
- A key that finds no parent is noted. When the statement ends, or for a deferred one
  the transaction, it is broken if the parent is still missing and a row still refers to
  it. A key whose rows an action should see to is noted too, if a trigger can get in its
  way. So nothing is counted, and nothing can be miscounted. A deferred key keeps the
  definition of its parent, which says how values compare after it is dropped.
- What `RETURNING` shows is calculated after each row and what its foreign keys did,
  and kept until the statement ends. A query in it that reads the table being changed
  counts as one that depends on the row, so it runs each time.

**Changes of the schema** (`define.rs`) are no programs. They work on the schema's table
and on whole trees, and leave to a program what goes through rows: filling an index,
copying what a query gives, or deleting the rows of a table that others refer to before
it goes. An index is filled in the order of the table, not sorted first. The new schema
is made from the old one and the new rows, by the code that reads one from a file, so
nothing can be written that could not be read again.

**A connection** (`otf-sqldb`) has nothing open, a snapshot, or the write transaction.
`BEGIN` alone opens nothing. The first statement that writes turns the snapshot into the
write transaction, if nobody has committed since. A savepoint from before that is made
then, as nothing was written until it. The schema is kept with its version in the file,
and read again if that is another, or after what was not committed.

**Rows** are written straight into the host's buffer, encoded once, in whatever format
the host's writer uses.

**`ALTER TABLE`** (`define/alter.rs`) edits the stored text and leaves the rest of it as
it was written. The resolver notes what each name in the schema stands for
(`resolve/notes.rs`); those that mean the table or column are replaced. All names are
resolved again after it, and each must stand for what it did, or the statement fails.
Only `DROP COLUMN` rewrites rows, a batch at a time. A row older than the column stays
short, but always keeps one value.

**What describes the schema** (`PRAGMA table_info` and its like, `listing.rs`) is a
source of its own kind. Its rows are made while the names are settled, for one name if
that is written there and for all if it comes from another table, and count towards the
limit on the size of a query. The program holds them, and copies those for a name into
memory when it needs them. The pragma is a query of the table `pragma_table_info`.

Statements are compiled each time they run. Keeping them is still to come, with their
schema's version.

## 6. Extensions

- Extension traits live in `otf-sqldb-engine`. `generate_series` is built on them, which
  proves the interface.
- An extension reaches storage only through the engine's tables.
