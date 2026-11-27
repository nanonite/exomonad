# Programmatic TL Controller

`tl_loop/` is the programmatic tech-lead controller that replaces the
interactive TL orchestration loop. It owns the controller finite state machine
and calls the Rust ExoMonad runtime over its Unix-domain socket (UDS) boundary.

This package is the shipped controller for the M8 TL-as-loop architecture.
Runtime dependencies remain standard-library-only; development tools are
declared in `pyproject.toml`. The controller is launched by the default TL
window and can also be run directly for bounded tests and replay.

All I/O stays in Rust. Python owns controller decisions and pure state/event
transitions, while Rust remains responsible for sockets, processes, files,
ledger access, agent lifecycle, and every other external effect.

## Strict type-checking ratchet

The type-checking contract is the strict configuration in
`tl_loop/pyproject.toml`:

```bash
mypy --config-file tl_loop/pyproject.toml tl_loop
```

Run it through `just tl-loop-typecheck` from the repository root. The recipe
invokes `scripts/check_typecheck_ratchet.py`, which runs exactly that command
and compares the result with `tl_loop/typecheck-baseline.json`. The baseline
stores error counts per `(file, mypy error code)` pair, never line numbers or
messages. It is a ceiling that may only shrink: a new pair, a higher count, or
a stale baseline higher than the current count all fail the check. Counts are
per `(file, code)`, so swapping one error for another of the same code in the
same file passes, and a fix plus a new error of the same code in the same file
cancel out; that tolerance is a property of the design. `just test` includes
the recipe, and `just pre-commit` reaches it through `test`, so a regression
blocks the normal gates and the ratchet runs once. The target is the whole
`tl_loop` package, including its tests; `scripts/` is not checked as a
separate target, although mypy follows imports into it.

After fixing errors, lower the ceiling with:

```bash
tl_loop/.venv/bin/python scripts/check_typecheck_ratchet.py --project-root . --update
```

The normal update refuses to raise any count. `--allow-increase` exists only
for a deliberate, reviewed exception. `--update` records the installed mypy
version in the baseline. Do not add `# type: ignore`, per-file
`ignore_errors`, or line-number baselines to satisfy this check.

The baseline is only valid for the pinned `mypy==2.3.0` in
`tl_loop/pyproject.toml`. The baseline records that version in
`mypy_version`, and the check fails before comparing counts when the installed
mypy differs, naming both versions. The version in `tl_loop/pyproject.toml`,
the baseline's `mypy_version`, and the installed mypy must agree. Raising the
pin must happen in the same commit that regenerates the baseline, with
`--update --allow-increase` only if the new mypy reports more errors, and the
commit message must say why.

CI runs the recipe in the `typecheck` job of `.forgejo/workflows/ci.yml`: it
creates a throwaway virtualenv, installs the `dev` extra's dependencies
directly (`pytest`, the pinned `mypy`, and `ruff`, mirroring
`tl_loop/pyproject.toml`), and runs `just tl-loop-typecheck` with `EXOMONAD_PY`
pointing at that virtualenv's python. It does not install the `tl-loop` package:
the package has no runtime dependencies and the job imports nothing from the
installed wheel, so installing `./tl_loop[dev]` only built an empty wheel. The
`tests/e2e/typecheck-ci/` contract test checks that the job's pins still match
this file's `dev` extra.

The runtime creates per-run state under `.exo/tl-loop/<run_id>/`. That directory
is runtime state, not Python source, and must never be used as the package code
location.

When controller startup captures a plan, it passes the exact bytes to
`exomonad record-plan-snapshot`. Rust holds the plan transition lock, rejects
an existing transition journal, and owns snapshot and digest persistence.
Python does not write either identity file, including after `--wait-for-plan`.

## RLM judgment boundary

The tl_loop.rlm boundary is for bounded structured judgments only. Its
backend receives a stateless RlmRequest with tools=() and cannot be given
an effect client, agent spawner, or filesystem capability. Responses are
validated with closed-key output schemas; invalid responses retry at most three
attempts and then raise JudgmentFailed.

Each attempt is recorded with the model, input hash, token counts, latency,
attempt number, replay flag, and redacted validated result. For roles.tl calls,
the RLM role ledger charges observed tokens through `RunStore.charge_role_tokens`
into `budgets.ledger.role_spent` before the result can drive another controller
action. A response that crosses the configured ceiling is still charged, then
parks the judgment; a restored run refuses another call once spend has reached
the ceiling. Replay entries are keyed by the canonical hash of the judgment
name, inputs, model, and output schema, so hermetic tests can avoid network
access.

Every model choice supplies its resolved context_length. RLM reserves
floor(context_length * 0.8) using integer arithmetic. Plain input mappings
are one required section; callers that need compaction pass the explicit
sections envelope with name, content, priority, and required fields. Sections
are rendered in descending priority and optional sections are removed in
ascending priority until the deterministic prompt fits. Required overflow
raises ContextOverflow instead of truncating content. Provider token counters
may be injected; otherwise canonical JSON is counted at four UTF-8 characters
per token, and the method, final count, budget, and dropped section names are
recorded in every RLM event.

## RLM decomposition boundary

tl_loop.rlm.decompose.decompose is the only M6.3 entry point for turning a
root specification into SliceSpec records. It receives the resolved model
choice by dependency injection; the root specification cannot select a
harness, model, budget, or parallelism. The model returns only the closed
slices schema. Python rejects duplicate or overlapping ownership paths,
unknown dependencies, cycles, missing test plans, and repository-escaping
paths. Each cross-field violation is fed back with a retry ordinal so replay
does not suppress a fresh corrective attempt. Exhaustion raises
DecompositionParked with ParkCause.RETRIES_EXHAUSTED; no malformed
decomposition reaches run state.

## RLM review adjudication boundary

