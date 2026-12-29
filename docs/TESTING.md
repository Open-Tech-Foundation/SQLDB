# SQLDB — Testing

How SQLDB is checked. Which checks gate which milestone is in [PLAN.md](PLAN.md).

SQLite itself is the referee. It is a test tool only: it lives in a separate
workspace and never ships.

## Methods

| Method | What it proves |
|---|---|
| **Differential** | Random schemas, data and queries give the same rows, types and class of error as SQLite. File round trips: each engine writes, the other reads, and both `integrity_check`s pass |
| **SQL Logic Test** | Millions of queries with known answers |
| **SQLite's own test scripts** | The public-domain TCL suite, where a test does not depend on the C API |
| **Self-consistency** | The same query with each optimisation off, and rewritten into equivalent forms, gives the same rows. Finds wrong answers without a referee |
| **Crash simulation** | A simulated disk that loses, reorders and tears unsynced writes. Cut the power at *every* write of a workload; each time the database must be intact and hold exactly the committed transactions |
| **Fault injection** | Fail each read, write, sync, lock and memory request in turn, once and permanently |
| **Model checking** | Every ordering of the WAL protocol (ARCHITECTURE §4.2) |
| **Several processes** | Several of ours on one file, killed at random, while `sqlite3` keeps trying to get in and must fail |
| **Fuzzing** | SQL, files, WALs, journals, records, JSONB, and SQL with a damaged file together. A panic, hang or limit overrun is a failure |
| **Consumers** | ES-Runtime, durable workers, Drizzle, Prisma, Kysely |

- Every bug gets a test that fails before its fix.
- Simulation runs from a seed, so a failure can be replayed exactly.
- Results that differ from SQLite are our bug until shown otherwise. Intended
  differences are listed in SPEC §2.4 and nowhere else.
- Memory-limit tests run under an operating-system limit as well.

## The referee's tools

`referee/` is the separate workspace. Each engine runs in a process of its own,
so one that hangs or aborts is a finding too. Exit code 1 means a difference was
found, 2 that the tool itself could not run. `tsr --list` shows the tasks.

