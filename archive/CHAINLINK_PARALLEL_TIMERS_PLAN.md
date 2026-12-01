# Chainlink Parallel Timers — Decomposition Plan

**Parent:** chainlink #236
**Date:** 2026-05-16
**Goal:** Replace chainlink's singleton "one active timer" model with concurrent per-issue timers, unblocking the exomonad TL's parallel-delegation pattern.

## Why this decomposition

The work spans two repos (chainlink source, exomonad MCP wrappers) and three layers (DB schema, DB API, CLI surface), plus tests and docs. A naive single-issue spec produces a sprawling PR. Splitting along the natural seams gives:

- Clear ownership per subissue
- Real parallelism (Wave 1 has two independent leaves; Wave 3 has two)
- Cheap rollback if any one piece goes sideways
- A reviewer can hold the full diff in head, per subissue

## Tree

```
#236 (parent — parallel timers)
│
├─ Wave 1 (no blockers, parallel)
│   ├─ A. DB schema + migration                         [chainlink]
│   └─ B. Audit exomonad MCP timer wrappers (research)  [exomonad, worker]
│
├─ Wave 2 (blocked by A)
│   └─ C. DB API: get_active_timers() + per-issue idempotency
│
├─ Wave 3 (blocked by C)
│   ├─ D. CLI surface: start/stop/show/list semantics
│   └─ E. JSON output schema breaking change + CHANGELOG
│
└─ Wave 4 (blocked by B, D, E)
    ├─ F. Exomonad MCP wrapper update (conditional on B)
    ├─ G. Test matrix: unit + migration + proptest
    └─ H. Docs: README, --help, root.md, CLAUDE.md
```

## Subissue specs

### A. DB schema + migration

**Repo:** `<chainlink-repo>`
**Blocks:** C, G
**Estimated complexity:** Small. May be a no-op at the SQL level if the singleton is purely a code-level invariant.

**Why first:** every other layer reads from the DB; the schema's shape is the contract.

**Scope:**
- Inspect `chainlink/src/db/` to find the timer table definition.
- Determine whether the singleton invariant is enforced by a `UNIQUE` constraint, a `WHERE stopped_at IS NULL` partial index, or only in application code.
- If enforced in schema, add a forward migration that lifts the constraint, allowing multiple `stopped_at IS NULL` rows per `(issue_id)` only one at a time but allowing many rows total across issues.
- If enforced in code only, add no schema change; close with a clear comment that the schema already supports concurrent timers.
- Always: assert via a migration test that existing DBs from the previous release open cleanly.

**Anti-patterns:** Do not drop the table and recreate. Do not silently replay old timer history. Do not add a `current_timer_id` column anywhere — that re-introduces the singleton.

**Done:** schema (if changed) migrated; migration test passes; comment in code explains the new invariant in one line.

### B. Audit exomonad MCP timer wrappers

**Repo:** `<repo-root>`
**Spawn type:** `spawn_worker` (research only, no PR)
**Blocks:** F
**Estimated complexity:** Tiny. A `grep`, a read, and a paragraph.

**Why first:** F's spec hinges on whether exomonad's wrappers already pass issue IDs through correctly. We need that answer before committing F's design.

**Scope:**
- `grep -rn 'chainlink_timer\|chainlink.*timer' rust/ haskell/ .exo/`
- Read every hit. Classify each as: (a) already passes issue ID through, (b) assumes singleton, (c) ambiguous.
- Produce a report posted to issue B with:
  - List of files/lines touched
  - The classification per call site
  - A recommendation: "F is necessary" / "F closes as not-needed"

**Anti-patterns:** Do not edit any code. Do not propose changes — that's F's job.

**Done:** report comment on issue B; recommendation explicit; F's existence-or-closure decided.

### C. DB API: get_active_timers() + per-issue idempotency

**Repo:** chainlink
**Blocks:** D, E
**Blocked by:** A
**Estimated complexity:** Small.

**Scope:**
- Add `Database::get_active_timers() -> Result<Vec<(IssueId, DateTime<Utc>)>>` next to the existing `get_active_timer`.
- Add `Database::get_active_timer_for_issue(IssueId) -> Result<Option<DateTime<Utc>>>` for per-issue lookup.
- Keep `get_active_timer()` for now (other callers may use it); mark it `#[deprecated]` with a note pointing to the plural form.
- Add unit tests for both new methods.

**Anti-patterns:** Do not delete `get_active_timer()` in this issue — that breaks consumers that haven't migrated. Deprecation now, removal later. Do not add caching; the DB call is cheap and the agent count is small.

**Done:** new methods land with tests; old method deprecated; nothing else changes.

### D. CLI surface: start/stop/show/list semantics

**Repo:** chainlink
**Blocked by:** C
**Estimated complexity:** Medium. Touches `commands/timer.rs` and its tests.

**Scope:**
- `timer start <ID>`: remove the auto-stop branch at `commands/timer.rs:15`. Error if a timer for the same issue is already running. Allow if any other issue's timer is running.
- `timer stop <ID>`: make `<ID>` required. Error if no timer is active for that issue.
- `timer stop --all`: stops every active timer. Idempotent (no error if zero active).
- `timer show`: when invoked with no args, prints a table of all active timers (issue ID, started_at, elapsed). When invoked with `<ID>`, prints just that issue's timer (or "no active timer for issue N" if absent).
- `timer list`: alias for `timer show` with no args. Same output.

