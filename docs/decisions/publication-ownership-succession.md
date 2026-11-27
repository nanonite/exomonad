# Publication ownership succession across session recreation

## Decision

`--recreate` preserves the ledger-owned publication registry and agent
identity. When a same-owner invocation is started again, the controller
appends an `invocation_succession` record to each matching publication. The
original `invocation_id` is never rewritten.

Adoption is allowed only when the agent identity, head branch, base branch,
slice ID, provenance, PR number, and head SHA all match. The invocation ID is
the sole field that may differ. A succession is append-only and idempotent by
`from_invocation_id`/`to_invocation_id`.

The watcher accepts a current invocation only when it is reachable from the
publication invocation through the succession chain. An unprovable mismatch
is surfaced through the effect response and parks the slice with
`publication_ownership_unresolved` behind a stable human gate. The controller
never edits `published-heads.json` directly; registry reads and writes stay
behind the Rust effect boundary.

## Handoff provenance resolution

The publication registry records the invocation that originally filed a head,
while dispatch_invocation_id identifies the invocation currently being
reconciled. Those values can differ after a same-owner succession. The
existing precedence in _publication_from_watcher is intentional: the
current dispatch identity wins, followed by an already-bound publication, and
then the host publication record for a first recovery. This preserves the
current-owner handoff without rewriting the registry's original evidence.

The reconciliation backfill has one provenance route: it reads
PublicationBinding.invocation_id after _publication_from_watcher has folded
the host observation into the binding. It does not read the raw watcher
record a second time. The raw record is still used by the separate
tl.handoff_reconciled diagnostic payload when a handoff cannot be built; that
read explains a missing-evidence report and does not resolve handoff state.

## Owned head advancement on the same published PR

A CI repair normally ends with the owning agent pushing a new commit to the PR
branch it already published. That push creates no new `file_pr` publication, so
the registry's newest head for the PR is the previous head. The watcher used to
fail closed here: ownership was computed only from an exact PR/branch/base/head
record, so the first observation of the repair head parked the slice with
`publication_ownership_unresolved` even though the owner, branch, slice, and
invocation were unchanged.

The watcher now proves an advanced head before it reports ownership. A
ledger-owned record for the same PR and branches may prove the observed head
only when:

- the publication's resolver-backed owner identity still matches its head and
  base branch, slice, and invocation provenance (current invocation or recorded
  succession); and
- the observed head descends from the record's head (`git merge-base
  --is-ancestor`).

The watcher then appends a new ledger-owned record for the observed head with
the predecessor's invocation provenance. The predecessor record is never
rewritten, and the registry remains append-only. A diverged or unrelated head,
a different owner or slice, missing invocation provenance, and an unresolvable
ancestry all remain unresolved and park behind the human gate.

Registering a repair head is not a review. Forgejo verdicts are still matched to
the exact head, review readiness still requires `reviewed_head == head_sha`, and
the controller resets the previous verdict when the surviving publication head
changes. The advanced head therefore needs a fresh review before it can merge.

Issue #1605 reports this shape: before the repair push the controller observed
verified ownership for the then-exact registered head, and the registry retained
the original invocation. That timeline is consistent with head drift, but it is
not independent proof: this record was written without inspecting the live Beast
worktree, so neither the reported descendant relationship of the repair commit
nor the reported continuity of the invocation is asserted here. The exact-head
lookup alone would still refuse a pre-push observation if the current invocation
had changed without a recorded succession, but the issue does not establish
whether that happened. The implementation therefore does not depend on which
report is true: a proven descendant registers, while a rewrite, a changed owner
or slice, missing provenance, or an unprovable invocation lineage all remain
unresolved behind the human gate. Succession stays an explicit
`resume_pr`/`--recreate` boundary and is never inferred from an observation.

## Rationale

Restarting a process does not create a new publication owner. Recording an
explicit succession preserves the evidence needed to distinguish a legitimate
session restart from a branch, slice, or provenance mismatch, while allowing
repeated `--recreate` runs to converge without duplicate reviewers, PRs, or
budget charges.