tl_loop.rlm.adjudicate.adjudicate_review receives the diff, comments,
criteria, and exact reviewed head through an injected model choice. It runs only
for review events that carry no reviewer verdict, and only when
`TLLoopConfig.review_model_choice` is set; the shipped runner sets none, so a
direct reviewer verdict (the reviewer's own GO / GO-WITH-NITS / NO-GO) is the
production decision and no model adjudicates it. The diff
and criteria remain required RLM sections, so ContextOverflow stops the call
before a compacted-away diff can be judged. The model output is closed to GO,
GO-WITH-NITS, and NO-GO with structured reasons and an echoed head. Python
loads the canonical review policy and applies minimum-round, external-path,
line-count, and complexity gates; a GO behind a gate is marked
second_review_required and is not mergeable. GO-WITH-NITS remains mergeable
and its nit reasons are stored in durable per-head `review_findings` state.

Review submission and validation are separate durable facts. A slice's
`review_evidence` records the Forgejo review identity, exact PR head, verdict,
immutable `submitted_at`, and renewable `validated_at`. Controller startup may
revalidate an expired exact-head verdict from the authoritative watcher
snapshot; it must not create a new review round, charge budget, or spawn a
reviewer. The pure `RevalidateReview` and `ReviewValidated` transitions update
only validation state and advance the run `state_version` once. Legacy
verdicts without validation evidence are marked `review_validation_required`
by migration and remain quiescent until authenticated, exact-head evidence is
observed. Newer same-head review IDs supersede older evidence, while older or
already-fresh observations are no-ops.

## Checkpoint and resume layout

Each run is persisted at `.exo/tl-loop/<run_id>/run.json`; the shared writer
lock is `.exo/tl-loop/run.lock`. `tl_loop.state.store.resume()` reconstructs
the immutable recursive `plan_manifest`, FSM, slice map, budget ledger, and
event-log replay offset from that file. The manifest records the complete
scope/node declaration, stable source ordering, branch ownership, integration
targets, ordered stages, and nested child-manifest digests. Every persisted
slice carries its exact manifest node ID and revision. Each leaf in an input
plan must explicitly declare `chainlink_issue_id` as a positive integer or
`null` when unlinked; omission is invalid, including in nested plans. Worker
and sub-TL nodes do not need synthetic issue IDs. A declared binding is
included in manifest identity and checkpoint state, so a revision cannot
reassign an already dispatched issue. Older manifests and checkpoints without
this field decode as unlinked. Issue identity comes only from this field; the
controller does not infer IDs from run-level configuration or slice names.
Recursive child runs receive no issue ID from their parent: each leaf must
declare its own binding. Invalid or duplicate explicit bindings
fail closed behind the `chainlink-issue-binding-reconciliation` gate. After
parent-branch sync, an unlinked merged slice durably records issue closure as
not applicable, makes no Chainlink call, resolves its CHANGELOG coverage (see
Durable post-merge recovery boundaries), and releases its lane.
Once a run exists,
external `plan.json` is only a candidate: an equal canonical digest is
accepted, a changed plan requires an explicit monotonic revision, and a
revision that mutates dispatched ownership or completed history fails closed.
Resume treats the checkpoint and event log as authoritative and performs no
server or network query. Legacy checkpoints receive deterministic manifest
bindings; ambiguous child kind or ownership is recorded as an actionable
recovery gate rather than guessed.

Active legacy manifests are upgraded only through
`tl_loop.state.legacy_manifest.reconcile_legacy_manifest`. The external plan
is a candidate, never authority: each existing scope/name binding must be
proved by the confirmed spawn intent and result, immutable declaration,
branch/worktree, publication and handoff coordinates, exact-head review, and
the current action journal. Nested scopes additionally require the child
checkpoint and its complete manifest digest. The atomic store mutation then
rebinds every slice to the canonical node and revision while retaining runtime
evidence and writes a bounded `legacy_manifest_migration` proof record. Missing
or conflicting evidence creates a deterministic `plan-manifest-migration`
gate and leaves the legacy checkpoint untouched; only a proven migration may
clear those gates.

## Startup re-confirmation of a parked slice

Startup reconciliation treats a parked slice as already decided and rebuilds no
other derived field for it. The one thing it may do is re-confirm the park the
slice already holds, and only when the authoritative watcher observation still
proves that exact cause: `pr_terminal_cause` classifies the snapshot and the
cause must equal the persisted `park_cause`. `_reconfirm_park` then re-runs
`park` on the unchanged slice. `park` resolves the escalation intent by
`(slice, cause, attempt)` under the writer lock and reuses the issue that intent
names, and an already-pending gate is re-used rather than opened a second time,
so a re-confirmation adds no second intent, no second Chainlink issue, and no
second gate. A read-only effect client re-confirms nothing at all.

A re-confirmation *does* emit `tl.slice_parked` again: re-emitting that
boundary is what shows the restarted controller reached the conclusion it had
already recorded. So `tl.slice_parked` is not a count of distinct parks -- one
park reconciled twice emits it twice, and the #1117 acceptance
(`tests/e2e/recursive-crash-convergence`) records `parks_after_restart: 2`
against `escalations_after_restart: 1` and one Chainlink issue. A consumer that
needs a park count must count escalation intents, gate names, or the durable
`park_cause`/`park_issue_id` on the slice, never the event stream.

A park whose observation no longer proves its cause -- the PR reopened or
merged, or its head became reachable again -- is left exactly as it is.
Reconciliation never resurrects a parked slice on an observation that no longer
supports the decision.

## Startup recovery consistency gate

Startup catch-up can replay a spawn row that belongs to the run generation
`exomonad init --recreate` replaced. A confirmed recreate renames the whole
active root directory to a top-level sibling named `root.invalid-*`, so the
predecessor root checkpoint and every nested child checkpoint stay readable as
archived evidence.

Operator repair tooling saves diagnostic snapshots beneath the reserved
top-level `repair-backups` directory
(`.exo/tl-loop/repair-backups/<snapshot>/`). That tree and every
`root.invalid-*` archive are copies, not live owners. The worktree-claim scan
excludes checkpoints beneath both through one shared predicate, and
`repair-backups` itself is reserved so `create` refuses it as a run id and no
live run can hide behind the exclusion.

A spawn row that carries no `controller_epoch` is classified as historical only
when every intent it names is a `dispatch_intent_id` recorded by an archived
checkpoint whose `run_id` is the current run. The row is retained in the audit
log as `spawn_history_audit` with reason `controller_generation_mismatch` and
acknowledged; it confirms no dispatch for the new generation. This is the same
outcome as a row that names a different `controller_epoch`.

The gate still opens with `spawn_confirmation_intent_mismatch` when the row
names an intent that matches neither the current generation nor any archived
generation of the run, and when a row that names the current controller epoch
carries any other intent. Archived evidence never overrides a current-generation
claim.

An archive that exists but cannot be read or parsed fails closed with
`spawn_confirmation_archive_unreadable`; it is never treated as historical
evidence. The controller reads archives without migrating or rewriting them.

## Terminal owner recovery from legacy spawn responses

A terminal provider-failure recovery proves the original invocation from the
one accepted `agent.spawned` row at the journal's checkpointed
`accepted_spawn_event_seq`; the saved spawn response is never rewritten. The
event must belong to the ledger run, be reported by the run identity
(`reporter == state.run_id`), and carry matching envelope and `data`
`invocation_id` values. Its intent, child agent, branch, runtime, model, and
effort are the only source of the original identity. Resume history may link a
later successor to that identity, but it never re-binds the original anchor to
the newer event.

The historical spawn response omits `agent_id` and carries a null
`invocation_id` plus null invocation handoff fields. That shape is accepted only
when the accepted event and the recorded spawn arguments corroborate the same
intent, child, branch, worktree, and normalized runtime. Both modern and legacy
responses require a non-empty absolute `worktree_path` that resolves to the
owner worktree, the exact owner and accepted-event `branch_name`, and a
supported runtime label equal to the accepted event runtime. A relative or
missing path never resolves against the controller's current directory.

Legacy classification is a positive projection check, not a missing-identity
default. The result must use only the pre-configured-route Haskell
`SpawnResult` keys (`worktree_path`, `branch_name`, `tab_name`, `issue_title`,
`agent_type`, `pane_id`, the invocation handoff keys, and the routing target
keys), and the request must use only the historical controller `spawn_leaf`
argument keys (`name`, `task`, `intent_id`, `agent_type`, `model`, `boundary`,
`context`, `read_first`, `steps`, `verify`). Any other key, including an
explicit null `agent_id`, `role_route`, a route fingerprint, or a future route
field, is modern provenance and must satisfy the complete modern identity
requirements.

The original-event scope check runs on every replay, including after a
successor has been adopted. Rust's `EventLog::append_with_seq` derives the
envelope `invocation_id` from `data.invocation_id`, so a genuine
`agent.spawned` row carries both values or neither; an envelope-only or
data-only row is rejected as conflicting evidence.

## Terminal owner recovery from historical resume receipts

A terminal-owner recovery continues from a confirmed `resume_blocked_leaf`
result. The receipt is classified before it is validated:

- **Modern** — the action carries a `route_fingerprint`, or the result carries
  any modern key (`id`/`agent_id`, `issue`, `intent_id`, `role_route`,
  `model`, `effort`, `generation`, `prior_invocation_id`), or the durable
  owner record for this exact successor carries `role_route`. These receipts
  use the full modern proof: the response owner, scope, and intent, the
  `agent.spawned` launch row, and the complete accepted route receipts.
  Missing fields never move a modern receipt onto the legacy path.
- **Supported historical** — the action has no route binding and the response
  is exactly the pre-launch-event projection. `agent` holds only
  `agent_type`, `branch_name`, `worktree_path`, `tab_name`, `issue_title`,
  `pane_id`, the invocation handoff keys (`invocation_id`,
  `invocation_trigger`, `invocation_runtime`, `invocation_fresh`,
  `invocation_ready`, `invocation_outcome`), and the routing target keys.
  `invocation` holds only `invocation_id`, `trigger`, `runtime`, `fresh`,
  `ready`, `outcome`, `target_id`, and `target_type`. The result adds only
  `success` (the historical producer's nested boolean, accepted only when it
  is exactly `true` and the outer `ToolResult.success` is also exactly `true`)
  and `chainlink_issue_id`.
- **Anything else** is held with a specific diagnostic. A nested `success`
  that is `false`, `1`, `"true"`, `null`, or any non-`true` value is refused,
  as is `true` beside a non-`true` outer envelope or any additional unknown
  key.

The supported historical proof joins one confirmed action to one effect:

1. The journal supplies the action. Exactly one confirmed
   `resume_blocked_leaf` action may name the successor invocation.
2. The durable owner invocation names the successor, its immediate
   predecessor, `trigger=resume_blocked`, the next invocation generation, the
   owner branch and worktree, and the actual runtime, model, and effort.
   After the registry rotates to a newer successor, the immediately following
   confirmed action's `expected_invocation_id` and `prior_*` values retain the
   same lineage.
3. `identity.json` corroborates the stable owner, slice, branch, parent
   branch, and worktree, and — before rotation — the actual route.
4. Exactly one `agent.invocation.started`, one `agent.resumed`, and one
   `agent.invocation.finished` row name the successor. The `agent.resumed`
   row is reported by the run identity, names the owner as `child_agent`,
   carries both invocation ids, the invocation generation, the branch,
   `spawn_type=resume_blocked`, and the same actual model and effort. The
   started and finished rows are reported by the owner. A
   successor-specific `agent.spawned` row means the record is not the
   historical shape, so it is held.

The resolved owner and intent association exists only in memory as a proof
record; the saved response, journal, ledger rows, identity, and invocation
history are never rewritten. The intent is attributed to the unique confirmed
action/result/effect join, not to an `intent_id` the historical host never
emitted. The proof logs its evidence source
(`durable_owner_invocation+agent.resumed` or
`next_confirmed_successor_action+agent.resumed`).

A historical receipt whose own record does not carry model/effort is a route
evidence gap, not a route conflict. `_legacy_resume_lineage` returns an optional
model/effort plus `route_gap`; the same-generation `agent.resumed` row and owner
identity checks apply only to the fields the record actually claims. The
receipt then resolves, records the gap as `historical_route_evidence_gaps` in the
human recovery evidence, and dispatches the next generation from the currently
accepted configured route. Journals, receipts, identity, invocation, dispatch
intent, and ledger rows are never rewritten, and replaying the same resolution is
idempotent. The relaxation is scoped: only a generation whose receipt positively
proved `route_gap` may omit a route field. Every modern record keeps the exact
HEAD comparisons, so removing model/effort from a modern identity, owner, or
lineage is refused ("terminal owner runtime and model records disagree")
instead of being treated as a wildcard. The leaf-resume receipt proof itself
carries no controller epoch; the live epoch guard is the dispatch-confirmation
path (`correlate_dispatch_event` / `_spawn_confirmation_refusal`, refusing with
`controller_epoch_mismatch`) and Rust `verify_controller_epoch`, and both stay
exact.

After the historical successor is proven terminal, the controller leaves its
recorded request and actual route unchanged and dispatches exactly one new
successor from the currently accepted configured route, linked to the proven
invocation. The successor's route may therefore differ from the predecessor's;
`_terminal_route_authorization_record` records both the prior and desired route,
and a changed configuration supersedes the previous authorization with the
`confirmed_terminal_successor_reconciled_to_current_route` transition rather than
rejecting the resume. Diagnostics distinguish an omitted owner, an explicit owner
conflict, missing lineage, an ambiguous action, and missing modern
provenance, and are redacted to a single printable line.

The init-recovery fixture seeds those historical host rows, so they are written
as the production producers wrote them: the invocation started/finished rows are
`source="lifecycle"` with the lifecycle payload fields, and `agent.resumed` is
`source="rust"` without a top-level harness/provider/role/runtime or an
`intent_id`. Seeded rows go through the ledger writer's own append path (the
current segment, rotating only at its size bound) rather than a segment named
after a `run_seq` value. `just check-e2e-init-recovery` runs
`tests/e2e/init-recovery/check_ledger_fixture_schema.py`, which derives the
non-optional `LedgerEvent` fields from
`rust/exomonad-core/src/services/immutable_ledger.rs`, seeds the chronology into
a throwaway repository, and fails when any row lacks a field the server parser
requires or the seed invents a segment layout. The role-configuration
acceptance (`E2E_ROLE_CONFIG_ONLY=1`, `just e2e-role-config`) exercises the
v2 `route_configuration_fingerprint` end to end: the controller receives the
server-accepted identity from init, every dispatch event and invocation receipt
carries it, and genuine model/effort/harness overrides are held by init before
any controller or dispatch exists. `check_e2e-init-recovery` also compiles
`check_role_config_preflight.py`; that guard rejects a removed or bypassed
preflight. `check_ledger_fixture_schema.py` also builds the
fixture's historical resume result and fails if the genuine producer shape loses
its nested `success: true`.

## Aggregate publication block gate

When a completed ordered sub-TL needs an aggregate PR and `file_pr` returns a
rejection, only that parent slice is parked with
`ParkCause.PUBLICATION_BLOCKED`. Its durable audit stores the tool error,
error kind, publication attempt, and whether an approval has been consumed.
The controller opens `tl-aggregate-publication-blocked-<slice>` and records
`tl.transition_invariant_failed` against the controller target. It does not
fail the root scope; other sub-TLs in the same ordered stage continue.

`InvalidInput`-style rejections are marked as needing operator action and are
never automatically retried. After the operator repairs the cause and approves
the gate, the controller checkpoints the consumed approval before calling
`file_pr` again. The publication attempt is part of the effect-journal identity,
so a restart replays that one approved attempt instead of issuing it twice. A
rejected retry reopens the same gate for a later explicit approval. A successful
publication clears the park and gate. The parent verifies completed child
receipts, then runs the existing base, head, CI, and merge checks. The current
workflow has no root aggregate reviewer phase; review remains on leaf PRs before
they merge into the sub-TL branch.

