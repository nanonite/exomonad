# Plan drift and aggregate publication recovery: root cause and fix specification

Investigation date: 2026-10-13. Tracking epic: ExoMonad Chainlink #1190 in
`<repo-root>/.chainlink/issues.db`.

Execution chain: #1191 (plan reconciliation) → #1192 (aggregate ownership recovery)
→ #1193 (regression prevention and documentation) → #1194 (operational acceptance).
Each successor is blocked by its predecessor in Chainlink.

This is a specification and investigation, not authorization to repair the live
run, merge a PR, install binaries, or restart the controller. Implementation belongs
in `<repo-root>`; the affected run belongs in Beast's
workspace. Issue IDs in these two repositories are separate namespaces. The epic and its four children are tracked in ExoMonad; architecture and escalation references #811/#823/#824/#821/#820 refer to Beast.

## Summary

The immediate revision failure is a deliberate integrity check. The accepted
snapshot and its SHA-256 agree, but rebuilding a manifest from that snapshot does
not reproduce the persisted root manifest. There is no revision transaction
journal to replay. Startup recovery handles interrupted journaled revisions; it
does not resolve pre-existing, unjournaled divergence.

The observed divergence extends beyond the snapshot: both root and child recursive
FSM plan digests differ from their persisted manifest digests. The manifest leaf
IDs and task text agree with the edited candidate, including changes to the
completed architecture leaf. This is consistent with state being updated outside
the full revision transaction, but the initiating writer and exact sequence have
not been established. It is not evidence that the revision guard caused the drift.

A separate publication boundary is parked. The child records architecture PR #45
as merged and its leaf bookkeeping complete, while the root has no aggregate PR
binding. Its recorded reason is missing or mismatched durable subTL invocation
registration. Correcting plan identity does not establish publication ownership
or satisfy aggregate review and CI gates.

The requested future-slice change is narrower than the edited candidate: optional
IDs on #814, #812, #813, and #815. Rewriting the completed #811 task or issue
binding must not be smuggled through reconciliation. Existing merge and issue-close
receipts remain historical evidence even if a declared plan binding is absent.

## Verified evidence

Evidence was read from the live local files; no controller state was changed by
this investigation. Hashes identify this observation, not an evergreen recovery
input. Recompute all evidence at application time.

| Observation | Evidence |
| --- | --- |
| Saved snapshot integrity holds | `.exo/tl-loop/plan.snapshot` SHA-256 and `plan.snapshot.sha256` both equal `a62714f4485cedc12000ea8fd1c2e493e696ee86dfa3d8b1ca41ff2c557efb0d` |
| Candidate differs | `plan.json` SHA-256 `79bd33f73524e8a0e8e2beaca4b0c90f0b9a4b89426832fb5c0f4e58457b93c2`; all five leaves gain IDs and changed task wording |
| Revision journal absent | `.exo/tl-loop/plan-revision-transition.json` does not exist |
| Root manifest already carries candidate leaf IDs/text | `root/run.json`, checkpoint revision 41228; manifest revision 1; digest `1672b25f78001bb94d3b095ff9055149464e991138a20250c3007af2c5428b84` |
| Root FSM still references another plan digest | `root/run.json` FSM payload digest `50a7158c9441f4cb206037e00e5c6c03caf2cb79e2f4023fbb655e9fff53f3f7` |
| Parent and materialized child manifests agree with each other | `root/substitution-model-architecture-stage/run.json` manifest equals the parent's embedded child manifest |
| Child FSM and manifest disagree | Child manifest digest `f218c16dbad5c5a25769e1e8f18919f6d22d4a6b900d9b43e8cc9d935d87fbed`; FSM digest `687ccbc9f872debccc857c660dee44801c9c86eba06e559588e17579e07220a1` |
| Architecture leaf integration is already complete locally | Child phase `tl_all_merged`, leaf status `merged`, PR 45; post-merge phase `complete`, Forgejo merge receipt and issue-close journal ID `chainlink-close:811` |
| Chainlink architecture issue already closed | `chainlink show 811`: closed 2026-10-08 |
| Root aggregate publication remains blocked | Architecture stage status `parked`, PR number null; `park_cause=publication_blocked`, `park_audit.error_kind=missing_invocation_registration`; missing evidence lists invocation ID, slice ID, head branch |
| Future stages are not yet dispatched in the root projection | Orders 2–5 remain pending; child records have null invocation and dispatch-intent IDs |

The operator reports aggregate PR #46 remains open to `main`. Its current remote
status, exact head/base, and ownership were **not independently queried** in this
investigation. Recovery must obtain fresh authoritative evidence; neither this
report nor a branch-name match is sufficient to adopt it.

Source anchors in the ExoMonad checkout:

