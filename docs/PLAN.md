# SQLDB — Plan

What gets built, in what order, and how we know it is done. Behaviour is in
[SPEC.md](SPEC.md) and is not repeated here.

No time estimates. Work is ordered tasks; a milestone is done when its checks
pass. Tick a task in the same change that finishes it.

| Milestone | Result | Status |
|---|---|---|
| [M0](#m0-referee) | Referee: the test tools | Done |
| [M1](#m1-read) | Reads SQLite files | Done |
| [M2](#m2-write) | Writes them, and survives power cuts | Done, but for network drives |
| [M3](#m3-core-sql) | Core SQL | Done |
| [M4](#m4-complete-sql) | All SQL in the spec; the ORMs pass | — |
| [M5](#m5-sharing) | Several programs on one file | — |
| [M6](#m6-first-release) | **Release 0.1** | — |
| [M7](#m7-default-in-es-runtime) | Default in ES-Runtime | — |
| [M8](#m8-concurrent-writes) | Concurrent write transactions | — |
| [M9](#m9-extensions) | Extensions, full-text search first | — |

## M0: Referee

- [x] Workspace, lints, `deny.toml`, CI, release tooling, as in the other repos
- [x] Settle D14 and D15
- [x] Storage trait, with file, memory and fault-injecting versions
- [x] Crash simulator: loses, reorders and tears writes that were not synced
- [x] Differential harness: random schemas, data and queries, repeatable by seed
- [x] SQL Logic Test runner
- [x] Runners for the ES-Runtime, Drizzle, Prisma and Kysely suites

*Done when:* SQLite compared with itself shows no difference; faults planted on
purpose are caught; and the tools have run once against Turso and edb, with the
findings reported.

## M1: Read

- [x] `otf-sqldb-format`: header, pages, cells, records, WAL frames, checksums
- [x] B-tree cursors and overflow chains
- [x] WAL reading
- [x] `integrity_check` of the structure: pages, trees, overflow, freelist
- [x] A fuzz target for each of these
- [x] A referee that reads whole databases, from many sources

*Done when:* every table of a large set of real and generated files reads the
same as in SQLite, and the fuzzers run clean.

## M2: Write

- [x] Page cache and private page sets, recording the pages read (for M8)
- [x] B-tree changes, freelist, overflow
- [x] WAL writing, recovery, checkpoints, group commit
- [x] Rolling back a hot journal; switching a file to WAL
- [x] `otf-sqldb-os` with the exclusive lock, on Linux, macOS and Windows
- [ ] `otf-sqldb-os` refusing to write on network drives (D18). Put off

*Done when:* a power cut at every write of the workloads loses nothing committed,
and SQLite's `integrity_check` passes on every resulting file.

## M3: Core SQL

- [x] Tokeniser, parser, syntax tree
- [x] Reading the schema
- [x] Resolver for queries, with the permission check
- [x] Resolver for statements that write, for checks, defaults, generated columns,
  indexes and triggers; the ready-made policies
- [x] Compiler, verifier, machine, limits, cancelling, for queries of one table
- [x] A basic planner: rows by number, by key and in an index, for `=`, `IN`, `IS`
  and ranges
- [x] `INSERT`, `UPDATE` and `DELETE`, with constraints, conflicts and foreign keys
- [x] Making and dropping tables, indexes and views
- [x] Connections, transactions, savepoints and scripts
- [x] Sorting, `DISTINCT`, aggregates, with the order of an index where it serves
- [x] Joins, subqueries, and what comes with them: views, CTEs, compound queries,
  row values
- [x] Core and date functions; schema pragmas
- [x] The rest of `integrity_check`, which needs the schema's SQL
  (ARCHITECTURE §3.4)
- [x] `RETURNING`
- [x] Triggers
- [x] `ALTER TABLE`
- [x] Upsert
- [x] `json_each`, `json_tree` and `PRAGMA busy_timeout`, which the queue of ES-Runtime needs
- [x] An adapter for the ES-Runtime database tests, which call Turso directly today

*Done when:* the ES-Runtime database tests pass, but for the two on encryption (M6),
and every case in RESEARCH §1.1 is an ordinary error.

## M4: Complete SQL

- [ ] Window functions
- [x] Generated columns: in new tables, `ADD COLUMN`, and rows that have them
- [x] Writing to views
- [ ] `VACUUM`, `ANALYZE`
- [x] The rest of JSON
- [x] Planner: covering, partial and expression indexes, `OR` over several, an index
  made for a join, groups in the order of an index, each with a switch for tests
- [ ] The rest of the planner: `sqlite_stat1`, flattening, `LIKE` prefixes, unused joins

*Done when:* the Drizzle, Prisma and Kysely suites pass, and at least 99% of the
applicable SQL Logic Test queries match.

## M5: Sharing

- [ ] A model of the locking protocol, checked with the WAL-reset bug as its
      first case (RESEARCH §1.2)
- [ ] The protocol on Linux, macOS and Windows
- [ ] Tests with programs killed at random

*Done when:* the model is fully explored; long runs end with no corruption and
nothing committed lost; and SQLite is refused throughout. A system that fails
ships without sharing.

## M6: First release

- [ ] Limits set from measurements
- [ ] `backup()`; encryption, as experimental, with the ES-Runtime test of it
- [ ] User documentation
- [ ] Benchmarks against SQLite
- [ ] An outside security review
- [ ] An opt-in driver in ES-Runtime, marked experimental

*Done when* all of these hold. They are what "covers 90% of real use" means here,
since nobody can measure that figure directly.

1. The ES-Runtime database and durable-workers tests pass.
2. The SQLite suites of Drizzle, Prisma and Kysely pass.
3. Every **Must** in SPEC §4 is tested against SQLite.
4. At least 99% of the applicable SQL Logic Test queries match, and each one that
   does not is explained in a published list.
5. No common workload takes more than twice SQLite's time, and none grows faster
   than SQLite's with the size of the data.
6. The fuzzers and the crash simulation have run for 30 days with no new finding.

## M7: Default in ES-Runtime

- [ ] Replace Turso behind `sqlite:` URLs

*Done when:* a full release cycle of opt-in use has left no corruption and no
wrong result open.

## M8: Concurrent writes

Depends on D14.

- [ ] Read the `begin-concurrent` branch's own documentation
- [ ] Add it to the model of M5
- [ ] `BEGIN CONCURRENT`
- [ ] Measure conflicts when many clients add rows to one table, and decide
      whether to check by key

*Done when:* random overlapping transactions always give a result that some
one-at-a-time order would give, and transactions held open by the application
get faster.

## M9: Extensions

In this order, each its own release:

- [ ] FTS5
- [ ] Vector search: exact first, then an index
- [ ] R-Tree
- [ ] Unicode case folding and collation
- [ ] Change capture

## When to stop

If M2 cannot reach a clean crash simulation, or M4 cannot pass the ORM suites
without steadily growing special cases, stop. ES-Runtime keeps Turso, with the
tools of M0 watching it.