| Tool | How it judges |
|---|---|
| `referee diff` | Random statements from a seed run on the engine and on **two** SQLites, one of which returns unordered rows in reverse. Where the two disagree, the answer is not defined and is not compared. Order counts only under `ORDER BY`; reals must agree to 15 digits. Afterwards each engine reads the other's file. A finding is reduced to the fewest statements and words that still show it |
| `referee slt` | The SQL Logic Test corpus, by the rules of the original runner. `tsr slt:fetch` downloads it at a pinned commit and hash |
| `referee crash` | Runs the engine unmodified under `strace` (so on Linux only) and replays its writes on the simulated disk, with a power cut at every one. SQLite then opens what is left. For SQLDB, whose storage is driven without SQL, SQLite in memory says which rows each transaction changes, and SQLDB opens what is left too |
| `referee features` | Each feature of a list (`referee/src/features.sql`) is used on a new database of SQLite, SQLDB and Turso, for [COMPARISON](COMPARISON.md) §3 |
| `referee read` | Whole databases read by SQLDB: every row of every table, every entry of every index, in order and both ways, compared with SQLite, along with the verdict of `integrity_check`. The databases are random ones of every kind, those the SQL Logic Test corpus makes, and copies of the files that the ES-Runtime and ORM suites leave (`referee/orm-files.sh`) |
| `referee syntax` | Our parser beside SQLite's. Statements of every kind (`referee/src/syntax.sql`), broken at random, must be read by both or refused by both, and for the same kind of reason. Random expressions, written again from our tree with every operator in brackets, must give the same rows, which shows what each operator binds. With `--scripts`, every statement of the SQL Logic Test corpus is read |
| `referee/tests/schema.rs` | Random tables, constraints and indexes mean to us what SQLite's pragmas say, down to each part of each index. A definition that SQLite refuses is written into a schema by force, and we must refuse to read it. `referee read` compares the schema of each of its databases in the same way |
| `referee/tests/syntax.rs` | A short run of the same, and every keyword in about 110 places where it may or may not be a name |
| `referee/edb.sh` | The same for edb, which opens and checks its own files |
| `referee/tests/format.rs` | Reads files SQLite wrote with `otf-sqldb-format` alone: every row and index entry in order, and every page accounted for. Then changes single bytes: where SQLite's `integrity_check` finds nothing wrong, reading must succeed and agree |
| `referee/tests/cursor.rs` | The same for cursors: scans both ways, and seeks to row numbers and keys, at the place SQLite counts to. Also that any two values compare as in SQLite |
| `referee/tests/wal.rs` | The state read from a database with a WAL is the one SQLite recovers: at every page size, in both byte orders, with the WAL cut or changed anywhere, and with pages torn by a checkpoint |
| `referee/tests/change.rs` | SQLite and SQLDB change a file in turns. SQLite's `integrity_check` passes each time, indexes included, and it reads the rows expected |
| `referee/tests/commit.rs` | The power is cut during our commits on a file SQLite made. SQLite recovers the same state as we do, one that was committed, and goes on from there |
| `referee/tests/journal.rs` | SQLite's unfinished transactions, with their journals whole, cut and damaged: undoing them gives the same bytes as SQLite does, at every page size |
| `referee/tests/lock.rs` | SQLite in another program, on real files: each keeps the other out, and SQLite reads what a killed program of ours had committed |
| `referee/tests/resolve.rs` | Chosen and random queries and statements that write, with random triggers: both accept the same ones and refuse the rest for the same reason, give the result the same names and types, and read and write the same columns, as SQLite's authorizer tells. `referee resolve` runs more. The differences it passes over are those of SPEC §2.4, and it counts them |
| `referee/tests/results.rs` | Chosen and random queries of one table, with values that conversions treat in ways of their own, on tables of every kind and with rows older than a column: the same rows, each value of the same type and to the last bit. Tables have random indexes, and each query runs twice, with and without lookups, and once with a random choice of the planner's rewrites. Rows count in order where `ORDER BY` leaves no two equal. Where SQL lets any of several equal values be shown, they count as the same. If SQLite gives our answer only when told not to use its index, that is counted apart. `referee results` runs more. Then the same for several tables (`referee/src/joined.rs`): joins of every kind, also in brackets, subqueries that depend on the rows around them, views, common table expressions, `UNION` and the like, and row values. Then what the pragmas say about random tables, indexes, keys and views, all of it. Queries that take SQLite more than five million instructions are given up, and counted, as are those that take only SQLDB too long |
| `referee/tests/plans.rs` | For chosen queries the planner takes the same way as SQLite's, by `EXPLAIN QUERY PLAN`: the same indexes, join order and sorting |
| `referee/tests/writes.rs` | Chosen and random statements through a connection, on tables with every kind of constraint and foreign key, half of them with triggers that log what they see: rows, tables, indexes, views, triggers, transactions and savepoints change, and `RETURNING` gives rows, also with queries that read the table being changed, in a database that SQLite made or a new one of ours. The same errors, counts, definitions and rows as SQLite after each, and a file that SQLite finds sound. `tsr referee:writes` runs more |
| `referee/tests/integrity.rs` | Databases whose rows, indexes and definitions do not fit together, chosen and random: `integrity_check`, `quick_check` and `foreign_key_check` find the same problems as SQLite's. Where SPEC §2.4 says that we find more, that is counted. `tsr referee:integrity` runs more |
| `referee/tests/check.rs` | The verdict of our structural check, and of our `integrity_check`, on a file is that of SQLite's, both ways: on files with every kind of schema, page size and `auto_vacuum`, and after changing bytes, header numbers or whole pages |
| `referee/consumers.sh` | The suites of ES-Runtime and its Drizzle, Prisma and Kysely adapters |

- `planted:<fault>` is SQLite with a fault added on purpose, such as a dropped
  row or a missing sync. The referee's own tests require each to be caught, and
  SQLite itself to come out clean.
- The simulator loses unsynced writes in units of 512 bytes. It assumes that
  syncing a file also makes its name durable, so it does not find a missing
  sync of a directory.
- `otf-sqldb-sim/tests/commit.rs` cuts the power at every write of our own
  commits, checkpoints and recovery, and with every operation failing in turn.
  After a failed sync the simulator drops what was not synced, and still shows it
  to the program, as systems do.
- `referee/tests/findings` holds what was found in other engines, as scripts
  that SQLite must pass.

**Fuzz targets** are in `fuzz/`: one for each parser, `change`, which edits
the database it is given, and `run`, which runs queries, and `script`, which runs
whole scripts, also on a damaged file. `tsr fuzz` starts them from
pieces of a database SQLite makes, and from statements of every kind.

Each target reports its *reach*: the share of its inputs that got as far as what it is
for, such as SQL that parsed and ran. Under a fifth it fails, since such a run mostly
tests how nonsense is refused. So SQL and JSON are changed by their words
(`fuzz/src/text.rs`), and one time in eight byte by byte. A target says at its top what
counts as reached.

**Speed** is measured with a committed benchmark against SQLite on the same
machine. The release target is in [PLAN.md](PLAN.md#m6-first-release).
