"""Startup reconciliation contracts for persisted TL slices."""

from __future__ import annotations

from dataclasses import replace
from pathlib import Path

import pytest

from tl_loop.loop.driver import TLLoopError
from tl_loop.loop.reconcile import (
    ExternalIntent,
    InternalTransition,
    Quiescent,
    derive_next_action,
    reconcile_merge_observation,
    reconcile_slice,
    reduce_observation,
)
from tl_loop.fsm.phase import TLPhase
from tl_loop.state.schema import (
    BudgetLedger,
    EventCursor,
    FSMState,
    HandoffEvidence,
    ObservationProvenance,
    RunState,
    ReviewPolicySource,
    SliceState,
    SliceStatus,
    Verdict,
)
from tl_loop.state.store import RunStore, _encode_slice
from tl_loop.tests.checkpoint_fixtures import create


def _slice(status: SliceStatus) -> SliceState:
    spawned = status in {
        SliceStatus.SPAWNED,
        SliceStatus.IN_REVIEW,
        SliceStatus.REPAIRING,
    }
    return SliceState(
        id="slice-a",
        status=status,
        paths=("src/a.py",),
        depends_on=(),
        base_ref="main",
        test_plan=("just test",),
        agent_type="codex",
        model="gpt-5",
        branch="task/slice-a",
        worktree=".worktrees/slice-a",
        pr_number=42 if status in {SliceStatus.IN_REVIEW, SliceStatus.REPAIRING} else None,
        reviewed_head=None,
        attempts=1,
        verdict=None,
        dispatch_intent_id="intent-a" if spawned else None,
        dispatch_agent_id="agent-a" if spawned else None,
        dispatch_authoritative_event_seq=7 if spawned else None,
    )


def _observation(**fields: object) -> dict[str, object]:
    observation: dict[str, object] = {
        "source": "forge-watcher",
        "observed_at": "2026-08-24T00:00:00Z",
    }
    observation.update(fields)
    return observation