- `tl_loop/state/plan_revision.py:43`: baseline consistency is checked before
  candidate diff/protection analysis and recursive scope loading.
- `tl_loop/state/plan_revision.py:141`: `_ensure_snapshot_matches_manifest`
  raises `unversioned_plan_drift` rather than adopting current state.
- `tl_loop/state/plan_manifest.py:137`: node identity includes task text and
  `chainlink_issue_id`; these are protected after dispatch/completion.
- `tl_loop/state/plan_revision_protection.py`: protected mutations, runtime
  digest drift, stage projections, and record bindings have independent checks.
- `tl_loop/state/plan_revision_state.py`: validates materialized children against
  parent manifests; the canonical child is beneath `root/`, not the sibling directory.
- `tl_loop/state/plan_revision_apply.py`: lifecycle/revision/scope locks,
  reanalysis, expected-before state, and transaction preparation.
- `tl_loop/state/plan_revision_transaction.py`: durable multi-file replay.
- `rust/exomonad/src/init.rs:4855`: launcher recovery is gated by existence of
  `plan-revision-transition.json`.
- `tl_loop/loop/driver.py:12173`: `_registered_aggregate_invocation` attempts
  rehydration, then rejects publication if registration cannot be validated.
- `tl_loop/loop/driver.py:12920`: watcher adoption exists for publication recovery,
  but needs a correlated publication identity. Missing registration can reject
  earlier, before the `file_pr` recovery/adoption boundary.
- `docs/guides/programming-the-tl.md:220`: documents future-work revision and
  explicitly leaves already-drifted state to a separately verified path.
- `tl_loop/tests/test_plan_revision.py:416`: existing test deliberately requires
  unversioned drift to fail closed; there is no repair assertion in that test.

Reproduction using the existing ExoMonad development interpreter, with bytecode
writing disabled: `analyze_plan_revision(Beast_workspace)` returned
`unversioned_plan_drift` and the documented reconciliation message.
Two existing focused tests passed: unversioned drift rejection and read-only
future-leaf issue-binding revision (`2 passed, 13 deselected`). These validate
current behavior; they do not validate a proposed repair.

## Causal analysis and specification gaps

1. **Immediate cause:** the baseline manifest equality prerequisite fails. The
   analyzer never reaches candidate protection checks. An apparently harmless
   future ID addition therefore cannot proceed while baseline integrity is broken.
2. **State consistency failure:** plan snapshot identity, manifest identity, and
   recursive runtime identity have not moved together. Agreement between candidate
   text and manifests is insufficient because execution references and accepted
   history disagree. The exact writer is unknown; investigate validated backups,
   action journals, and revision audit records before attributing fault.
3. **Recovery coverage gap:** transaction replay requires a journal. There is no
   specified audited operation to reconcile unjournaled drift while proving which
   declarations governed already-executed work. The error message names a path that
   is not provided by this revision workflow.
4. **Independent workflow blockage:** aggregate publication requires durable
   invocation correlation. Leaf merge into the architecture branch does not mean
   architecture integration into `main`. A matching open PR cannot safely be
   inferred or created anew without checking its owner and receipts.
5. **Under-specified handoff:** the prior plan blurred optional leaf tracking,
   issue-closure policy, retroactive edits, plan repair, and publication recovery.
   Chainlink #823 records the operator's correction: IDs are optional slice
   metadata, subTLs integrate their slices, and root orchestrates. Its earlier
   coordinator-closure note is expressly superseded. Current candidate task text
   also conflicts with retained declaration steps/done criteria about closure.
   Future policy wording changes require a separate explicit revision scope.

No evidence here establishes a model-specific failure or proves which original
issue caused the state divergence. The actionable finding is an incomplete recovery
contract plus inconsistent persisted identities, not a reason to loosen integrity.

## Required recovery contract

Use a dedicated operator reconciliation operation. `plan reconcile` below is a
**proposed** command name, not an existing executable command. Keep ordinary
`plan revise` strict; keep interrupted-transaction recovery separate.

The dry run must independently decode and report the snapshot/digest, candidate,
root and canonical child manifests, FSM digests, record revisions, stage projection,
dispatch and publication ownership, and retained receipts. A baseline failure must
not hide other inconsistencies. It must identify the exact changed fields and
proposed correction for each target, protected status, evidence source, rejected
alternatives, and unresolved blockers. Dry run has zero filesystem/network mutation
and zero dispatch effects.

Authority is field-specific. Use validated dispatch-time declarations and durable
execution receipts to protect executed identities; use a verified accepted plan
baseline for plan reconstruction. A backup is supporting evidence only after
schema, digest, run/scope/owner identity, and historical provenance are checked.
Do not choose the current candidate, newest file, or manifest as a blanket source
of truth. Restoring a proven earlier declaration is distinct from rewriting history.
If sufficient proof is absent, report precisely what is missing and stay parked.