`_ordered_sub_tl_complete_receipt_error` reports a completed aggregate with no
persisted PR as `completed aggregate slice has no PR number`, before comparing
its receipt coordinates. The missing identity is distinct from a coordinate
conflict.

## Durable post-merge recovery boundaries

Remote merge adoption opens a per-slice recovery FSM; it does not complete the
slice. The controller checkpoints after each boundary: parent-branch sync,
Chainlink issue closure, changelog commit, and compare-guarded parent push.
Each boundary is a distinct EffectJournal operation and must return an
authoritative receipt before the next transition. The WASM tools perform the
Git operation and verification; Python must never manufacture parent commits,
remote heads, ancestry proofs, or push receipts. Parent pushes use
`force-with-lease` against the persisted synchronized remote head and remain
pending when that compare fails, so restart can reconcile the exact durable
intent without redispatching an already confirmed effect.

`require_pr_number` in `loop/pr_number.py` (imported as `_require_pr_number` by
the driver) raises `TLLoopError` before direct merge effect creation,
unknown-merge watcher reconciliation, direct-merge adoption, merge-phase
transition, and aggregate post-merge recovery when the slice's persisted PR
number is missing. `_execute_direct_merge_intent` returns before its watcher
call if the initial persisted number is absent.
`reconcile_merge_observation` also refuses a merged watcher observation whose
own PR number is absent.

A linked slice closes only its own persisted `chainlink_issue_id`. Before a
close dispatch or retry, the controller reads that exact issue: `closed` is
accepted with the observed issue ID and status as evidence, while `open` or
`in_progress` permits a close attempt. A confirmed close reuses its journaled
receipt after restart. Unavailable, timed-out, rejected, or unclassifiable
results remain in `ISSUE_CLOSE_PENDING` with a typed failure kind and the
original issue and close-intent identity; they never create a receipt. A retry
needs its named gate approved and a fresh open-status observation. The outcome
is also emitted as `tl.issue_close_outcome`.

An unlinked slice makes no Chainlink call and records issue closure as not
applicable. Its CHANGELOG coverage is resolved at `PARENT_BRANCH_SYNCED`
(`_resolve_unlinked_changelog` in `loop/driver.py`):

1. `post_merge_changelog_context` (read-only WASM tool) returns the `[Unreleased]`
   section at the synchronized parent head, the merge commit's first-parent
   changed paths, whether the PR edited `CHANGELOG.md`, and the PR title and
   body. No `CHANGELOG.md` or no `[Unreleased]` section records `no_changelog`
   with no model call; an unreadable context records `judgment_failed`.
2. One `roles.tl` `changelog_coverage` judgment
   (`tl_loop.rlm.tl_judgment.judge_changelog_coverage`) returns the closed
   `{action: captured|add_entry, reason, section?, entry?}`. Backend, budget,
   context-overflow, and contract failures record `judgment_failed`.
3. The decision is checkpointed as `UnlinkedChangelogJudged` before anything is
   written, with the model and charged tokens, so a restart writes the judged
   entry instead of judging again.
4. `add_entry` calls `post_merge_changelog_entry`, which inserts the line under
   the judged Keep a Changelog section, commits only `CHANGELOG.md` with an
   `Exomonad-Changelog-Intent` trailer, and pushes with the parent-push
   `force-with-lease`. A retry recognizes its own already-pushed commit by that
   trailer. A failed write restores `CHANGELOG.md`, a failed push runs
   `git reset --keep` back to the synchronized head, and both return a typed
   `entry_write_failed` / `entry_push_failed` result.
5. `PostMergeNotApplicable` completes the slice with `changelog_outcome`
   (`captured`, `no_changelog`, `judgment_failed`, `entry_added`,
   `entry_write_failed`, `entry_push_failed`; `entry_added` also records
   `changelog_commit_sha` and `observed_remote_head`), releases the lane, and
   emits `tl.unlinked_changelog_resolved`.

None of these outcomes parks or blocks the run. An active controller without a
resolved `tl_model_choice` raises and blocks the slice on `tl-post-merge-<slice>`,
like the other roles.tl judgments; a transport failure of the entry tool also
blocks there, because the parent branch may hold an unpushed entry commit that
the idempotent retry must reconcile. A shadow controller neither judges nor
writes. Checkpoints that completed before this judgment existed keep
`changelog_outcome=not_applicable` and still decode.

`review_stuck` does not create a Chainlink issue, treat the bound slice issue as
an epic, or edit the live `plan.json`. The linked issue remains metadata for
that exact slice. After a child scope reports completion, its parent accepts
the handoff only when each merged PR slice has reached `PostMergePhase.COMPLETE`;
the parent then advances the persisted `current_order`. A checkpoint whose
legacy phase says all merged while a direct slice still has pending post-merge
recovery resumes that recovery before the handoff is accepted.

## Repository identity resolution

`RunState.repository_identity` (owner, repo, base branch, forge host,
sanitized remote URL) is static run configuration -- identical for every
slice, never changing during a run -- resolved through the `repository_identity`
effect (`agent.repository_identity`), never through the watcher: the watcher
relays live per-PR observations, and identity is neither live nor per-PR.

A caller-supplied `TLLoopConfig.repository_identity` is persisted once at
continuation and any mismatch against an already-persisted value raises
(`"continuation repository identity differs from the checkpoint"`) -- this
path is unchanged by #1062. A checkpoint that predates this field (or was
never supplied one) is healed lazily: `_reconcile_merged_slice` catches the
exact `_repository_identity` fail-closed error the first time a merge
adoption actually needs it, resolves the effect once, persists it, and
retries the same adoption within the same call. Resolution is *not*
attempted proactively on every continuation -- a run whose slices never reach
merge adoption (e.g. a crash-restart mid-dispatch) must never pay for or gate
on an effect it doesn't need, and unconditional resolution at startup
regressed exactly that invariant during development. Failure to resolve
opens the named `tl-repository-identity` gate rather than raising or
guessing an owner/repo; the blocked slice recovers through this same
lazy path on a later call once the effect succeeds, with no second post-merge
entry point. Persisting the resolved identity also clears that recovery gate so
it cannot suppress the remaining post-merge boundaries.

## Declared reference verification

A worker, leaf, or ordered `sub_tl` declaration may include a
`reference_verification_requirements` array. Each item has `path`, canonical
credential-free `remote_url`, `kind` (`build` or `test`), exact descriptive
`command`, and a boolean `required`. The array is retained in the accepted
manifest node declaration and reconstructed from that manifest on continuation;
editing `plan.json` alone cannot silently change the accepted checks.

Before dispatching that declaration, the production scheduler calls
`_reference_verification_ready`. It reads only persisted RunStore evidence and
fresh local Git observations: the reference must be a declared gitlink in the
parent HEAD and index, its own canonical remote and HEAD must match, and its
tracked/untracked source must currently be clean. Required evidence must match
the accepted run/scope, path, identity, exact current commit, kind and command,
have a passed outcome and non-claim provenance. Missing, stale, dirty,
unavailable, failed, not-run, or timed-out evidence leaves that declaration
pending and emits a bounded controller diagnostic. An optional requirement
never blocks. No build/test command is executed by the controller, and
verification success grants no Git mutation authority. Evidence is appended
through `RunStore.record_reference_verification`; its immutable record keeps
the command, outcome and provenance for audit and continuation.

## Direct-leaf/worker scope draining

`WorkPlan.sub_tls` empty is the direct-leaf/worker scope shape. It has no
recursive sub-child dispatch to await, so once the ledger event source is
empty, remaining work (post-merge boundary steps, scope finalization) is
entirely internal to already-persisted state -- there is no future event
that will ever nudge it. `_run_loop`'s "no event" branch calls
`_drain_direct_scope_convergence` for this shape only; it repeats
`_apply_convergence` with a fresh `ConvergenceTracker` per step (a fresh
tracker sidesteps the shared tracker's repeated-action/state_version dedup
guard, since most post-merge boundary steps do not bump `state_version`)
until `derive_next_action` reports `Quiescent`.