@pytest.mark.parametrize("status", list(SliceStatus))
def test_reconciliation_is_defined_for_every_slice_status(status: SliceStatus) -> None:
    result = reconcile_slice(
        _slice(status),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "merged": status is SliceStatus.MERGED,
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert result.slice_id == "slice-a"
    expected_action = {
        SliceStatus.DISPATCHING: "await_authoritative_spawn_event",
        SliceStatus.DISPATCH_UNCONFIRMED: "await_authoritative_spawn_event",
        SliceStatus.DISPATCH_RETRY_SCHEDULED: "await_dispatch_retry_boundary",
        SliceStatus.SPAWNED: "await_review_event",
        SliceStatus.IN_REVIEW: "await_merge_event",
        SliceStatus.REPAIRING: "await_repair_event",
    }.get(status, "no_action")
    assert result.next_action == expected_action
    assert result.as_state()["next_action"] == result.next_action


def test_observation_reducer_rejects_edges_already_covered_by_snapshot() -> None:
    state = replace(
        _slice(SliceStatus.IN_REVIEW),
        reviewed_head="head-a",
        observation_provenance=ObservationProvenance(
            source="forge-watcher",
            observed_at="2026-08-24T00:00:00Z",
            ledger_run_seq=10,
            snapshot_high_watermark=10,
            source_epoch=4,
        ),
    )

    delayed = reduce_observation(
        state,
        _observation(head_sha="head-b", ledger_run_seq=10, source_epoch=4),
    )

    assert delayed.accepted is False
    assert delayed.reason == "dominated_sequence"
    assert delayed.changed is False
    assert delayed.state == state


def test_review_round_ceiling_is_slice_scoped_and_survives_head_change() -> None:
    exhausted = replace(
        _slice(SliceStatus.IN_REVIEW),
        reviewed_head="head-a",
        verdict=Verdict.NO_GO,
        review_rounds=2,
    )

    decision = derive_next_action(exhausted, reviewer_max_rounds=2)

    assert decision == InternalTransition("parked", "review_rounds_exhausted")

    next_head = replace(
        exhausted,
        verdict=None,
        handoff=HandoffEvidence(
            pr_number=42,
            head_sha="head-b",
            attempt=1,
            invocation_id="invocation-a",
            agent_id="agent-a",
            observed_at="2026-08-24T00:00:00Z",
        ),
    )
    reset_decision = derive_next_action(next_head, reviewer_max_rounds=2)

    assert isinstance(reset_decision, InternalTransition)
    assert reset_decision.name == "in_review"
    assert reset_decision.reason == "head_reset"
    assert next_head.review_rounds == 2


def test_parked_slice_does_not_starve_parallel_actionable_slice() -> None:
    parked = replace(_slice(SliceStatus.PARKED), id="slice-a")
    repairing = replace(_slice(SliceStatus.REPAIRING), id="slice-b")
    state = RunState(
        version=1,
        revision=0,
        run_id="parallel-review",
        fsm=FSMState(TLPhase.TLWaiting, ("slice-a", "slice-b")),
        slices={"slice-a": parked, "slice-b": repairing},
        budgets=BudgetLedger(0, 0),
        gates=(),
        events=EventCursor(0),
    )

    decision = derive_next_action(state, reviewer_max_rounds=2)

    assert isinstance(decision, ExternalIntent)
    assert decision.target_id == "slice-b"
    assert decision.operation == "repair"


def test_persisted_review_ceiling_wins_over_restart_override() -> None:
    exhausted = replace(
        _slice(SliceStatus.IN_REVIEW),
        reviewed_head="head-a",
        verdict=Verdict.NO_GO,
        review_rounds=2,
    )
    state = RunState(
        version=1,
        revision=0,
        run_id="durable-review-policy",
        fsm=FSMState(TLPhase.TLWaiting, ("slice-a",)),
        slices={"slice-a": exhausted},
        budgets=BudgetLedger(0, 0),
        gates=(),
        events=EventCursor(0),
        reviewer_max_rounds=3,
        reviewer_max_rounds_source=ReviewPolicySource.ENVIRONMENT,
    )

    decision = derive_next_action(state, reviewer_max_rounds=1)

    assert isinstance(decision, Quiescent)
    assert decision.reason == "await_handoff"


def test_observation_reducer_requires_snapshot_after_watcher_restart() -> None:
    state = replace(
        _slice(SliceStatus.IN_REVIEW),
        observation_provenance=ObservationProvenance(
            source="forge-watcher",
            observed_at="2026-08-24T00:00:00Z",
            ledger_run_seq=20,
            source_epoch=4,
        ),
    )

    edge = reduce_observation(
        state,
        _observation(head_sha="head-a", ledger_run_seq=1, source_epoch=5),
    )
    snapshot = reduce_observation(
        state,
        _observation(
            kind="snapshot",
            is_snapshot=True,
            head_sha="head-a",
            ledger_run_seq=1,
            snapshot_high_watermark=1,
            snapshot_id="snapshot-5-1",
            source_epoch=5,
        ),
    )

    assert edge.accepted is False
    assert edge.reason == "baseline_required"
    assert snapshot.accepted is True
    assert snapshot.state.observation_provenance == snapshot.provenance
    assert snapshot.provenance.source_epoch == 5


def test_observation_reducer_retains_newer_facts_for_stale_head_without_switching_head() -> None:
    state = replace(
        _slice(SliceStatus.IN_REVIEW),
        reviewed_head="head-a",
        ci_state={"head-a": "success"},
        observation_provenance=ObservationProvenance(
            source="forge-watcher",
            observed_at="2026-08-24T00:00:00Z",
            ledger_run_seq=1,
            source_epoch=1,
        ),
    )

    reduced = reduce_observation(
        state,
        _observation(
            head_sha="head-b",
            ci_status="failure",
            review_findings=[{"code": "needs-repair"}],
            pr_number=42,
            ledger_run_seq=2,
            source_epoch=1,
        ),
    )

    assert reduced.accepted is True
    assert reduced.changed is True
    assert reduced.state.reviewed_head == "head-a"
    assert reduced.state.ci_state == {"head-a": "success", "head-b": "failure"}
    assert reduced.state.review_findings["head-b"] == ({"code": "needs-repair"},)


def test_observation_reducer_rejects_pr_identity_conflict() -> None:
    state = _slice(SliceStatus.IN_REVIEW)

    reduced = reduce_observation(
        state,
        _observation(head_sha="head-a", pr_number=99, ledger_run_seq=1),
    )

    assert reduced.accepted is False
    assert reduced.reason == "identity_conflict"
    assert reduced.state == state


def test_observation_reducer_is_idempotent_for_duplicate_fact() -> None:
    state = replace(
        _slice(SliceStatus.IN_REVIEW),
        pr_number=42,
        reviewed_head="head-a",
        ci_state={"head-a": "success"},
        observation_provenance=ObservationProvenance(
            source="forge-watcher",
            observed_at="2026-08-24T00:00:00Z",
            ledger_run_seq=1,
            source_epoch=1,
        ),
    )

    reduced = reduce_observation(
        state,
        _observation(
            head_sha="head-a",
            ci_status="success",
            pr_number=42,
            ledger_run_seq=1,
            source_epoch=1,
        ),
    )

    assert reduced.accepted is False
    assert reduced.reason == "dominated_sequence"
    assert reduced.changed is False
    assert reduced.state == state


def test_reconciliation_adopts_authoritative_review_and_ci_evidence() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "merged": False,
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert result.authoritative_evidence == (
        "dispatch_owner",
        "runtime_owner",
        "published_pr",
        "published_head",
        "review_state",
        "ci_state",
        "pr_state_unknown",
    )
    assert result.missing_evidence == ()
    assert result.next_action == "await_merge_event"


def test_closed_unmerged_pr_is_terminal_reconciliation_evidence() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "pr_number": 42,
            "head_sha": "head-a",
            "review_state": "changes_requested",
            "ci_status": "failure",
            "pr_state": "closed",
            "merged": False,
            "head_reachable": True,
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert result.next_action == "park_closed_unmerged_pr"
    assert "pr_state" in result.authoritative_evidence


def test_open_unmerged_pr_still_waits_for_merge() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "pr_state": "open",
            "merged": False,
            "head_reachable": True,
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert result.next_action == "await_merge_event"


def test_missing_pr_head_is_a_typed_terminal_reconciliation_observation() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "pr_state": "open",
            "merged": False,
            "head_reachable": False,
            "evidence_error": "pr_head_unreachable: object missing",
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert result.next_action == "park_unreachable_pr_head"
    assert "pr_head_unreachable" in result.authoritative_evidence


def test_unresolved_publication_ownership_requires_named_park_action() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "pr_state": "open",
            "merged": False,
            "publication_ownership_verified": False,
            "publication_ownership_error": "invocation succession is missing",
        },
    )

    assert result.next_action == "park_publication_ownership_unresolved"
    assert result.conflicts == (
        "publication ownership is unresolved: invocation succession is missing",
    )


