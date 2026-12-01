# Beast live reconciliation rejection: reviewable RCA

Date: 2026-10-13. ExoMonad tracking: #1194 (live acceptance), #1191
(reconciliation implementation). Beast issue numbers below refer to the Beast DB.

## Conclusion

The updated binary correctly diagnoses drift, but its recovery eligibility rules
cannot repair the protected declaration changes present in this run. The failing
live case combines two independent blockers: legacy/default declaration differences
on the already-dispatched subTL, and task/issue-binding changes on its completed leaf.
The current proof policy rejects both. Existing tests encode this conservative
behavior, so their success does not establish live recoverability.

This conclusion concerns the current rejection, not the origin of the drift. The
initiating writer and exact chronology remain unknown. This report does not propose
bypassing protection or treating a matching FSM digest as sufficient proof by itself.

## Reproduction and evidence

Run from `<beast-workspace>` using the installed binary:

```
exomonad plan revise --dry-run
exomonad plan reconcile --dry-run
```

The first rejects unversioned drift. The second emits a report successfully but
returns `can_apply: false` with two `protected_identity_unproven` blockers:

- `root/sub_tl/substitution-model-architecture-stage`
- `root/sub_tl/substitution-model-architecture-stage/leaf/issue-811-substitution-model-architecture`

Installed binary SHA-256:
`81a2fe377d7b3946d63773a3c3db64afd8cf879a534dd7ef76052e9fb381bb36`.
Dry-run fingerprint:
`6507d09ada06195ee99e2572ef0a9e5d3d09f63b3523f05f7607054237d48977`.

Evidence retained in Beast:
`.exo/tl-loop/repair-backups/acceptance-test-20261013T235007Z/`
(`reconcile-dry-run.json` and `result.json`). All reported input hashes were
rechecked unchanged after the dry run. No reconciliation/revision was applied and
no controller was resumed.

The saved snapshot matches its SHA-256 file. Reconstructing it produces:

| Scope | Reconstructed accepted digest | Existing FSM digest | Current manifest digest |
| --- | --- | --- | --- |
| root | `50a7158c9441f4cb206037e00e5c6c03caf2cb79e2f4023fbb655e9fff53f3f7` | same as accepted | `1672b25f78001bb94d3b095ff9055149464e991138a20250c3007af2c5428b84` |
| architecture child | `687ccbc9f872debccc857c660dee44801c9c86eba06e559588e17579e07220a1` | same as accepted | `f218c16dbad5c5a25769e1e8f18919f6d22d4a6b900d9b43e8cc9d935d87fbed` |

Thus the remaining rejection is not `runtime_digest_unproven`: both runtime
digests already agree with the reconstructed accepted snapshot. This supports
investigating restoration to that baseline; it does not prove who changed the
manifests or which task governed every historical invocation.

## Cause 1: structural legacy differences block the dispatched subTL

The root restoration diff contains:

- `child_manifest_digest`
- `declaration.order_explicit`: absent -> true
- `integration_contract.leaf_review_owner`: absent -> leaf
- `integration_contract.aggregate_review_owner`: absent -> aggregate
- `integration_contract.aggregate_repair_owner`: absent -> aggregate

The snapshot declares `order: 1`. Its integration object and the current root
manifest integration object both explicitly contain only aggregate PR required,
base revalidation required, and merge strategy. Current decoding supplies the three
owner defaults, and `_manifest_plan` serializes those owners plus `order_explicit`.
`changed_node_fields` compares raw structure; missing values differ from explicit
defaults.

In `tl_loop/state/plan_reconciliation_guards.py:67`,
`_protected_change_unproven` has one exception: a materialized child whose changed
fields are **exactly** `("child_manifest_digest",)` is permitted. These additional
fields prevent that exception, so the dispatched architecture stage is blocked.

Verified cause: the exact-field-set guard rejects the observed structural delta.
Open design question: whether absent ownership/order fields are demonstrably
equivalent under the producer version that wrote the historical manifest. Current
defaults alone are insufficient to assume historical semantic equivalence.

