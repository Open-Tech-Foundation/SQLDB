# SQLDB — Decisions

ADR-style log. New decisions are appended; superseded ones are marked, not
deleted. Each is **Accepted** unless it says otherwise. The evidence behind them
is in [RESEARCH.md](RESEARCH.md).

## D1: SQLite's file format, exactly
2026-12-22. Any file SQLDB writes opens in SQLite and passes its
`integrity_check`. Developers inspect, back up and move databases with existing
tools, and it gives every test an exact referee.
*Rejected:* a format of our own. edb already has one, for those who do not need
SQLite files.

## D2: The engine never sees a path
2026-12-22. The host hands it the database, the WAL and the locks. `VACUUM INTO`,
`ATTACH` and temporary files are how an engine gets around a sandbox.
*Rejected:* checking paths inside the engine, which one missed call defeats.

## D3: No `unsafe` in any crate
2026-12-22. `#![forbid(unsafe_code)]` everywhere, the file and locking crate
included. Most serious SQLite CVEs are memory errors in C. Our few dependencies,
like Rust's standard library, contain `unsafe` of their own, which is one reason
they are few.
*Rejected:* reviewed `unsafe` in the operating-system crate, for mapped memory
(D13).

## D4: WAL only
2026-12-22. SQLDB never writes a rollback journal; it reads one to recover a file.
One crash-recovery design to prove, readers never block the writer, and SQLite's
documentation calls WAL far more forgiving of a disk that reorders writes.
*Rejected:* supporting both, which doubles the recovery paths.

## D5: No recursion that input controls
2026-12-22. In parsing, planning, running or freeing. A stack overflow cannot be
caught in Rust; it ends the process. It is behind three CVEs fixed in SQLite
3.54.0, and we met it in Turso.
*Rejected:* a depth limit alone. SQLite had one, and inputs it did not count got
past it.

## D6: Every resource has a limit, on by default
2026-12-22. A legal query can still use all the memory or run for ever.
*Rejected:* SQLite's defaults, which are generous and leave memory unlimited.

## D7: A verified bytecode program on a register machine
2026-12-22. It can stop at any instruction for limits and cancelling, and its
memory is counted.
*Rejected:* a tree of iterators, which recurses with the depth of the plan.

## D8: Extensions are chosen at build time
2026-12-22. They are Rust crates the host registers. A library loaded from a file
is arbitrary code execution.

## D9: Safe settings are the defaults
2026-12-22. Foreign keys on, double-quoted strings refused, schemas untrusted,
unknown pragmas refused. SQLite keeps the opposite for old applications, and says
so. The full list is SPEC §2.4.

## D10: Ordinary tables stay; `STRICT` is not the default
2026-12-22. `STRICT` allows six type names. Prisma writes `DATETIME`, `DECIMAL`,
`BOOLEAN` and `JSONB`, and SQLite cannot open a strict table that uses them.
*Rejected:* making every new table strict, the first proposal.

## D11: SQLite is the referee from the first commit
2026-12-22. The C library is a test tool only, in a separate workspace. "Looks
right" is not evidence for a database.

## D12: A synchronous engine
2026-12-22. Over a synchronous storage trait; hosts run it on a thread of their
own. Suspending inside a B-tree change is a large source of bugs, and local files
gain little from asynchronous reads.
*Rejected:* asynchronous from the start, as Turso is.

## D13: Live sharing is between programs using SQLDB
2026-12-22. SQLite tools are locked out while they run. Sharing live with SQLite
needs its memory-mapped index, and so `unsafe` (D3). This is the one capability
given up for it. The cost is one lock and a small read or two per transaction,
and a WAL index in each program's memory.
*Rejected:* mapped memory; reading `-shm` as an ordinary file while SQLite maps
it, which cannot be shown to be consistent; and no sharing at all, since servers
overlap during a deploy.

## D14: Group commit first, then `BEGIN CONCURRENT` by page
2026-12-22. Group commit removes the usual bottleneck, the disk
sync, with no change for applications. Overlapping transactions come after 0.1,
finding conflicts by page. The file and WAL stay standard, recovery stays the
same, it works between programs, and checking what was read makes it serializable.
*Rejected:* row versions in memory with a log of their own, as Turso has: a second
recovery path, a file SQLite cannot read, weaker isolation, and far more code.
*Accepted cost:* clients adding rows to the end of one table can conflict.

## D15: One crash simulator, shared with edb
2026-12-22. The crash simulator and fault injection are one crate,
`otf-sqldb-sim`, used by both and never shipped. It models plain numbered files
and knows nothing of either engine. A small adapter joins it to an engine, or it
reads an `strace` of one, which runs unmodified over its real file code.
*Rejected:* sharing the storage interface too, the first proposal. edb's has one
file and no locks, ours is public API that hosts implement, and a change for one
product would break the other. Sharing the pager or B-tree: edb copies pages on
write and has no WAL, so neither can read a SQLite file.