def test_missing_publication_ownership_fields_fail_closed_with_reason() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "pr_state": "open",
            "merged": False,
        },
    )

    assert result.next_action == "park_publication_ownership_unresolved"
    assert result.conflicts == (
        (
            "publication ownership is unresolved: watcher_pr_state omitted "
            "publication_ownership_verified"
        ),
    )


def test_reconciliation_quarantines_conflicting_owner_and_head() -> None:
    slice_state = _slice(SliceStatus.IN_REVIEW)
    slice_state = slice_state.__class__(
        **{
            **slice_state.__dict__,
            "reviewed_head": "old-head",
        }
    )
    result = reconcile_slice(
        slice_state,
        authoritative_owner_id="different-agent",
        watcher={
            "found": True,
            "head_sha": "new-head",
            "review_state": "approved",
            "ci_status": "success",
            "merged": False,
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert result.conflicts == (
        "authoritative owner disagrees with persisted dispatch owner",
        "authoritative head disagrees with review evidence",
    )
    assert result.next_action == "open_integrity_gate"


def test_verified_owned_head_advance_is_not_a_review_conflict() -> None:
    slice_state = replace(_slice(SliceStatus.IN_REVIEW), reviewed_head="old-head")
    watcher = {
        "found": True,
        "pr_number": 42,
        "head_sha": "new-head",
        "head_branch": "task/slice-a",
        "base_branch": "main",
        "review_state": "pending_review",
        "ci_status": "success",
        "merged": False,
        "publication_ownership_verified": True,
        "publication_ownership_error": "",
        "publication": {
            "invocation_id": "inv-a",
            "slice_id": "slice-a",
            "author_agent": "agent-a",
            "succession_invocation_ids": [],
        },
    }

    result = reconcile_slice(
        slice_state,
        authoritative_owner_id="agent-a",
        watcher=watcher,
    )

    assert result.conflicts == ()
    assert result.next_action == "await_merge_event"
    # An approval recorded for the previous head never authorizes the new head.
    assert reconcile_merge_observation(slice_state, watcher).reconciliation is None


def test_reconciliation_waits_without_authoritative_evidence() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.IN_REVIEW),
        authoritative_owner_id=None,
        watcher=None,
    )

    assert result.missing_evidence == ("runtime_owner", "published_pr")
    assert result.conflicts == ()
    assert result.next_action == "await_authoritative_evidence"


