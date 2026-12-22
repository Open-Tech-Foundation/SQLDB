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

**Speed** is measured with a committed benchmark against SQLite on the same
machine. The release target is in [PLAN.md](PLAN.md#m6-first-release).