## Cause 2: completed-leaf restoration is rejected without proof evaluation

The completed leaf's restoration diff contains:

- `chainlink_issue_id`: current 811 -> accepted null
- `task`: rewritten current wording -> original accepted wording

PR45 is recorded merged, post-merge bookkeeping is complete, and Beast #811 is
closed. Consequently `_node_is_protected` returns true.

For this field set `_protected_change_unproven` simply returns the protection
predicate. It does not examine the matching accepted FSM digest, dispatch-time
declaration receipts, validated backups, or historical invocation evidence. The
public CLI accepts a reason and expected fingerprint; neither is a proof-import
mechanism. The fingerprint proves inputs have not changed since inspection, not
that a protected restoration is authorized by execution history.

Verified cause: this implementation categorically rejects the completed leaf's
task/issue-binding restoration. The diagnostic's claim about unavailable dispatch
proof is broader than the actual predicate: no restoration-proof evaluator is
called for this case. Whether adequate historical proof exists remains unverified.

## Why the tests passed

`tl_loop/tests/test_plan_reconciliation.py` demonstrates the distinction:

- `_plan_document` gives the completed leaf issue ID 811 in both accepted/current
  plans; normal fixture construction retains its task text. The root and candidate
  manifests are both built through the same current serializer.
- `test_apply_restores_only_proven_future_drift_and_keeps_completion_receipt`
  repairs future-only drift. Its protected parent changes only by child digest,
  qualifying for the narrow exception; its completed leaf is unchanged.
- `test_dry_run_reports_snapshot_manifest_fsm_and_protected_leaf_drift` rewrites
  the completed task and explicitly expects `can_apply: false`, even while FSM
  digests match accepted manifests.

The focused revision tests passed (2); the reconciliation suite passed (20).
Those results validate the implemented conservative policy. The real combination
of legacy fields plus protected leaf ID/task restoration has no successful
acceptance path demonstrated by those tests.

## Proposed next steps for ExoMonad review

1. Decide the intended contract explicitly: does reconciliation support proven
   restoration of changed executed declarations, or only future drift and
   child-digest propagation? If protected restoration is out of scope, document a
   concrete supported alternative for this run and keep #1194 incomplete.
2. Add the exact live-shape synthetic fixture: legacy subTL fields absent; snapshot
   leaf ID absent/original task; current manifest ID811/rewritten task; root/child
   FSM digests matching accepted snapshot; child all-merged and receipts complete;
   root publication-blocked. Preserve the historical phase and receipts.
3. Evaluate legacy semantic equivalence with schema/producer provenance. Apply
   narrow canonicalization or a versioned migration only when equivalence is
   proven; never drop unknown or materially changed ownership fields.
4. If protected restoration is supported, add a field-specific proof evaluator
   using validated accepted/dispatch-time evidence. Explain accepted/rejected
   evidence and which concrete input can resolve each blocker. Missing/conflicting
   evidence must stay blocked. Do not allow a generic force override or infer proof
   solely from PR merge or current plan.json.
5. Verify the restoration preserves PR45 merge, issue-close/changelog/push receipts,
   branches, invocation identities, completion and dependency/order history. Keep
   existing locks, expected-before hashes, journaling and idempotent replay.
6. Once baseline recovery succeeds, use a separate future-only revision for optional
   IDs #814/#812/#813/#815; do not carry the current completed-node edit forward.
7. Then test aggregate ownership adoption/review against fresh PR46 evidence.
   Publication recovery was not reached in this live test, so it is neither proven
   successful nor disproven by this rejection. No new PR or architecture leaf
   should be created to compensate for a missing binding.

Suggested new tests: legacy absent-versus-explicit defaults with provenance; proved
completed-declaration restoration with immutable receipts; conflicting/no proof
rejection; stale proof/input fingerprint; crash replay; zero effects during dry
run; ordinary revision still rejecting edits to completed nodes.

ExoMonad can accept or reject these proposed policies independently of the verified
control-flow findings. An alternative design is acceptable if it supplies a safe,
testable operational route for this recorded run.