Each step compares persisted content -- every `RunState` field except the
`version`/`revision`/`state_version` write counters, which a checkpoint (or,
for `state_version`, `_apply_convergence`'s own `InternalTransition`
handling) can bump even when nothing meaningful changed -- before and after.
A step whose content doesn't
move is a non-progressing action and raises `TLLoopError` immediately,
rather than letting a later empty poll silently re-attempt it forever. A
step that does move content is real progress and never raises merely for
running long: exhausting `DIRECT_SCOPE_DRAIN_STEP_LIMIT` (a per-call
fairness cap, deliberately distinct from `MAX_CONVERGENCE_STEPS`, which
bounds only the internal steps *within* one `_apply_convergence` call to
reach a single action or wait state) just returns the partially-drained
state for the next empty poll to continue -- a scope needing many action
boundaries (e.g. several leaves' post-merge sequences) must never be
mistaken for a stuck one. This is a parallel, whole-scope-level drain next
to `_run_sub_tls`'s own per-child `_drain_post_merge_recovery` loop for the
`sub_tls` shape; the two are gated on disjoint plan shapes and neither
substitutes for the other.

## Long-running wave goals and heartbeats

RunState.goals is optional durable metadata for a long-running wave:
objective, deadline, completion predicate, and the last heartbeat/progress
timestamps. HeartbeatConfig supplies an explicit idle interval and stall
threshold. An idle heartbeat calls only the read-side poll_workers and
watcher_pr_state effects, then persists reconciled slice state through the
shared writer. Synthetic heartbeat events are deterministic observations; they
do not consume ledger sequence numbers or charge budgets.

Nested recovery hold checkpoints use `current.recursive_fsm` when it contains a
canonical phase accepted by `is_phase_value`. A `None` recursive phase uses the
legacy `current.fsm`; a present non-canonical value raises `HeartbeatError` and
names its runtime type instead of checkpointing through the legacy phase.
`run_tl_loop` can pass `ReadOnlyEffectClient` into `heartbeat_once` in shadow
mode. That client exposes only read effects and blocks `emit_controller_event`,
so a `worker.missing` observation remains in the heartbeat result while its
controller event is not emitted.
When heartbeat reconciliation is enabled (`config.heartbeat` is set),
`_heartbeat_project_root` requires `config.project_root` and raises `TLLoopError`
if it is absent.

Task-budget enforcement is invocation-scoped and active-work-scoped. Each
invocation constructs one monotonic `ActiveWorkClock`; `_enforce_task_budget`
charges only that clock's elapsed time for slices the controller has proven to
be actively executing producer/repair work in this invocation. It never
subtracts the historical `dispatch_started_at`, so between-invocation downtime
and replay/catch-up consume zero, and a completed producer awaiting parent
aggregate integration (IN_REVIEW holding a merge action, or a dispatch boundary
that proves the producer finished) is never timed. An interval in which the
slice is not active work forgets its start, so the next active interval is
bounded on its own. Historical timestamps and the `deadline_ledger` remain
audit facts and are not rewritten to make a deadline pass.

A dead pane for proven active work during the current invocation uses the
existing M5.3 park path with `stall_detected`, including needs-human issue
creation and dependent blocking. On `--continue`, a saved stall park is prior
invocation evidence: supersede only its current projection after accepted
manifest/owner proof, retaining the park event, audit, identities, budgets, and
receipts. A nested parent pane's death alone is not active work when its child
checkpoint proves a human-recovery wait; missing or conflicting child proof
stays parked with a scoped hold. A live pane with no progress only emits a
wave.stalled observation; elapsed time does not park or fail the slice. The
controller remains active until an authoritative event, explicit cancellation,
or an unrecoverable integrity error resolves it. Repeated heartbeats must be
safe to run because terminal slices are no longer polled and unchanged PR
observations produce no new synthetic event.

Classifications must not depend on a default being spelled out. A watcher
snapshot answers in protobuf, where a boolean or string with no value simply
isn't there, so `pr_terminal_cause` and `reconcile_slice` read "a closed PR
that does not prove it was merged" (`merged is not True`) rather than "a closed
PR that spells out `false`", and a review observation with no submission time
is normalized to none before it reaches `ReviewValidationObservation`, whose
contract takes a non-empty timestamp or none. An unclassifiable snapshot must
never raise: a `ValueError` from a validation contract takes the controller
down mid-run, and the slice it left behind parks nowhere.

## Ledger-backed event projection

The immutable ledger at `.exo/ledger/segments/` is the TL loop's event storage
layer. `tl_loop/events/envelope.py` is a read-only typed projection of Rust's
`LedgerEvent`; it does not create an `events.log`, compatibility log, or any
other second durable event path. The loop never writes ledger segments. Its
closed event kinds map only onto event types already present in the
observability allowlist, and absent review head SHAs remain absent for the
server-emission findings tracked by M2.7. `agent.spawn_failed` is one of them:
it is the runtime's refusal record, projected so the controller can read its
machine code rather than infer one.

`tl_loop/events/reader.py` replays those projections by global `run_seq` across
lexically ordered segments and applies the ledger's supersession and sequence
status semantics. `LedgerQueue` is an in-process bounded tailer; handling is
at-least-once and a consumer acknowledges only after successful handling.
Acknowledgement persists the global `run_seq` in the run-state cursor through
the single state writer, so restart begins at `cursor + 1`. No queue or event
log file is created. A ledger `run_id` mismatch is retained as a reader finding
and surfaced in controller diagnostics rather than being reported only as
silence.

The ledger is an append-only record shared by every run in the workspace, not
run input. When `--start` or `--recreate` creates a new checkpoint, the durable
cursor is seeded at the current ledger tail (`capture_snapshot(0)`'s
`boundary_run_seq`), so no pre-start event is replayed; the segments themselves
are never deleted or rewritten. Only `--continue` replays events after the
persisted cursor. The tail seed survives the owner-coordinate branch used by
nested and sub-TL runs: those coordinates are added to the same fresh
checkpoint, never written as a replacement state, so every fresh-start shape
keeps the tail. Replay is also scoped to the accepted plan manifest: an
`agent.task_blocked` (or other slice-naming event) whose slice/leaf is absent
from the current manifest is acknowledged as history and cannot open a human
gate, while an event for a declared slice still follows its normal recovery or
park path.

## Durable child-dispatch protocol

Every worker or leaf spawn is a durable two-boundary operation. Before calling
the external spawn effect, the controller assigns a unique `intent_id` and
checkpoints the slice as `dispatching`, then emits `tl.dispatch_intended` and
`tl.spawn_requested`. A successful tool response is only an accepted request;
the slice remains `dispatch_unconfirmed` until the correlated `agent.spawned`
ledger event carries the same `intent_id`. That event is the authoritative
transition to `spawned` and records its `run_seq` as
`dispatch_authoritative_event_seq`.

An accepted request with delayed evidence remains `dispatch_unconfirmed`
indefinitely; `dispatch_timeout` bounds only the transport operation and never
creates a lifecycle failure. The persisted intent and last boundary remain
visible until a matching event, verified owner reconciliation, explicit
cancellation, or human escalation resolves the slice.

On restart, `dispatching` and `dispatch_unconfirmed` slices are reconciled by
their persisted intent IDs before new effects are considered. Reconciliation
never issues a second spawn for an existing intent; it waits for matching
evidence or an explicit resolution. Controller boundary events are limited to
scalar dimensions and are written by Rust through the `tl` event allowlist.

### Dispatch attempt identity

`DispatchAttempt` is the one durable identity of a spawn: the `intent_id`, the
instant it was minted, its attempt number, the run's `controller_epoch`, its
`dispatch_generation`, and the `ledger_floor` a refusal for it is correlated
from. Exactly three sources may produce one, and each is a single method, so a
newly added field cannot be dropped by a hand-copied reconstruction:

- `_new_dispatch_attempt` mints it, with the run's current controller epoch and
  `dispatch_generation = attempt` when an epoch is in force.
- `DispatchAttempt.routed` attaches the harness the policy path selected. It is
  `dataclasses.replace`, so the identity, ledger floor, epoch, and generation
  survive selection. A policy-path dispatch therefore records the same
  provenance as a direct one; the route is the only difference between them.
- `DispatchAttempt.recorded_for` is the single reconstruction of an attempt from
  persisted state. It reads every field from the slice's own dispatch boundary
  (intent, instant, resolved agent type, model, attempt, generation, ledger
  floor) plus the epoch its caller passes, and a slice that records no intent
  has no attempt, so it fails closed instead of inventing one. The persisted
  boundary records the resolved agent type rather than the qualified harness
  identifier, so both routing dimensions of a reconstruction read that value.

The intent identity itself is
`sha256(f"{run_id}:{slice}:{attempt}:{generation_id}")`, where `generation_id`
is the controller epoch **as it stood when the run state was created**: written
once into `run.json`, never rewritten. It is part of the identity because
`agent.spawned` is the only row that can confirm a dispatch and it carries the
intent and nothing else that separates two generations, while a new run starts
its cursor at the beginning of the ledger it shares with the run it replaced.
Two generations of one run, slice, and attempt would otherwise mint one intent:
the recreated controller would confirm its dispatch from the predecessor's
spawn row and bind every publication it filed to an invocation that no longer
owns the slice. `controller_epoch` cannot play this role: `exomonad init` mints
a fresh one on every launch, `--continue` included, and the driver adopts it
into run state, so an attempt still in flight would be re-minted a different
intent across a restart. The generation changes exactly where a new run state is
created -- `--start`, `--recreate`, a first run -- and nowhere else; a state
created before the field existed falls back to the empty generation, which is
stable for that state and distinct from any state that carries one.

`dispatch_generation` has exactly one meaning: the per-slice dispatch attempt
counter under the current controller epoch. It is minted with the intent,
persisted on the slice in the same single-writer state mutation that records the
intent, echoed on every `tl.dispatch_*` boundary, and is the value any later
reconstruction reports. It is not a controller generation (that is
`controller_epoch`) and not a publication counter. A spawn observation that
carries a generation is adopted only when it names the persisted one, so a
confirmation belonging to an earlier attempt of the same intent is refused as
`dispatch_generation_mismatch`; a publication that carries one must carry the
generation of the dispatch that owns it, which is why the same field serves
both correlations. A scheduled retry created nothing, so it clears the
generation with the rest of that attempt's identity and the re-drive mints the
next one. The runtime's own ledger rows do not carry either field -- `file_pr`
writes no `generation`, and no Rust writer emits `dispatch_generation` -- so
both checks apply only to rows that carry one, and a row that carries none is
never refused on a dimension it does not claim.

`tl_loop/tests/test_dispatch_provenance.py` holds these properties: the two
spawn paths must record and persist the same identity, a re-drive persists and
emits its own generation, a reconstruction must carry every field, and every
field must be propagated by the one reconstruction. The last two are structural
guards, so adding a field without propagating it fails rather than silently
reaching a boundary event as its default.

A sub-TL start is the one site that is a mint and not a reconstruction: it
stamps a fresh identity for a child controller, so it carries neither this run's
epoch nor a generation. The child controller mints its own epoch, and the
generation persisted on a sub-TL slice is the one the parent's publication
binder compares the child's own PR event against, not this run's attempt
number. Carrying this run's epoch there would attribute the parent's generation
to a child that never dispatched under it.

### Dispatch failure classification and retry

A rejected spawn request is classified by its stable machine code and by
nothing else. The code is the `code` field of the correlated durable
`agent.spawn_failed` ledger event, which Rust writes from the typed
`EffectError` it already returned. The `dispatch_error` prose is written for an
operator reading a parked run and is never inspected. An unreadable ledger, a
missing event, and an empty or absent code all resolve to "no code", which is
terminal.

`tl_loop.loop.dispatch_classification` is the single source of that decision,
in three classes. **The retryable invariant: a code is retryable only when its
refusal proves that no side effect of the dispatch happened** — either the
decision never ran, or the attempt lost a creation race. Anything else is
terminal or ambiguous.

| Class | Codes | Why |
|---|---|---|
| retryable | `worktree.branch_exists` | a creation race: the branch now exists and this attempt created nothing, so a re-drive attaches to it |
| retryable | `worktree.lifecycle_lock_timeout` | the shared lifecycle lock was busy, so the create/attach decision never ran and nothing was created |
| ambiguous | `dispatch.transport_timeout` | the server-side spawn timeout wraps the **whole** spawn, so a worktree, identity, and tmux window may already exist; the outcome is unproven |
| terminal | `worktree.branch_ownership_conflict` | the birth branch belongs to another worktree owner; no retry can change that |
| terminal | `worktree.pr_context_unavailable` | the forge could not supply the resume context; the operator must fix it first |
| terminal | every other code, and no code | fail closed: an unclassified refusal is never retried by default |

Adding a code to `RETRYABLE_CODES` asserts the no-side-effect invariant. It is
never a prose pattern and never a time-based inference.

An **ambiguous** refusal is not a failure at all. The slice holds at
`dispatch_unconfirmed` with its intent, agent-identity slots, and ledger floor
**intact** — that intent is the only correlation the reconciler has against the
correlated `agent.spawned` event and the runtime's owner listing — and it opens
no gate, because this is a wait state rather than a decision. It is resolved by
matching evidence or verified owner reconciliation, exactly like an accepted
request with delayed evidence, and it is **never** re-driven: a second spawn
could put a second actor on the same deterministic branch. An operator can still
abandon it explicitly through `abandon_slice`, which is the documented
destructive path.

A retryable rejection does not leave a `dispatching` intent behind. The slice
moves to `dispatch_retry_scheduled` with `dispatch_retry_attempt`,
`dispatch_next_attempt_at`, `dispatch_error_code`, and `dispatch_error`; the
intent, agent, and invocation identities are cleared, because no leaf, branch,
worktree, or PR exists yet. That status is the only evidence of the boundary
and the schema rejects it if it carries a leaf identity, a missing code, or a
missing instant. Reconciliation leaves it alone: re-driving happens through the
ordinary dispatch path, once `dispatch_next_attempt_at` has arrived, which makes
the backoff a durable scheduled boundary rather than an in-memory sleep. A
restart inside the window resumes the same boundary and issues no intent and no
spawn.

The boundary is idempotent per dispatch attempt. `dispatch_retry_for_attempt`
records which attempt it was scheduled for, so repeated reconciliation of the
same rejected attempt neither consumes budget twice nor reschedules.

Refusal correlation is bounded. Each intent records `dispatch_ledger_floor`, the
consumed ledger position when it was issued, and the classification reads the
ledger forward from there rather than from zero. A refusal for that intent can
only be at or after that position, so a row recorded before it belongs to an
earlier attempt even if it carries the same intent id, and a run with a long
ledger does not re-read it on every refusal.

The delay is bounded exponential backoff. The knobs are `dispatch_retry_limit`
(default 3 scheduled retries), `dispatch_retry_base_delay_seconds` (default
5.0), and `dispatch_retry_max_delay_seconds` (default 60.0) on `TLLoopConfig`;
the first scheduled retry waits one base delay and each later one doubles up
to the cap. They are operator-configurable in `.exo/config.toml` as
`tl_dispatch_retry_limit`, `tl_dispatch_retry_base_delay_seconds`, and
`tl_dispatch_retry_max_delay_seconds`, validated on load (a positive limit,
positive delays, and a cap that is not below the base) and threaded into the
controller launch as `--dispatch-retry-limit`, `--dispatch-retry-base-delay`,
and `--dispatch-retry-max-delay`. `wall_clock` injects the dispatch clock, and
every backoff decision reads it rather than sleeping.

Exactly one named human gate is opened per dispatch failure, and
`tl.gate_opened` is emitted only when that gate is not already pending. Both
gates are scoped to the slice that stopped, the way
`tl-ordered-child-recovery-<child>` is scoped to its child:
`tl-dispatch-ownership-conflict-<slice>` is opened immediately for a terminal
ownership conflict, because the operator action differs: they must resolve who
owns the branch, not merely acknowledge a refusal. `tl-dispatch-failed-<slice>`
is opened when the configured attempt limit is exhausted, keeping the machine
code that proved the last attempt retryable. The scope is required, not
cosmetic: one run's `gates` list is shared by every slice, so a run-global name
lets a second exhaustion reuse the first slice's gate and emit no
`tl.gate_opened` at all. A slice id is the whole scope — gates live in the
slice-owning run's checkpoint and slice ids are unique inside it — and the code
picks the prefix, so an absent code still names the refusal gate rather than the
conflict gate. Answering one slice's gate records that slice's decision and
leaves every other gate pending; it never releases or re-dispatches anything by
itself.

That per-slice scope is also what **isolates** the failure (#1134). A slice that
exhausts its dispatch retries is parked and the run **holds** behind that slice's
open gate — holding is not stopping. The dispatch pass keeps going: siblings the
refusal says nothing about still dispatch in the same pass, each exhausted
sibling opens its own gate, and a terminal ownership conflict isolates the same
way without spending a retry. So two slices exhausting in one run produce two
pending gates and two `tl.gate_opened` events, which is the whole point of the
scope. The run still ends on the failed terminal phase with every gate pending,
so the hold is durable across a restart and a restart re-announces nothing. Any
failed phase that no open per-slice dispatch gate explains is **not** a hold and
still stops the dispatch pass at once — isolation is scoped to dispatch
exhaustion and no wider.

A checkpoint written before per-slice naming holds one run-global
`tl-dispatch-failed` or `tl-dispatch-ownership-conflict` gate. It is migrated,
never renamed by assumption: the slice parked on `DISPATCH_FAILED` with
`park_cause=dispatch_failed` names the exhaustion the gate was opened for, and
the rename preserves the gate's pending status, advances `state_version` like a
gate answer, and emits no second `tl.gate_opened`. Exactly one such slice is
required — zero, several, or a recorded machine code that contradicts the
legacy gate's prefix fails the controller closed with the exact answer command
that retires the gate, and leaves the checkpoint untouched. A legacy gate that is
already answered is left exactly as it is: it is the durable record of a
decision, and every later exhaustion opens its own per-slice gate.

`tl.dispatch_retry_scheduled` carries `machine_code`, `retry_attempt`, and
`next_attempt_at` as their own dimensions beside the operator prose, so a
reader can classify a retry without parsing a message. `agent.spawn_failed`
rows are telemetry for the loop: the boundary is already persisted, and the
event is the evidence the classification reads.

Recursive sub-TL controllers remain supervised until their own authoritative
terminal phase. Parent joins and configured leaf/reviewer session-age
thresholds are observational only; they do not terminate an owned child or
invocation. Explicit cancellation and verified dead-process cleanup remain
destructive paths.

The durable goals/read model exposes controller start time, elapsed wall time,
task dispatch start times, the last authoritative event sequence, and the last
observed progress time. Heartbeat intervals log bounded waiting observations;
these fields and logs are telemetry only and never change lifecycle status.

## Selector budget ledger

The selector estimates a spawn before it is written to run state. The estimator
inputs are the classified difficulty, test-step count, path count, and harness
rate. The checked-in harness policy supplies the rate through cost_rank; a
rank of 1 is the baseline. The formula is:

    ceil((base(difficulty) + 50 * test_steps + 100 * paths + 50 * dependencies) * harness_rate)

The difficulty bases are 100 tokens for trivial, 500 for standard, and 1,000
for hard. Dependencies are included because they add context to a slice.
HarnessChoice.estimated_cost is the reservation charged to both the selected
role and harness. charge_spawn must run in the same atomic
tl_loop.state.write.apply mutation that records the spawn, so concurrent
selectors cannot consume the same remaining ceiling.

A child completion reconciles the reservation with authoritative usage. The
caller passes Chainlink usage first, or the harness-reported usage when
Chainlink has none. If neither source reports tokens, the charge persists
actual="unknown" and conservatively applies its estimate to spent counters; it
never claims the estimate was actual usage. A measured estimate delta is
flagged when its absolute value exceeds 20% of the estimate.

A same-slice `resume_pr` or `resume_blocked_leaf` continuation is a real
invocation that spends tokens, so it reserves a charge through
`charge_continuation`, the sibling of `charge_spawn` in
`tl_loop/select/ledger.py`, and settles through the same `reconcile`. It names
the continuation by a stable identity derived from the action/effect intent, so
a replayed continuation is never charged twice and is distinct from the
attempt's dispatch charge. `resume_blocked_leaf` reserves the accepted route its
effect carries.

`resume_pr` resolves its real route in the host, not in Python. The controller
cannot read `config.toml`, so before the effect it reserves against the
configured-allowlist guess (`configured_continuation_harness`: the role's
cost-ranked entry). The confirmed invocation handoff returns the launched
`runtime`, `model`, and `effort`; `_launch_route_from_result` reads them and
`continuation_harness_for_route` names the matching allowlist entry without
widening it. `_bind_continuation_to_launched_route` then calls
`retarget_continuation` on the same pending charge, releasing the old
reservation before the new ceiling check, and records the launched
`invocation_id` on that charge. The charge therefore always names the launched
route, in both directions; no second charge or counter path is created. If the
launched route exceeds the role or per-harness ceiling, the controller releases
the reservation and parks with `park_cause=budget_exhausted`, recording the
reserved and launched routes in `park_audit`. A host response without
invocation coordinates (a legacy result) keeps the reservation route
conservatively, with no invented route.

The resume effect returns before its invocation runs, so usage is not known at
effect time. Settlement therefore waits for the invocation's authoritative
`agent.invocation.finished` ledger row. `_settle_finished_continuations` reads
that row by the `invocation_id` recorded on the pending charge, extracts
`input_tokens` + `output_tokens` (or `total_tokens` from a `usage` object or the
same inline counters), and passes it through `resolve_actual_tokens` — Chainlink
usage first, then the harness report — before reconciling the continuation.
Until the row exists the reservation stays in place, so a running continuation
never widens a ceiling. A finished row with no usage keeps today's behavior:
`actual="unknown"` conserves the estimate with a warning. Settlement is one
atomic `reconcile` and a reconciled charge is never selected again, so restart
replay cannot settle the same continuation twice.

The confirmed handoff normally names the invocation. When it does not, one
evidence rule resolves it: the durable owner `invocation.json` record and the
exact `agent.invocation.started` rows for the same owner, slice, PR, resumed
head, branch, and worktree must agree on exactly one invocation id. One
candidate binds the charge (and retargets it through the same ceiling check);
zero (`absent`) or several (`ambiguous`) release the reservation with a zero
actual and park with `missing_handoff`, the existing blocked human gate, and
`park_audit` naming the continuation, reserved route, estimate, and evidence
classification. `_reconcile_unbound_continuations` applies that rule at startup
and on every loop pass, so a checkpoint written by older code is not left
reserved. Time and silence are never evidence. A handoff that already names its
id is untouched, and a released charge is never selected again, so replay is
idempotent.

Three spawn harnesses write measured usage counters on the finished row, each
from its own per-invocation source. The host launches a one-shot Claude agent
with `claude -p --output-format json` and captures that envelope into the
invocation's own `.exo/agents/<agent>/usage.json`. Codex's `Stop` hook reads
the session rollout transcript's last `token_count` total, and the OpenCode
plugin forwards the session's cumulative `session.usage.updated` totals on its
terminal `Stop` payload; `exomonad hook stop` writes the same usage file for
both. The Rust finish path reads the bounded file once and writes `usage` on
the finished row, using the harness-reported total when it carries one and
otherwise summing Claude's cache-inclusive input plus output. Shoal, `Process`,
and interactive Claude companions have no established per-invocation usage
source in this repository, so a finished row from those paths carries no usage
and its continuation conserves the estimate. The only other harness-reported
usage is the RLM `claude` JSON envelope for TL judgment calls, which is charged
directly to the role. Chainlink's `token_usage` table is a per-agent/per-issue
store, not a per-invocation one. No usage number is invented from elapsed time
or text length.

The continuation uses the selector's own estimate rule
(`estimate_cost` with the role's `cost_rank`) and the same role and harness
ceilings. The earlier dispatch's spend and the original harness's counters are
never rewritten. A resume that is refused before it runs releases its
reservation by reconciling the charge with a zero actual. `slice.attempts`,
`review_rounds`, `tl_intervention_attempts`, `escalate_after_attempts`, and the
harness escalation ladder are not inputs or outputs of the charge. The charge
record carries two extra optional fields: `continuation` (the stable
continuation identity) and `launched_invocation_id` (the invocation settlement
waits for). Checkpoints written before either field decode with `None` and
behave unchanged. No other checkpoint field was added: the same charge record
is rewritten in place.

A selector result of None with SelectionFailure.OVER_BUDGET is a bounded needs-human parking signal; the controller must not widen the allowlist or silently raise a ceiling to continue.

## Per-slice model tier selection

The selector resolves a model *within* the already-selected harness from a
checked-in, human-authored `.exo/model-catalog.json`, loaded offline at
controller startup (`tl_loop.select.model.load_model_catalog`). The catalog
never widens `harness_policy.toml`'s allowlist or budget ceilings — it only
orders model entries inside the harness the harness selector already chose.

Each catalog entry may carry an optional `coding_score` (0-100 composite
benchmark index) and `price_per_1m_tokens`. `select_model_for_difficulty`
maps the classified `Difficulty` to an abstract tier against whatever catalog
is loaded:

- TRIVIAL/STANDARD, not escalated → lowest `price_per_1m_tokens / coding_score`
  (cost per intelligence point). Entries missing score/price sort last; ties
  resolve to catalog order.
- HARD, or escalated → highest raw `coding_score`. Escalation reuses the same
  `escalate_after_attempts` + NO-GO signal as harness escalation, surfaced via
  `HarnessChoice.reason == "escalated_after_no_go"`; there is no second counter.

Precedence at the dispatch call site mirrors `effective_model_for`'s
override-wins-over-config: an explicit `TLLoopConfig.requested_model` wins over
the difficulty-derived tier, which wins over the harness-pinned `route.model`.
A missing catalog file fails open to today's static per-role model config
(including the "unresolved" log line for a bare harness string); a
present-but-malformed catalog raises `ModelResolutionError` rather than
guessing. Catalog entries carry no vendor-specific model table in
`tl_loop/select/` — the score/cost fields are seeded offline by the operator,
the same way `harness_policy.toml` and `harness_capability.toml` are authored.

## Dispatch route resolution seam

A slice's harness, model, and effort are resolved in one seam, not at individual
dispatch sites:

- harness: `select_agent_type` over the role allowlist, capability map,
  difficulty, and role/per-harness budgets (narrowed by an optional plan
  request);
- model: `select_model` or `select_model_for_difficulty` through
  `_selected_spawn_model` (explicit `requested_model` wins over the catalog
  tier, which wins over the harness-pinned model);
- effort and provenance: `_dispatch_route_fields` binds
  `config.worker_effort_level` and the configuration/policy/manifest
  fingerprints. `config.role_route_configuration_fingerprint` is the
  `sha256:v2:` effective-value identity handed down by `exomonad init`; this
  controller never re-derives it from source tags. `sha256:v1:` values remain
  readable historical evidence, but equality with the host's accepted v2
  identity is what authorizes a launch.

Only three dispatch paths call these helpers: `_prepare_spawn` (fresh and
pre-execution retry), `_recovered_spawn_choice` with
`_confirmed_spawn_route_state_fields` (recovered dispatch), and
`_terminal_owner_recovery_proof` with `_route_fields_for_blocked_resume`
(terminal-owner and blocked-leaf recovery). `tl_loop/tests/test_route_seam.py`
is a structural test over every call site; a new resolution site fails it.

The route is recorded in two places: the dispatch/action journal arguments
(`harness`, `agent_type`, `model`, `effort`, `route_*_fingerprint`, the prior
route, and the route-authorization digest) and the durable host record
(invocation `runtime`/`model`/`effort`, the owner identity, and the
`agent.harness_switch` transition row for a resume). The guard and the selector
share the same definition of a configured harness: the resolved `config.toml`
role route plus the role's `.exo/harness_policy.toml` allowlist, pinned by
`rust/exomonad-core/tests/fixtures/harness_policy_agreement.{toml,json}`.
`exomonad init` uses that same definition to reject a worker or reviewer route
the role allowlist does not authorize before the controller starts. TL is not
checked there: `root_agent_type` is legacy and the controller resolves its own
`roles.tl` route at startup.
A rejected pre-launch `resume_blocked_leaf` whose exact result is
`Invalid input: role route configuration is stale or was not accepted by this
server` (no result payload, no launched invocation) is recognized by
`_is_proven_prelaunch_role_route_refusal`. Its rejected action/result is
preserved. After the current accepted identity agrees and the human-gate
approval stands (a fresh approval is required only after an explicit
rejection), `fresh_legacy_refusal_retry` or
`_historical_configuration_refusal_retry` authorizes one new linked attempt with
the current route fields; an unresolved/unknown effect, an independent
rejection, or a missing fresh gate stays held. Old `v1` action arguments are
never rewritten.

A launch-capable effect is never judged by a client disconnect.
`resume_blocked_leaf` and the `spawn_*` tools use
`LAUNCH_CAPABLE_TIMEOUT_SECONDS` (180s), not the 10s interactive default, because
the host queues the request and then runs a route transition, preflight, launch,
readiness confirmation, and durable launch rows. The policy lives in
`tl_loop/client/transport.py` (`LAUNCH_CAPABLE_TOOLS`,
`TransportClient.effect_timeout`), and `launch_timeout=` tunes it.

If the client still times out, the journal entry stays `unknown` and
`_reconcile_unknown_launch_actions` (startup, every resume attempt, and every
idle heartbeat tick, under `launch-reconciliation.lock`) resolves it from the
immutable ledger by exact `dispatch_intent_id` and ledger floor. Exactly one
`agent.spawned` row bound to the journaled owner, predecessor successor lineage,
branch, worktree, dispatch-intent file, and routing ownership is `adopt`: the
entry becomes `confirmed` and the ordinary adoption path checkpoints the
invocation without sending a second request. Exactly one `tool.called`
`resume_blocked_leaf` refusal whose error is in the shared
`PRELAUNCH_ROLE_ROUTE_REFUSAL_ERRORS` set and whose recorded arguments reproduce
the journaled owner/predecessor binding is `reject`; the resolved entry is the
same envelope `is_proven_prelaunch_role_route_refusal` recognizes, so the
#1590 retry rules apply. No evidence, a terminal `agent.spawn_failed` row,
duplicate rows, conflicting launch/refusal rows, or a wrong owner/predecessor/
invocation/forged intent is `hold`: the entry keeps its status, records a
`launch_reconciliation` diagnostic naming the intent and last seen evidence, and
is re-evaluated on later ticks. Absence of evidence never authorizes a relaunch,
and the bounded window (300s) only changes the diagnostic. Journals and ledger
segments are only ever written through their own APIs. Contract:
`docs/launch-capable-effect-contract.md`; the refusal set is defined once in
`tl_loop/loop/prelaunch_refusal.py` and shared with
`launch_reconciliation.py`.

A child that still holds one `unknown` launch effect is not a controller
failure. `_ordered_child_recovery_reason` calls
`tl_loop/loop/launch_resolution.py::classify_held_launch_effect`; when the
ledger was read with no row for the exact intent and the journaled owner,
predecessor, branch, worktree and intent all bind to one terminal invocation
with no successor, the parent parks that slice only:
`SliceStatus.PARKED` with `ParkCause.HUMAN_DECISION_REQUIRED` and the detail in
`park_audit` (closed schema: `recovery_action: held_launch_effect`,
`launch_evidence` JSON). Three gates are opened once,
`tl-held-launch-effect-<child>-<intent-prefix>-abandon`, `...-retry` and
`...-skip`. Sibling children and independent slices keep running; a nested
sub-TL parks only its own level. The recursive rule is that a child's
fail-closed hold is reported upward as parked-with-gate, never as
`recursive child failed`.

Approving `-retry` re-proves the effect and appends two append-only
`kind: launch_resolution` records (`operator_abandoned`, then
`retry_authorized`) linked by `resolves_key`; the original `unknown` entry is
never edited and `pending_entries()` stops reporting it. The ordinary approved
blocked-leaf dispatch path then makes exactly one fresh launch. Approving
`-abandon` records only the abandonment and leaves the slice parked. Reject
launches nothing. Appends are idempotent per entry/outcome under
`launch-reconciliation.lock`, so `--continue`, restart and concurrent ticks
resolve once. Live owners, launch rows for the intent, conflicting or duplicate
evidence, wrong owner/predecessor/worktree, forged intents, foreign or
unapproved gates, and all non-launch effects remain non-overridable
`_hard_failure`s with their own diagnostic.

Approving `-skip` is the only release for a stage whose own record is
unrecoverable. It takes the abandon proofs plus a recorded operator reason and a
dependency policy, appends one linked `operator_skipped` resolution carrying
that reason and policy, and marks the stage `SliceStatus.SKIPPED` through
`slice_transition(SliceSkipped)`; the original journal entry, ledger rows,
proofs and plan snapshot digest stay byte-identical. Approving abandon and then
skip records both (`operator_abandoned` + `operator_skipped`), which is the
documented `abandon-and-skip`. `_reopen_after_ordered_recovery` then reopens the
scope from that checkpoint, so the skipped stage lands in
`completed_children` with `PostMergeState(NOT_REQUIRED, {operator_skip: true,
aggregate_pr_required: false})` and `current_order` advances to the next stage.
`_skip_dependents` names every node that depends on the skipped one (all later
ordered stages plus any leaf edge), and `_effective_skip_dependency_policy`
takes the stricter of the accepted manifest's `skip_dependents` declaration
(absent means `block`) and the gate answer: `proceed` runs every dependent,
`block` holds all of them, `require-named` runs only the named ones while every
unnamed dependent becomes `BLOCKED` with `blocked_by` and a diagnostic. An
answer that widens the declaration, records no policy, names no dependent under
`require-named`, or names a non-dependent is refused and consumes nothing; two
approvals that would both act are conflicting evidence and also consume nothing.

Verified end states through `run_tl_loop` (`test_skip_policy_end_to_end.py`,
plan A -> B -> C plus a sibling D in A's stage): `proceed` completes B, C and D
and reaches `TLDone`; `block` holds B and C `BLOCKED` (the skip gate name and policy
reason in `park_audit`) while D completes, and the run stays held in
`TLRunning` at that stage rather than turning terminal; `require-named` naming B
completes B and D, holds C with the unnamed diagnostic, and advances to C's
stage while staying `TLRunning`. The ordered stage path does not dispatch a
`BLOCKED` child, matching leaf dispatch, so a persisted block/require-named
answer cannot be overridden by the next tick. A fresh run may bind the
still-open issue the older run's skipped stage referenced and a fresh sub-issue:
admission has no cross-run issue-state check, dispatch and the ordinary
post-merge close path work for the new run, and the older run's files are
unchanged. An already-closed bound issue is accepted at admission; the close
path observes `closed` and records `already_closed` without a second close.
A skip is not a merge, so the post-merge issue-close path never runs for a
`SKIPPED` stage: its linked Chainlink issue stays open for a fresh plan, a
following stage's own issue proceeds and closes independently, and an unlinked
stage is unaffected. The controller has no command that closes or reopens that
issue; the operator handles it in Chainlink and plans the repair in a new
`plan.json`, which may bind the still-open issue as verified by #1599. The
operator walkthrough is `docs/guides/tl-gates-and-failures.md`. The compiled
replay is `just e2e-blocked-resume-host skip-held-stage`.
`plan revise` supports superseding such a stage with a new future node; the old
declaration keeps its identity, branch and dependency history and only the new
node is added (`spec.superseded_nodes`). Apply rebinds every dependent the dry
run reports as `blocked_dependents` through `SliceRebound`, moving `blocked_by`
from the skipped stage to the replacement and auditing both prerequisites. The
ordered dispatcher treats a stage as non-gating when all its unfinished children
are `BLOCKED` on an unmerged replacement, so it advances to and dispatches the
replacement even at a later order. `_release_rebound_dependents` runs
`SliceDependencyReleased` only after that replacement is `MERGED` (and its
post-merge recovery is `COMPLETE` when required), then rewinds `current_order` to
the dependents' stage; a failed or skipped replacement leaves them `BLOCKED` and
the scope held. A fresh replacement may share the superseded node's order and
paths (they never run together), but unrelated same-order overlap is still
refused, and a replacement behind `current_order` without that same-order proof
is refused. This is a same-run substitute for the prerequisite, not an
in-manifest issue rebind: the replacement cannot claim the skipped stage's
`chainlink_issue_id`.

A stored `configured_route_authorization` written under an older identity scheme
is history, not current authority. `_terminal_owner_recovery_proof` separates
the two: `_historical_terminal_route_authorization_is_genuine` recomputes the
saved digest with the record's own `configuration_fingerprint`, route, prior
route, gate binding, role policy and manifest, and
`_terminal_route_authorization_historical_reconciliation` creates one fresh
proof under the current accepted identity only when every binding field matches
exactly and only the versioned identity differs. The fresh record carries
`transition: historical_route_authorization_revalidated_for_accepted_configuration`
and supersedes the saved digest; the saved proof is appended to
`configured_route_authorization_history` unchanged. A forged or malformed legacy
digest is refused with
`persisted terminal-owner route authorization does not match its recorded
historical identity`. `_terminal_route_authorization_reconciliation_replay_matches`
reuses the fresh proof on repeat continuation, so crash/response-loss boundaries
at authorization, intent, launch and adoption never duplicate an effect.
`_unresolved_historical_resume_effect` keeps a dispatched-but-unresolved effect
from an older epoch held. The compiled acceptance is
`just e2e-stored-proof` (`E2E_STORED_PROOF_ONLY=1`), which prints
`STOREDPROOF-1..6` and `STOREDPROOF-ALL PASS`. Its literal counterpart is
`just e2e-stored-proof-literal` (`E2E_STORED_PROOF_ONLY=1
E2E_STORED_PROOF_LITERAL=1`), which installs the ACTUAL retained v1 proof
(`a8b9524b...`) with its historical policy and manifest (`4be5ddad...`) and
requires the shipped controller to reproduce that exact digest before linking
one fresh v2 authorization; it prints `LITERAL-1..5` and `LITERAL-ALL PASS`.
The literal mode rebinds only the assignment coordinates the v1 digest excludes
(ledger sequence, dispatch intent id, terminal invocation digest, worktree
fingerprint) to the disposable fixture.

The compiled dispatch-collision acceptance is
`just e2e-dispatch-collision` (`E2E_DISPATCH_COLLISION_ONLY=1`). It fixes the
fixture gap that the literal mode used to have: the literal fixture seeded only
the rejected action journal, so the compiled host saw one dispatch declaration.
The dispatch fixture seeds the actual prior `tl.dispatch_intended` and
`tl.spawn_requested` pair through the production `_dispatch_payload` producer,
keeps the stable logical-resume intent id, replays the old v1 request through
the production host path so the server durably records the exact prelaunch
refusal, and then runs the reauthorized v2 retry. Before the successful retry
it pauses the real compiled server after authorization persistence, request
persistence, launch and durable adoption, kills the controller and host at that
exact window, then restarts and re-runs compiled `init --continue` at each
boundary to prove the compiled crash windows, not only the Python controller
state machine. It prints
`DISPATCH-1..6` and `DISPATCH-ALL PASS`; the host resolution
and its negative controls are described in
`rust/exomonad-core/src/handlers/dispatch_authorization.rs` and
`docs/guides/changing-routes-mid-run.md`. `tests/e2e/init-recovery/seed-stored-proof.py
refuse --seed-dispatch-history` also seeds the pair for the literal mode, so the
literal acceptance now exercises the same production-shaped replay.

See [docs/guides/changing-routes-mid-run.md](../docs/guides/changing-routes-mid-run.md).

The controller reads `.exo/harness_policy.toml` once at controller start
(`tl_run` resolves `cfg.policy or load_policy()` before `run_tl_loop`). Every
dispatch uses that captured policy, so editing the file mid-run does not change
a running controller's selection; a new controller invocation (`--continue`) is
the reload boundary. The reviewer-route tests in
`tl_loop/tests/test_reviewer_route_change.py` apply the same rule to the worker
route: a configured worker harness change keeps the exact-head verdict, the
single reviewer attempt, the same owner/publication, and the counters, and only
the next dispatch uses the new route.

Per-slice route *prescription* is not implemented. It would extend the closed
slice schema and manifest digest, constrain `select_agent_type` to an allowed
prescription, and teach `_dispatch_route_fields`, `resume_pr`, and
`resume_blocked_leaf` to treat a prescribed allowlisted route as configured.
The guard itself would not need a new rule.

## FSM parity fixture

`tl_loop/fsm/` is a pure port of `.exo/roles/devswarm/TLPhase.hs`. The golden
fixture is generated by the Haskell role test exporter and includes the Git blob
hash of that source file. Regenerate it after any TLPhase change with:

```bash
just tl-loop-golden
```

The Python test suite rejects a stale fixture, including when the Haskell source
changes without regeneration.

The phase-level predicates in `tl_loop/fsm/terminal.py` are the authoritative
terminal mechanism for the programmatic TL. The WASM TL role no longer carries
a coordination stop hook; its worker and reviewer lifecycle hooks remain
independent. The Python loop owns terminal decisions without copying nudge prose
or external checks for uncommitted work and missing PRs.

## Review loop and repair boundary

The review loop has two levels, and only the second uses a model.

**Inner loop (deterministic, no model).** While `SliceState.review_rounds <
reviewer_max_rounds`, a reviewer NO-GO and a pre-merge CI failure on the
reviewed head are forwarded verbatim to the live PR owner.
`tl_loop.rlm.repair.forward_review_findings` calls watcher_pr_state first
(the PR must be open, unmerged, with head branch and SHA), builds the
seven-section handoff with the reviewer's reasons as ROOT CAUSE and the slice's
own paths and test plan as the other sections, dispatches only through
resume_pr, and increments the owning slice's attempts once after a successful
dispatch. No owned-path validation applies because the content is the
reviewer's, not a model's. A round is one completed reviewer verdict
(`ReviewVerdictObserved`) or one first CI failure on the reviewed head
(`CIStatusObserved`); a repeated CI failure for the same head is not a round. No
repair creates a branch, leaf name, or agent type. This path needs no
`review_model_choice` and no model. A configured reviewer route change is not a
round event: a verdict already persisted for the same head is neither invalidated
nor re-requested, a `ReviewerIdentityObserved` replacement updates the reviewer
identity for the same head, and `review_rounds`/`tl_intervention_attempts` keep
counting. These are structural pins: `derive_next_action` and `slice_transition`
take no reviewer-route input, and a structural test fails if one is added. The
reviewer route is configured, not selected: no `select_agent_type` call uses the
reviewer role, so there is no reviewer harness/model escalation. Reviewer
identity attribution after a harness change is a Rust resolver concern
(`resolve_reviewer_invocation`); the Python state tests do not exercise it.

**Outer loop (roles.tl, only at the ceiling).** When the reconciler reports
`review_rounds_exhausted`, `_judge_review_stuck` in `loop/driver.py` runs. If
`SliceState.tl_intervention_attempts` has reached `roles.tl.escalate_after_attempts`
the human gate opens with no model call. Otherwise the intervention is
checkpointed first, then `tl_loop.rlm.tl_judgment.judge_review_stuck` makes one
`review_stuck` judgment whose closed schema is `{action: guide|escalate, reason,
handoff?}`. `guide` carries a `RepairHandoff`;
`dispatch_guide_handoff` validates it against the slice's owned paths and
dispatches it through resume_pr, and the slice's `review_rounds` is reset to 0
(`ReviewRoundsReset`). `escalate` parks the slice with `review_rounds_exhausted`
and opens the named human gate. A malformed or out-of-boundary guide, a backend
failure, a context overflow, or an exhausted `roles.tl.token_budget` parks the
slice with `ParkCause.REVIEW_STUCK` and the error in `dispatch_error`; nothing
falls back. Each judgment emits `tl.review_stuck_judged`. A shadow (inactive)
controller only records the gate. An active controller without
`tl_model_choice` or `policy` raises.

**Parent integration failure.** A CI failure on a persisted aggregate PR after
its child integrations, or a conflict merging that aggregate into its parent,
uses one `roles.tl` `integration_failure` judgment. `delegate` must carry a
complete `RepairHandoff`; `dispatch_guide_handoff` validates it against the
aggregate slice's owned paths and resumes the existing owner through
`resume_pr`. `escalate` opens `tl-integration-failure` for aggregate CI or
`tl-integration-conflict` for a parent merge conflict. The counter is stored on
the integration candidate and bounded by `roles.tl.escalate_after_attempts`;
each call is charged to `roles.tl.token_budget`. Reaching the ceiling or
failing to produce a valid judgment opens the human gate without a fallback.
Direct leaf CI failures stay in the deterministic inner loop.

### roles.tl model resolution and backend

`tl_loop.rlm.tl_judgment.build_tl_model_choice` runs at startup in both
`__main__` config sites (`_run` and `_redispatch`), inside the guarded block that
records an exit reason through `RunStore.record_exit_reason`. The model comes from
the first `roles.tl.allow` entry in `.exo/harness_policy.toml`: a
`harness/model` entry pins it; a bare harness resolves through
`.exo/model-catalog.json`. Neither resolving raises `TLModelResolutionError` naming
the file to fix. The bare harness name is never used as a model id (plan
authoring's `_catalog_model_id` keeps its own, separate behavior). The returned
`RlmModelChoice` carries `RlmRoleLedger(budgets={"tl": token_budget})` bound to
the run's restored `BudgetLedger`; each completed call checkpoints actual spend
to `role_spent["tl"]`. Plan authoring uses that same charge path and requires
the corresponding `RunStore` when the choice has role `tl`.

`tl_loop.rlm.subprocess_backend.SubprocessRlmBackend` is the tool-free backend: one
stateless CLI call per request, in an empty scratch directory. `claude` runs
`claude -p --output-format json --model <id> --no-session-persistence --tools ""`
and reads authoritative usage from the envelope; `codex` runs `codex exec --model
<id> --sandbox read-only --ephemeral --ignore-user-config` and reads
`--output-last-message`; `opencode` runs `opencode run --standalone -m <id>`
(OpenCode has no CLI flag that disables tools, so the backend sets
`OPENCODE_PERMISSION={"*":"deny"}` for every call; it also uses an empty working
directory and omits `--auto`). Codex and OpenCode report no usage here, so the
charge is the deterministic `ApproximateTokenCounter` estimate. Any other
harness, or a harness binary not on PATH, refuses startup. Each call logs the
command and prompt size before it runs, and the exit code, response size, and on
failure the stderr after. A call that exceeds `DEFAULT_CALL_TIMEOUT_SECONDS` (600)
raises `RlmCallError`.

`just tl-loop-live-smoke` runs tiny addition judgments through the installed
backend CLIs and checks the parsed result and token charge. Claude and Codex need
`EXOMONAD_TL_SMOKE_CLAUDE_MODEL` and `EXOMONAD_TL_SMOKE_CODEX_MODEL`. OpenCode
defaults to the published free text models from both Zen (`opencode/`) and Go
(`opencode-go/`), trying each provider's list until one model passes. Override
the list with comma-separated `EXOMONAD_TL_SMOKE_OPENCODE_MODELS`; only cataloged
free IDs are accepted, so paid Zen/Go models cannot be selected accidentally.
Use `just tl-loop-live-smoke --harness opencode` to run only OpenCode. The free
Go preview models are time-limited; the catalogs can change. Codex's
`--ignore-user-config` skips `$CODEX_HOME/config.toml` while retaining account
authentication from `CODEX_HOME`; the live recipe exercises that exact invocation.

## Recursive sub-TL ownership

`WorkPlan.sub_tls` runs a child `tl_run` directly, without `fork_wave` or a
Claude session. Each direct child has a positive sibling-scoped `order`;
children with the same order form one `OrderedStage`, and recursive children
restart their order at `1`. A child checkpoint lives at
`.exo/tl-loop/<parent_run_id>/<sub_tl_id>/run.json`; a grandchild nests below
that child directory. Parent state contains only its direct sub-TL slice and
the child terminal result.

The ordered integration contract distinguishes the child result from the
parent fold. `AggregateCandidate` binds a child PR to its head, patch digest,
and original base. `CodeReviewEvidence` is head/patch-bound, while
`IntegrationEvidence` is base/head/tree/CI-bound. The centralized integration
transition table rejects illegal lifecycle edges; base invalidation enters
`NEEDS_BASE_REVALIDATION`, while head invalidation enters aggregate repair.
The controller activates only the persisted current numeric stage: its
same-order children run concurrently, and the next stage cannot activate until
every child in the current stage has completed its own integration and
post-merge recovery. Stable child ID order controls aggregate integration,
independent of dispatch or review completion order. Legacy sub-TL plans without
`order` remain one order-1 stage.

Aggregate PR integration uses the accepted `aggregate_approval_mode` policy.
Omission means `parent`; the reserved `reviewer` value is rejected before
dispatch because aggregate reviewer phases are not implemented. The compatible
default is deliberately excluded from the historical manifest projection, so
existing plans do not acquire a new manifest digest. Once child receipts,
published PR ownership, Git lineage, exact head/tree/base/patch and CI have
been revalidated, the parent controller persists an immutable approval receipt
in that candidate's RunStore history before invoking `merge_pr`. The receipt
binds the parent and child scope, repository, accepted manifest, approval
policy, compare evidence, reviewed leaves and lineage proof. `merge_pr` carries
only a receipt reference plus the current controller epoch; the final host
boundary must resolve and revalidate it. This decision is not a Forgejo review
and does not change the authenticated exact-head review requirement for leaf
PRs.

Branches use the coordinate form `{parent}.{name}`. A child PR targets its
parent branch, recorded as the child slice `base_ref`. Run state records the
owner branch, owner worktree, parent lineage, and recursion depth. Creating a
live run that claims an already-owned worktree fails closed. The claim scan
walks only the active run forest: it skips checkpoints beneath a top-level
`root.invalid-*` recreate archive or the reserved top-level `repair-backups`
operator snapshot tree, while a genuine active sibling, child, or nested run
that claims the same worktree is still refused. A claimant the scan can return
is therefore always a live checkpoint, so the refusal message needs no backup-
or archive-specific branch. `max_depth` parks the attempted recursive slice
with `schedule_deadlock` and raises `DepthLimitExceeded`.

Ledger readers may set `scope_run_id` and `scope_agent_id`. An agent scope
includes the agent's own events and its directly spawned children, so a root
reader does not consume a grandchild review event.

Recursive completion is handed upward through durable child checkpoints. A
sub-TL owns Chainlink integration for slices in its scope; the root orchestrator
does not close their issues or supply an ID. An unlinked child remains eligible
to complete and release the next plan stage once its post-merge recovery is done.

### Ordered-child recovery gate answers

`--continue` reopens an ordered child only when the durable checkpoint proof
holds: matching plan manifest, child branch and worktree, parent ownership,
accepted dispatch intent, an exit diagnostic bound to the exact child
checkpoint revision, and a retryable exit reason. When any proof fails the run
keeps `tl_failed` and opens `tl-ordered-child-recovery-<child>`.

The marker comparison reads the current child revision through
`RunStore.load()`. A malformed marker or a load that raises `OSError` or
`ValueError` does not match; a store without the required `load()` method is a
programming error.

During terminal-owner recovery, `_terminal_owner_ledger_proof` returns
`(None, reason)` when the accepted launch lacks a dispatch invocation ID, agent
ID, intent ID, or branch. Its caller keeps that proof unresolved. Ordered
recovery passes plans through `_accepted_work_plan`: a `WorkPlan` is retained,
and a raw mapping is parsed through `WorkPlan.from_mapping` before recovery
reads its leaves.

An answer to that gate is a decision, and the two non-approvals are treated
differently from each other only in what they release, never in what they may
undo. `pending` and `rejected` both leave the run gated, and neither is ever
written back to `pending`: `_hold_ordered_recovery_gate` opens a gate only when
its name has never been recorded, so a decline survives every later `--continue`
instead of silently re-asking the question.

`approved` releases the recovery in exactly one case: when the sole unproven
fact is how the child's exit reason is classified, because every ownership,
publication, merge, and effect-reconciliation proof already holds. An operator
may overrule a judgement about a message; no answer can manufacture an ownership
binding or un-run an effect that may already have landed. The other failures —
a branch that is not the declared owner's, publication evidence needing
integration reconciliation, an in-flight merge, a sibling in an unsafe terminal
state, or an unreconciled action-journal entry — stay gated however they are
answered, and the slice must be re-decomposed or escalated instead. An approved
gate can also never release a run whose failed child cannot be uniquely
identified, because reopening that scope would relaunch siblings.

An approved recovery of a child whose controller already exited relaunches that
child with a fresh invocation id, dispatch generation, and `sub_tl_recovered`
boundary. Without that, the relaunch resolves the same agent name and would
deliver to the pane that already exited, failing with `tmux paste-buffer target
pane has exited` and leaving the run `tl_failed` after being told to recover.
The replacement id is derived from the child's own exit diagnostic revision, so
a repeat recovery reuses it instead of advancing the generation without a child
ever running. Branch, worktree, controller identity, PR, head, and publication
binding are all preserved: the child is reopened, never duplicated.

`park` opens its named gate before writing the parked state, so a controller
that dies between the two leaves the operator's question rather than a parked
slice nobody was asked about.

Chainlink create results normalize through `chainlink_issue_id`: `issue_id` is
canonical and `cicoIssueId` is the legacy Haskell shape, and both resolve to the
same positive integer so one escalation reconciles against exactly one issue. A
shape carrying two different positive ids raises `AmbiguousIssueId` instead of
picking one, and `_issue_id` — the total reader used for stored records — treats
the same shape as unprovable.

## Operator task-budget reset

`tl_loop.loop.task_budget.execute_task_budget_reset` applies an authenticated
operator reset to one published slice parked with `task_budget_exceeded`. It
compare-and-sets both the parent and child checkpoint revisions, the current
attempt, timeout, and token reservation before changing the slice. The action
journal returns the confirmed receipt on replay, and the manifest-based reopen
preserves the existing scope and PR owner. A reset may adjust that slice's
reservation and timeout; it does not edit the human-authored role or harness
ceilings in `.exo/harness_policy.toml` or the project task timeout in
`.exo/config.toml`.

## Learned dispatch policy

`tl_loop.select.learned_policy.DispatchPolicyStore` persists optional learned
dispatch data at `.exo/tl-loop/dispatch-policy.json`. A missing document is
the empty version-one policy. Mutations use the M2.2 atomic writer, snapshot
the prior revision under `.exo/tl-loop/dispatch-policy.snapshots/`, and append
a trigger to durable history. `rollback(revision)` restores the snapshot's
decomposition, preferences, and repair patterns while recording a new
rollback revision.

Learned harness preferences are validated against the human-authored
`.exo/harness_policy.toml` allowlist. The M4 selector receives a validated
policy by dependency injection and may use it only after authoritative cost
rank, capability, and budget filtering; it cannot widen an allowlist or
change any ceiling.

## Evidence-gated wave refinement

`tl_loop.harness.refine.maybe_refine` is callable only when the durable FSM
phase is `TLAllMerged`, `TLDone`, or `TLFailed`. It reads the immutable
`LedgerReader` projection (or an equivalent sequence-bearing event iterable),
refuses hard findings and partial sequence ranges, and never refines during a
live wave.

The closed triggers are repeated task-class failure, a repeated successful
tactic, repeated delegation of an allowed role, and repeated behavior policy.
The default threshold is two observations and is configurable. Every learned
entry stores the contributing `run_seq` values in the policy `evidence` map;
entries without evidence fail validation. Capability pass/fail aggregates are
stored separately with their own sequence evidence and remain bounded by the
human-authored harness allowlist.