## D16: The name
2026-12-22. SQLDB, crates `otf-sqldb-*`. "SQLite" is someone else's name; we say
"compatible with SQLite files" and nothing closer.

## D17: What is left out, and why
2026-12-22. The list is SPEC §3.
- **Opens files by name from SQL:** `ATTACH`, `VACUUM INTO`, temporary files (D2).
- **Runs or corrupts:** `load_extension()` runs arbitrary code (D8);
  `writable_schema` lets SQL damage the file.
- **Mapped database files:** an I/O error or a shortened file becomes a crash, and
  mapping needs `unsafe` (D3).
- **Writing `auto_vacuum` files:** they hold pointer-map pages that every write
  must keep right, or the file is corrupt. Few files use them.
- **Legacy:** UTF-16 doubles the text code; shared-cache mode is discouraged by
  SQLite itself; FTS5 replaced FTS3 and FTS4; the rest is obsolete.

Kept although it is loose: a column in neither `GROUP BY` nor an aggregate, since
applications rely on SQLite's documented `min()` and `max()` form.

## D18: The host answers for its locks, network drives included
2026-12-22. File locks often do not hold on network drives, and writing without
them damages a database. The engine sees only the `Storage` trait, no path or
file, so it cannot tell where the bytes are. The trait therefore requires locks
that hold and syncs that last, and an implementation that cannot promise them
must fail. The engine writes only under a lock it was given. `otf-sqldb-os`, which
has the file, refuses to write on the network file systems it recognises.
*Rejected:* a refusal in the engine, the first proposal, which it cannot carry
out; asking the host "is this a network drive?", as the question that matters is
whether its locks hold.
*Accepted cost:* some network drives look local, and a host can be wrong about its
own locks. Neither can be detected.

## D19: `rustix`, for one lock on Linux
2026-12-23. On Linux SQLite takes `fcntl` locks, and those of the standard library
do not meet them: SQLDB would lock out itself only, and a SQLite tool could write
at the same time. `rustix` has the call behind a safe function. `otf-sqldb-os` uses
it for that alone, on Linux only; macOS and Windows need just the standard library.
It brings `bitflags` and `linux-raw-sys`, and for other processors `errno` and
`libc`. A host with its own storage does not get it.
*Rejected:* only the standard library's lock, which leaves SQLite in; `libc` or
`nix`, where we would write `unsafe` (D3) or take in more code.

## D20: SQL can write to `sqlite_sequence` and `sqlite_stat1`
2026-12-23. The file format has both tables, so they stay as SQLite has them. A dump
of SQLite's fills them with ordinary SQL, and could not be restored otherwise. No
value in them can damage a file, and the host's policy is still asked.
*Rejected:* tables of our own, which SQLite would not keep up to date, and without
`sqlite_sequence` it takes a file for damaged; refusing the writes, the first plan.
*Accepted cost:* what they hold is never to be trusted.

## D21: A primary key is never `NULL`, and the file says so
2026-12-24. SQLite allows `NULL` in most primary keys, an old bug it keeps for
compatibility. A table that SQLDB creates does not. `NOT NULL` is written into its
stored definition, behind the type of each column of the key that could be `NULL`, so
SQLite holds to the same rule in that file. Tables that exist keep what they allow. The
wider rule: where SQLite keeps a fault for old programs only, we do the safe thing, as
long as the file stays an ordinary one.
*Rejected:* only refusing `NULL` ourselves, as SQLite would still let it in; allowing
it, as SQLite does.
*Accepted cost:* the stored SQL is not letter for letter what was typed. A tool that
compares the two sees a difference. To be looked at again if an ORM objects.

## D22: The host gives the clock, the time zone and the randomness
2026-12-24. SQL can ask for the time now, for local time and for random bytes, and the
library belongs to no runtime. `Host` is a trait for the three. What is there without
asking uses the standard library only: the system's clock, no time zone, and random
bytes from a keyed hash whose key comes from the system. Those are hard to guess, but
nobody promises that, so a program that makes tokens in SQL brings its own.
*Rejected:* a dependency for secure randomness or for time zones, which every user
would carry; reading `/dev/urandom` or `/etc/localtime`, as the engine opens no file (D2).
*Accepted cost:* `'localtime'` is an error until a host knows the zone.

## D23: `PRAGMA foreign_keys` within a transaction does nothing
2026-12-29. As in SQLite: no effect and no error. Migrations are written against that, and those of
`drizzle-kit` set it within the transaction that runs them.

*Rejected:* an error, which stopped such migrations; letting it take effect there, as a
migration that SQLite runs with its foreign keys on would then lose their protection.
*Accepted cost:* the one setting that is accepted and then ignored.

---

## Open questions

Each has a recommendation, and becomes a decision above when settled.

| # | Question | Recommendation | Needed by |
|---|---|---|---|
| Q2 | Sorting data larger than the memory limit needs a temporary file | Leave out of 0.1, with a clear error. Later, one encrypted scratch file from the host, which keeps D2 | M4 |
| Q4 | Encryption in 0.1 | Include it as experimental, until an outside review | M6 |