Apply accepts an explicit reason and the dry-run evidence fingerprint. It acquires
the existing lifecycle/revision/participant locks, re-reads inputs, and rejects any
stale checkpoint, plan bytes, ownership, or receipt. Commit the approved baseline,
digest, recursive manifests, relevant FSM/record bindings and audit as a journaled
recoverable transition. Never clear completion, alter branch/dependency history,
invent invocation IDs, recalculate receipts to fit edited text, close issues, dispatch
work, publish PRs, or start the controller. A repaired baseline must reconstruct the
same manifests at their recorded revisions and have consistent runtime references.
Completed leaf and PR evidence must remain valid and attributable.

Only after reconciliation should ordinary revision add optional IDs to proven
undispatched leaves. If IDs already exist in the verified baseline, report a no-op.
Preserve the completed #811 declaration and all existing task wording for this
metadata-only request. A changed historical policy must be an explicit separately
specified operation, not an inferred part of this fix.

Publication reconciliation is separate: query authoritative PR/watcher evidence,
validate repository, owner, run/scope/slice, durable invocation correlation,
head/base branches, current SHAs, and patch/publication evidence. Reuse a uniquely
proven existing PR binding. Missing ownership proof, multiple candidates, remote
unavailability, or stale evidence keeps the stage parked. Do not manufacture a
registration from a PR number. Recovering a binding permits review to resume;
it does not manufacture GO/CI success or prove the aggregate is merged.

## Implementation order and testable completion paths

Create separate implementation issues for the following phases, with dependency
edges. Work remains in ExoMonad; an operational acceptance issue owns later use
against Beast. No live repair is part of this investigation.

1. **Audited plan reconciliation and drift diagnostics.** Build a synthetic fixture
   reproducing intact snapshot digest, missing journal, changed protected leaf,
   updated manifest, stale root/child FSM digests, completed leaf, and parked root.
   Require a full diagnostic report, provenance-backed reconciliation or explicit
   blocker, strict ordinary revision rejection, zero-effect dry run, stale-input
   rejection, lock timeout behavior, symlink/path validation, and restart replay at
   every durable write boundary. Verify no duplicate audit transition or lost receipts.
2. **Aggregate publication ownership recovery.** Preserve the leaf merge and child
   completion; correlate a synthetic existing aggregate PR with durable ownership.
   Resume only aggregate review after binding. Cover missing/mismatched invocation,
   wrong repository/base/head/owner, two plausible PRs, PR head change, API timeout,
   process interruption, and idempotent replay. No duplicate PR/dev leaf; unavailable
   authority stays parked; CI and reviewer evidence remain bound to the exact head.
3. **Regression prevention and supported workflow.** Inventory writers and recovery
   scripts touching snapshots, manifests, and FSM plan bindings. Establish that all
   plan-changing paths use the audited transaction or refuse unsafe changes. Document
   the distinction between revision, journal replay, drift reconciliation, and PR
   adoption; include optional-null issue metadata and the completed-work restriction.
   Add an end-to-end fixture joining the first two repairs with future-only revision.
4. **Operational acceptance on Beast.** Obtain a fresh evidence bundle and an
   explicit recovery decision, reconcile the baseline, apply only the intended future
   metadata delta, and correlate PR #46 if it remains the proven aggregate. Validate
   review/CI and aggregate integration before order 2 becomes dispatchable. Preserve
   #811 completion and do not rerun architecture work. Retain before/after fingerprints,
   reasons, receipts and replay evidence; require zero effects on repeated acceptance.

Test environment: Python unit/fixture tests use the repository's declared development
interpreter (`EXOMONAD_PY` or `tl_loop/.venv/bin/python`), temporary state roots, and
fake authority adapters. Run existing plan revision, manifest, recursive orchestration,
publication recovery, and touched driver tests. Rust CLI changes additionally require
focused Rust tests, formatting and clippy. Real Forgejo/controller acceptance is an
explicit integration environment, never a unit-test dependency. A missing interpreter,
Forgejo service, credentials, or timeout is recorded as a blocker/skip, not success;
operational closure requires the actual integration evidence.

Evidence output must use structured serialization, bounded messages and escaped
untrusted text. Redact credential-bearing repository URLs, tokens, stderr secrets,
and reason/actor secrets before logs, reports, or Chainlink comments. Hash complete
local inputs without publishing their secret contents. Test newline/control-character
escaping, UTF-8 truncation, credential redaction and retained receipt validity. A
successful run of happy-path tests alone is not closure evidence for the epic.
