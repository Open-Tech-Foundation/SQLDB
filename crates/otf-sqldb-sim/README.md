# otf-sqldb-sim

Crash simulation and fault injection for storage engines. It records what an
engine does to its files, cuts the power at every point, and gives back the files
as a disk could have left them: unsynced writes lost, reordered or torn.

It knows nothing about any engine. Two ways in:

- **A trace** of a program's system calls, taken with `strace`. The engine runs
  unmodified, over its real file code.
- **An adapter** to the engine's own storage interface. `SimStorage` is SQLDB's.

A test tool for [SQLDB](https://github.com/Open-Tech-Foundation/SQLDB) and
[edb](https://github.com/Open-Tech-Foundation/edb). It is never published.
