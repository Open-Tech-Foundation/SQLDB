<div align="center">

# SQLDB

***Embedded SQL database for Rust, compatible with SQLite files: pure Rust, no unsafe, built for untrusted input***

[Specification](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/SPEC.md) | [Plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md) | [Decisions](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/DECISIONS.md)

</div>

<div align="right">

*An [Open Tech Foundation](https://opentechf.org/) project*

</div>

> The database runs inside your program and keeps everything in one SQLite file.
> The engine cannot open files itself: your program hands it the ones it may use.

> [!WARNING]
> **In development, and not for real data yet.** Tables, queries, transactions,
> foreign keys, triggers, window functions and `ALTER TABLE` work; `VACUUM` and
> `ANALYZE` do not. Progress is in the [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

## Why SQLDB

| Need | How SQLDB is designed to meet it |
| --- | --- |
| 📁 **Your files stay SQLite files** | The same file format, so existing tools can open, inspect and back up a database. |
| 🔒 **Safe on hostile input** | `unsafe` is forbidden in every crate; hostile SQL or a damaged file is an error, never a crash. |
| 🚪 **No way out of the sandbox** | The engine has no operation to open a file or load a library. |
| 🚦 **Limits by default** | Query size, nesting and memory are bounded; queries can have deadlines and be cancelled. |
| ⚡ **Made for servers** | Readers never wait for the writer, waiting commits share a disk sync, and several processes can use one file. |
| 🧪 **Checked against SQLite** | Random queries, damaged files and simulated power cuts, compared with SQLite itself. |

## Where it stands

| | **SQLDB** | SQLite | Turso 0.8.4 |
| --- | --- | --- | --- |
| **State** | In development | Decades in use | In production use, before 1.0 |
| **Written in** | Rust, no `unsafe` | C | Rust, with `unsafe` |
| **Used from** | Rust | Nearly every language | Several languages |
| **File format** | SQLite's | SQLite's | SQLite's |
| **SQL features** | About four fifths so far | All | Most |
| **SQL Logic Test, wrong answers** | 0 of 5.9 million | 0 | 34 |
| **Writers at one time** | One; waiting commits share a sync | One | Several |
| **SQL can open files or load code** | Never | Yes | Yes |
| **Foreign keys** | On by default | Off by default | Off by default |
| **Memory limit** | On by default | Optional | None documented |

If you need a proven database today, use SQLite. Feature by feature, with the test
results: [COMPARISON.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/COMPARISON.md).

## Crates

None is published yet.

| Crate | Role |
| --- | --- |
| `otf-sqldb` | **Start here.** The public API |
| `otf-sqldb-engine` | Schema, planner, execution, functions, extension traits |
| `otf-sqldb-syntax` | SQL parser |
| `otf-sqldb-storage` | Page cache, B-trees, write-ahead log, recovery |
| `otf-sqldb-format` | The file format: pure functions over bytes |
| `otf-sqldb-os` | Files and locks for Linux, macOS and Windows |
| `otf-sqldb-fts` | Full-text search, after the first release |

## Design

| Pillar | In one line |
| --- | --- |
| **The host does the I/O** | Files, locks, clock and randomness come from your program. |
| **Write-ahead log only** | One crash-recovery path to prove. |
| **No recursion on input** | Deep nesting cannot overflow the stack. |
| **Verified programs** | Each query becomes a small program, checked before it runs and stoppable at any point. |
| **Nothing silently ignored** | Unsupported SQL is an error that names it. |

## Built for

[**ES-Runtime**](https://github.com/Open-Tech-Foundation/ES-Runtime), the Open
Tech Foundation's server JavaScript runtime, will be its first user. SQLDB itself
depends on no runtime.

For an embedded database without SQL, see
[**edb**](https://github.com/Open-Tech-Foundation/edb).

## Documentation

| Doc | Purpose |
| --- | --- |
| [SPEC.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/SPEC.md) | Files, SQL, guarantees, limits, API |
| [COMPARISON.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/COMPARISON.md) | Beside SQLite and Turso: features, tests, design |
| [ARCHITECTURE.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/ARCHITECTURE.md) | Crates, storage, concurrency, query engine |
| [DECISIONS.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/DECISIONS.md) | Each decision and what was rejected |
| [PLAN.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md) | Milestones and their checks |
| [TESTING.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/TESTING.md) | How it is checked |
| [RESEARCH.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/RESEARCH.md) | Lessons from SQLite, Turso and edb |
| [SECURITY.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/SECURITY.md) | Reporting a vulnerability |
| [CHANGELOG.md](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/CHANGELOG.md) | What changed, per release |

## Develop

```sh
tsr ci            # what a pull request must pass
tsr compare       # features beside SQLite and Turso, into docs/COMPARISON.md
tsr docs:check    # links, section numbers and decision numbers
tsr bench:commit  # durable commits per second, separate and grouped
```

Tasks are defined in `tasks.toml` and run with [tsr](https://tsr.opentechf.org).

## License

Apache-2.0 — see [LICENSE](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/LICENSE) and [NOTICE](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/NOTICE).

SQLDB is not affiliated with the SQLite project or with Turso.