**Anti-patterns:** Do not implicitly target "the only active timer" when there is exactly one. The semantics must hold even when there are zero or many.

**Done:** all four commands behave as described; existing tests updated; new tests added per § Test matrix in #236.

### E. JSON output schema breaking change + CHANGELOG

**Repo:** chainlink
**Blocked by:** C
**Estimated complexity:** Tiny.

**Scope:**
- `timer show --json` returns an array of objects, not a single object. Even with one timer active.
- `timer show <ID> --json` returns a single object (or `null`).
- Add a CHANGELOG entry under "Breaking" calling out the shape change.
- Consider whether to gate behind `--format=array` for one release before flipping. Recommend: just flip, since chainlink's user count is small and the new shape is the right shape.

**Anti-patterns:** Do not provide both shapes via a flag long-term. Pick one shape, document it.

**Done:** array shape lands; CHANGELOG mentions the break; one short note in README.

### F. Exomonad MCP wrapper update (conditional)

**Repo:** exomonad
**Blocked by:** B (audit), D (CLI surface stable)
**Estimated complexity:** Depends entirely on B's findings.

**Decision rule:**
- If B reports "wrappers already pass issue IDs through correctly" → close F immediately as not-needed, link the report.
- If B reports "wrappers assume singleton anywhere" → file the patch issue with the exact list of call sites from B's report.

**Scope (if needed):** update each flagged call site to pass an issue ID into `timer stop`. Add a regression test asserting the wrapper produces the right CLI args.

**Done:** wrappers conform to the new CLI; tests pin the call shape; the TL can call `chainlink_timer_start` and `chainlink_timer_stop` on different issues concurrently with no interference.

### G. Test matrix: unit + migration + proptest

**Repo:** chainlink
**Blocked by:** D, E
**Estimated complexity:** Medium.

**Scope:**
- Unit tests covering every case in #236's Verify section:
  - Start A, start B → both active.
  - Stop A while B running → only B remains.
  - `start A` while A already running → error.
  - `stop A` when A has no timer → error.
  - `--all` stops everything.
- Migration test: open a DB created by the pre-change binary, run the new binary, verify history intact, verify new concurrent-start works.
- Extend the existing proptest at `db/proptest_tests.rs` to model concurrent timers (the model is now a map of issue→start time rather than `Option<(issue, start)>`).
- CI must run all of these.

**Anti-patterns:** Do not test only the happy path. The error paths (double-start, stop-nonexistent) are the easy-to-miss bugs.

**Done:** all tests pass; CI green; proptest finds no shrinkable counterexample over 256 cases.

### H. Docs: README, --help, root.md, CLAUDE.md

**Repo:** chainlink (most), exomonad (one section)
**Blocked by:** D, E, G
**Estimated complexity:** Tiny.

**Scope:**
- chainlink README: update the `timer` section to describe the per-issue model.
- `timer --help`, `timer start --help`, `timer stop --help`, `timer show --help`: update to reflect the required `<ID>` arg and new flags.
- exomonad `.exo/roles/devswarm/context/root.md` § Chainlink Coordination: clarify that the TL should start a timer per spawned child and stop it per completion, now that the CLI supports it.
- exomonad `CLAUDE.md` § Cost Model: optional one-line mention that per-issue timers are how stuck-detection budgets are tracked.

**Anti-patterns:** Do not document the old behavior with a deprecation notice — the singleton model never had a reason to exist; pretend it didn't.

**Done:** docs accurately describe shipping behavior.

## Sequencing summary

| Wave | Subissue | Repo | Blocked by | Type |
|------|----------|------|------------|------|
| 1 | A | chainlink | — | leaf |
| 1 | B | exomonad | — | worker (research) |
| 2 | C | chainlink | A | leaf |
| 3 | D | chainlink | C | leaf |
| 3 | E | chainlink | C | leaf |
| 4 | F | exomonad | B, D | leaf (conditional) |
| 4 | G | chainlink | D, E | leaf |
| 4 | H | both | D, E, G | worker |

## Risk register

- **A's schema work may surface that the singleton is enforced somewhere subtle** (a unique index on a partial column we missed). If so, the migration is larger than expected. Mitigation: A explicitly inspects all `CREATE TABLE` and `CREATE INDEX` statements before declaring no-op.
- **B's audit may reveal exomonad has multiple singleton assumptions** in places we didn't expect (poller, watcher). Mitigation: B's report explicitly enumerates everything, and F can be subdivided if the surface is wider than one call site.
- **D's CLI breaking change may affect chainlink users outside exomonad.** Mitigation: E's CHANGELOG entry is the upstream-facing communication; the user count is small enough that a hard cutover is acceptable.
- **G's proptest extension may surface latent bugs** in the existing timer code that the singleton model hid. Mitigation: those bugs are real and worth fixing — file follow-ups, don't suppress.

## Out of scope

- Cross-machine timer sync (timers are local to the chainlink DB).
- Timer pause/resume semantics.
- Aggregated "total time on issue across all timer sessions" reporting (already exists via history; not affected by this change).
- Replacing the timer model with an event-sourced log (separate, much larger refactor).