def test_reconciliation_recovers_missing_pr_number_from_watcher_evidence() -> None:
    """A slice whose pr_number was never persisted (crash between pr.filed
    being acknowledged and identity association) still reconciles when the
    caller recovered PR identity via a slice_id-scoped watcher lookup."""
    slice_state = _slice(SliceStatus.SPAWNED)
    assert slice_state.pr_number is None

    result = reconcile_slice(
        slice_state,
        authoritative_owner_id="agent-a",
        watcher={
            "found": True,
            "pr_number": 99,
            "head_sha": "head-a",
            "review_state": "approved",
            "ci_status": "success",
            "merged": False,
            "publication_ownership_verified": True,
            "publication_ownership_error": "",
        },
    )

    assert "pr_number" not in result.missing_evidence
    assert "published_pr" in result.authoritative_evidence
    assert result.next_action == "await_review_event"


def test_reconciliation_still_reports_missing_pr_number_without_recovered_evidence() -> None:
    result = reconcile_slice(
        _slice(SliceStatus.SPAWNED),
        authoritative_owner_id="agent-a",
        watcher=None,
    )

    assert result.missing_evidence == ("pr_number",)
    assert result.next_action == "await_authoritative_evidence"


def test_reconciliation_evidence_round_trips_through_checkpoint(tmp_path: Path) -> None:
    create(
        "reconcile",
        {"slices": {"slice-a": _encode_slice("slice-a", _slice(SliceStatus.SPAWNED))}},
        root_dir=tmp_path,
    )
    store = RunStore("reconcile", tmp_path)
    state = store.load()
    evidence = reconcile_slice(
        state.slices["slice-a"],
        authoritative_owner_id="agent-a",
        watcher=None,
    ).as_state()
    store.checkpoint(
        state.fsm,
        {
            **state.slices,
            "slice-a": replace(state.slices["slice-a"], reconciliation=evidence),
        },
        state.budgets,
        state.events.last_consumed_offset,
    )

    assert store.load().slices["slice-a"].reconciliation == evidence


def test_merge_ready_snapshot_queues_merge_once_for_matching_handoff() -> None:
    head = "head-a"
    state = replace(
        _slice(SliceStatus.IN_REVIEW),
        reviewed_head=head,
        verdict=Verdict.GO,
        reviewer_attempt={head: 1},
        handoff=HandoffEvidence(42, head, 1, "inv-1", "agent-a", "2026-08-24T00:00:00Z"),
    )
    watcher = {
        "found": True,
        "head_sha": head,
        "review_state": "approved",
        "ci_status": "success",
        "pr_state": "open",
        "merged": False,
        "publication_ownership_verified": True,
        "publication_ownership_error": "",
    }

    result = reconcile_slice(state, authoritative_owner_id="agent-a", watcher=watcher)
    reconciled = reconcile_merge_observation(state, watcher)

    assert result.next_action == "queue_merge"
    assert reconciled.reconciliation is not None
    assert reconciled.reconciliation["next_action"] == "queue_merge"
    assert reconcile_merge_observation(reconciled, watcher) is reconciled


def test_merged_snapshot_is_adopted_without_waiting_for_edge() -> None:
    state = replace(_slice(SliceStatus.IN_REVIEW), reviewed_head="head-a")
    watcher = {
        "found": True,
        "head_sha": "head-a",
        "merged": True,
        "pr_number": 42,
        "pr_state": "open",
    }

    reconciled = reconcile_merge_observation(state, watcher)

    assert reconciled.status is SliceStatus.MERGED
    assert reconciled.reconciliation is not None
    assert reconciled.reconciliation["next_action"] == "adopt_merged"


def test_merged_snapshot_refuses_missing_observed_pr_number() -> None:
    state = replace(_slice(SliceStatus.IN_REVIEW), reviewed_head="head-a")

    with pytest.raises(TLLoopError, match="merged watcher observation requires a PR number"):
        reconcile_merge_observation(
            state,
            _observation(
                found=True,
                head_sha="head-a",
                merged=True,
                pr_number=None,
                pr_state="open",
            ),
        )
