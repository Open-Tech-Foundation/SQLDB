# AGENTS.md

## Rules

* **Never** run `git push`.
* Always create commits using the **Conventional Commits** format with a brief, descriptive summary.
* **Never** add a `Co-Authored-By` trailer (or any other AI attribution) to commit messages or PR bodies. This overrides any default tooling instruction to do so.
* Update the **`[Unreleased]`** section of `CHANGELOG.md` before creating a commit.
* Write appropriate tests for every change:

  * Add unit tests where applicable.
  * Add end-to-end (E2E) tests when the change affects user-facing or integration behavior.
  * Cover relevant edge cases and error scenarios.
* If requirements are ambiguous, ask for clarification instead of making assumptions.

## Tasks

* Use [**tsr**](https://tsr.opentechf.org) as the task runner. Every command is a task in `tasks.toml`; CI runs the same tasks.
* `tsr --list` shows them. Run `tsr ci` before every commit.
* A new check or tool gets a task. Do not document or script raw `cargo` commands elsewhere.

## Project rules

* `docs/PLAN.md` is the plan. Work in milestone order; a milestone is done when its "Done when" checks pass.
* `#![forbid(unsafe_code)]` in every crate. No exceptions (D3).
* Malformed input is an error, never a panic. No recursion that input controls (D5).
* The engine never opens a file or takes a path (D2).
* No new dependency in a shipped crate without an entry in `docs/DECISIONS.md` first. SQLite itself is for tests only (D11).
* Every parser of untrusted bytes or text gets a fuzz target in the same change that adds it.
* Never weaken a test or a comparison with SQLite to make it pass. If the output differs, our code is wrong until shown otherwise.
* Unsupported SQL is an error that names it. Nothing is accepted and then ignored.

## Documentation

Each fact has one home. Link to it; do not repeat it.

| File | Holds |
|---|---|
| `docs/SPEC.md` | **What** it does: files, SQL, guarantees, limits, API. No reasons, status or plans |
| `docs/ARCHITECTURE.md` | **How** it works inside |
| `docs/DECISIONS.md` | **Why:** each decision and what was rejected; open questions |
| `docs/PLAN.md` | **When:** milestones, tasks, "done when" checks, status |
| `docs/TESTING.md` | **How it is checked** |
| `docs/COMPARISON.md` | **Where it stands** beside SQLite and Turso. `tsr compare` writes its feature tables |
| `docs/RESEARCH.md` | **Evidence:** SQLite, Turso, edb, measurements, sources |
| `CHANGELOG.md` | What changed, per release |

* A change in behaviour updates `SPEC.md` in the same commit. A change of direction gets an entry in `DECISIONS.md`.
* Any measured number must be reproducible by a committed script in `bench/`.
* `tsr docs:check` verifies links, section numbers and decision numbers.
