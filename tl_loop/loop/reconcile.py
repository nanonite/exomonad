"""Deterministic reconstruction of persisted TL slice lifecycle evidence."""

from __future__ import annotations

import hashlib
from collections.abc import Mapping
from dataclasses import dataclass, replace
from datetime import datetime
from types import MappingProxyType
from typing import cast

from tl_loop.fsm.post_merge import PostMergePhase
from tl_loop.loop.errors import TLLoopError
from tl_loop.loop.observation import WatcherObservation
from tl_loop.ordered import IntegrationLifecycle
from tl_loop.state.repository_identity import repository_api_coordinates
from tl_loop.state.review_validation import review_validation_is_fresh
from tl_loop.state.schema import (
    CI_STATUS_VALUES,
    ActionKind,
    ActionPhase,
    GateStatus,
    ObservationProvenance,
    PublicationBinding,
    RunState,
    SliceState,
    SliceStatus,
    Verdict,
)
from tl_loop.state.serialization import dumps as dumps_json
from tl_loop.state.slice_transition import (
    HeadEvidenceObserved,
    MergeCompleted,
    slice_transition,
)

REPEATED_ACTION_GATE_PREFIX = "tl-repeated-action-"
REPOSITORY_IDENTITY_GATE_NAME = "tl-repository-identity"


@dataclass(frozen=True)
class ReconciliationResult:
    """Durable decision made from authoritative runtime observations."""

    slice_id: str
    confirmed_stage: str
    authoritative_evidence: tuple[str, ...]
    missing_evidence: tuple[str, ...]
    conflicts: tuple[str, ...]
    next_action: str

    def as_state(self) -> dict[str, object]:
        return {
            "confirmed_stage": self.confirmed_stage,
            "authoritative_evidence": list(self.authoritative_evidence),
            "missing_evidence": list(self.missing_evidence),
            "conflicts": list(self.conflicts),
            "next_action": self.next_action,
        }


@dataclass(frozen=True)
class PublicationRejection:
    """Safe identity fields explaining why watcher provenance was refused."""

    reason_code: str
    expected: tuple[tuple[str, object], ...]
    observed: tuple[tuple[str, object], ...]


@dataclass(frozen=True)
class PublicationValidation:
    """Structured result for accepting or refusing a watcher publication."""

    binding: PublicationBinding | None
    rejection: PublicationRejection | None


@dataclass(frozen=True)
class _PublicationCoordinates:
    pr_number: int
    head_branch: str
    base_branch: str


def reconcile_merge_observation(
    state: SliceState,
    watcher: WatcherObservation | Mapping[str, object],
) -> SliceState:
    """Fold one authoritative PR snapshot into merge readiness evidence.

    A snapshot is sufficient to queue a merge only when the persisted review,
    CI, publication, and owner handoff all refer to the same head.  The fold
    is deliberately idempotent: unchanged snapshots return the same state.
    """
    observation = _as_watcher_observation(watcher)
    assert observation is not None
    head_sha = observation.head_sha
    if not isinstance(head_sha, str) or not head_sha:
        return state
    if observation.merged is True:
        if observation.pr_number is None:
            raise TLLoopError(
                f"merged watcher observation requires a PR number for slice {state.id!r}"
            )
        reconciliation = {
            "confirmed_stage": "merge",
            "authoritative_evidence": ["published_pr", "pr_state", "merged"],
            "missing_evidence": [],
            "conflicts": [],
            "next_action": "adopt_merged",
        }
        if state.status is SliceStatus.MERGED and state.reconciliation == reconciliation:
            return state
        transitioned = slice_transition(state, MergeCompleted(observation.pr_number))
        return replace(transitioned, reconciliation=reconciliation)
    if state.status is not SliceStatus.IN_REVIEW:
        return state
    if state.reviewed_head != head_sha:
        return state
    if state.handoff is None or state.handoff.head_sha != head_sha:
        return state
    if state.verdict not in {Verdict.GO, Verdict.GO_WITH_NITS}:
        return state
    ci_status = observation.ci_status or state.ci_state.get(head_sha, "unknown")
    if ci_status not in {"success", "neutral"}:
        return state
    if observation.pr_state == "closed":
        return state
    reconciliation = {
        "confirmed_stage": "merge",
        "authoritative_evidence": [
            "published_pr",
            "review_verdict",
            "ci_status",
            "handoff",
        ],
        "missing_evidence": [],
        "conflicts": [],
        "next_action": "queue_merge",
    }
    if state.reconciliation == reconciliation:
        return state
    return replace(state, reconciliation=reconciliation)


def _watcher_observation(snapshot: object) -> WatcherObservation | None:
    if snapshot is None or isinstance(snapshot, WatcherObservation):
        return snapshot
    if isinstance(snapshot, Mapping):
        return WatcherObservation.from_response(snapshot)
    return None


def _publication_record_text(record: object | None, key: str) -> str | None:
    if record is None:
        return None
    value = getattr(record, key, None)
    return value if isinstance(value, str) and value else None


def _publication_record_succession(record: object | None) -> tuple[str, ...]:
    if record is None:
        return ()
    if isinstance(record, Mapping):
        value = record.get("succession_invocation_ids")
    else:
        value = getattr(record, "succession_invocation_ids", None)
    if isinstance(value, (list, tuple)):
        return tuple(item for item in value if isinstance(item, str) and item)
    return ()


def _recorded_recovery_invocation(current: SliceState) -> str | None:
    if current.recovery is None:
        return None
    value = current.recovery.evidence.get("invocation_id")
    return value if isinstance(value, str) and value else None


def watcher_presents_publication(snapshot: object) -> bool:
    """Whether a watcher snapshot carries any publication provenance at all.

    A present-but-malformed value still counts as present so it is refused
    rather than treated as a genuinely absent record.
    """
    observation = _watcher_observation(snapshot)
    if observation is None:
        return False
    return observation.publication is not None or observation.publication_present


def validate_publication_from_watcher(
    current: SliceState,
    snapshot: object,
    head_sha: str | None,
    owner_id: str | None,
) -> PublicationValidation:
    """Validate watcher provenance and retain a stable reason for refusals.

    A publication binds only when the watcher ownership is verified, the
    PR/branch/base agree, and the record's durable invocation provenance matches
    the current dispatch or an explicitly recorded recovery succession. The
    observed head may be the registered head or an owned descendant: the Rust
    watcher proves ancestry and registers the advanced head before it reports
    ownership verified. Missing provenance is refused and never inferred from
    the current dispatch.
    """
    observation = _watcher_observation(snapshot)
    rejection = _publication_presence_rejection(current, observation, head_sha, owner_id)
    if rejection is not None:
        return PublicationValidation(None, rejection)
    assert observation is not None
    coordinates = _validate_publication_coordinates(current, observation, head_sha, owner_id)
    if isinstance(coordinates, PublicationRejection):
        return PublicationValidation(None, coordinates)
    rejection = _validate_publication_lineage(current, observation, owner_id, head_sha)
    if rejection is not None:
        return PublicationValidation(None, rejection)
    return _accepted_publication_validation(current, observation, coordinates, head_sha)


def _publication_presence_rejection(
    current: SliceState,
    observation: WatcherObservation | None,
    head_sha: str | None,
    owner_id: str | None,
) -> PublicationRejection | None:
    if observation is None:
        return _publication_rejection("watcher_unavailable", current, None, head_sha, owner_id)
    if observation.found is False:
        return _publication_rejection("pr_not_found", current, observation, head_sha, owner_id)
    if observation.evidence_error:
        reason = (
            "head_unreachable" if observation.head_reachable is False else "watcher_evidence_error"
        )
        return _publication_rejection(reason, current, observation, head_sha, owner_id)
    if observation.publication is None and not observation.publication_present:
        return _publication_rejection(
            "publication_missing", current, observation, head_sha, owner_id
        )
    if observation.publication is None:
        return _publication_rejection(
            "publication_record_malformed", current, observation, head_sha, owner_id
        )
    if observation.ownership_status()[0] is not True:
        return _publication_rejection(
            "ownership_unverified", current, observation, head_sha, owner_id
        )
    return None


def _accepted_publication_validation(
    current: SliceState,
    observation: WatcherObservation,
    coordinates: _PublicationCoordinates,
    head_sha: str | None,
) -> PublicationValidation:
    record_invocation_id = cast(
        str, _publication_record_text(observation.publication, "invocation_id")
    )
    existing = current.publication
    return PublicationValidation(
        binding=PublicationBinding(
            pr_number=coordinates.pr_number,
            head_sha=cast(str, head_sha),
            head_branch=coordinates.head_branch,
            base_branch=coordinates.base_branch,
            attempt=existing.attempt if existing is not None else max(current.attempts, 1),
            invocation_id=record_invocation_id,
        ),
        rejection=None,
    )


def _validate_publication_coordinates(
    current: SliceState,
    observation: WatcherObservation,
    head_sha: str | None,
    owner_id: str | None,
) -> _PublicationCoordinates | PublicationRejection:
    rejection = _required_coordinate_rejection(current, observation, head_sha, owner_id)
    if rejection is not None:
        return rejection
    pr_number = cast(int, observation.pr_number)
    head_branch = cast(str, observation.head_branch)
    base_branch = cast(str, observation.base_branch)
    rejection = _coordinate_mismatch_rejection(
        current, observation, head_sha, owner_id, pr_number, head_branch, base_branch
    )
    if rejection is not None:
        return rejection
    return _PublicationCoordinates(pr_number, head_branch, base_branch)


def _required_coordinate_rejection(
    current: SliceState,
    observation: WatcherObservation,
    head_sha: str | None,
    owner_id: str | None,
) -> PublicationRejection | None:
    if not head_sha or observation.head_sha != head_sha:
        return _publication_rejection(
            "head_sha_missing_or_mismatched", current, observation, head_sha, owner_id
        )
    if type(observation.pr_number) is not int or observation.pr_number <= 0:
        return _publication_rejection("pr_number_missing", current, observation, head_sha, owner_id)
    if not isinstance(observation.head_branch, str) or not observation.head_branch:
        return _publication_rejection(
            "head_branch_missing", current, observation, head_sha, owner_id
        )
    if not isinstance(observation.base_branch, str) or not observation.base_branch:
        return _publication_rejection(
            "base_branch_missing", current, observation, head_sha, owner_id
        )
    return None


def _coordinate_mismatch_rejection(
    current: SliceState,
    observation: WatcherObservation,
    head_sha: str | None,
    owner_id: str | None,
    pr_number: int,
    head_branch: str,
    base_branch: str,
) -> PublicationRejection | None:
    existing = current.publication
    if current.pr_number is not None and current.pr_number != pr_number:
        return _publication_rejection(
            "pr_number_mismatch", current, observation, head_sha, owner_id
        )
    # The head may advance on the owning agent's branch after an earlier
    # publication. Ownership verification (checked before coordinates) proves
    # the observed head is the exact registered head or an owned descendant, so
    # the durable binding advances with it. Identity, PR, and branch must still
    # match; review and merge remain exact-head bound.
    if existing is not None and (
        existing.pr_number != pr_number
        or existing.head_branch != head_branch
        or existing.base_branch != base_branch
    ):
        return _publication_rejection(
            "durable_publication_mismatch", current, observation, head_sha, owner_id
        )
    if current.branch and head_branch != current.branch:
        return _publication_rejection(
            "head_branch_mismatch", current, observation, head_sha, owner_id
        )
    if current.base_ref and base_branch != current.base_ref:
        return _publication_rejection(
            "base_branch_mismatch", current, observation, head_sha, owner_id
        )
    return None


def _validate_publication_lineage(
    current: SliceState,
    observation: WatcherObservation,
    owner_id: str | None,
    head_sha: str | None,
) -> PublicationRejection | None:
    rejection = _validate_publication_owner(current, observation, owner_id, head_sha)
    if rejection is not None:
        return rejection
    return _validate_publication_invocation(current, observation, owner_id, head_sha)


def _validate_publication_owner(
    current: SliceState,
    observation: WatcherObservation,
    owner_id: str | None,
    head_sha: str | None,
) -> PublicationRejection | None:
    record_slice_id = _publication_record_text(observation.publication, "slice_id")
    if record_slice_id != current.id:
        return _publication_rejection("slice_id_mismatch", current, observation, head_sha, owner_id)
    # For aggregate slices, dispatch_agent_id can identify the root's
    # integration action while owner_id identifies the subTL publication author.
    expected_owner = owner_id or current.dispatch_agent_id
    record_owner = _publication_record_text(observation.publication, "author_agent")
    if expected_owner is None:
        return _publication_rejection("owner_id_missing", current, observation, head_sha, owner_id)
    if record_owner != expected_owner:
        return _publication_rejection("owner_id_mismatch", current, observation, head_sha, owner_id)
    return None


def _validate_publication_invocation(
    current: SliceState,
    observation: WatcherObservation,
    owner_id: str | None,
    head_sha: str | None,
) -> PublicationRejection | None:
    record_invocation_id = _publication_record_text(observation.publication, "invocation_id")
    if not record_invocation_id:
        return _publication_rejection(
            "invocation_id_missing", current, observation, head_sha, owner_id
        )
    succession = _publication_record_succession(observation.publication)
    active_invocations = tuple(
        value
        for value in (current.dispatch_invocation_id, _recorded_recovery_invocation(current))
        if value is not None
    )
    if active_invocations and any(
        active == record_invocation_id or active in succession for active in active_invocations
    ):
        return None
    if (
        not active_invocations
        and current.publication is not None
        and current.publication.invocation_id == record_invocation_id
    ):
        return None
    return _publication_rejection(
        "invocation_lineage_mismatch", current, observation, head_sha, owner_id
    )


def _publication_rejection(
    reason_code: str,
    current: SliceState,
    observation: WatcherObservation | None,
    head_sha: str | None,
    owner_id: str | None,
) -> PublicationRejection:
    return PublicationRejection(
        reason_code,
        _expected_publication_fields(current, head_sha, owner_id),
        _observed_publication_fields(observation),
    )


def _expected_publication_fields(
    current: SliceState,
    head_sha: str | None,
    owner_id: str | None,
) -> tuple[tuple[str, object], ...]:
    return (
        ("pr_number", current.pr_number),
        ("head_sha", head_sha),
        ("head_branch", current.branch),
        ("base_branch", current.base_ref),
        ("head_reachable", True),
        ("slice_id", current.id),
        ("owner_id", owner_id or current.dispatch_agent_id),
        ("invocation_ids", _active_invocation_ids(current)),
    )


def _observed_publication_fields(
    observation: WatcherObservation | None,
) -> tuple[tuple[str, object], ...]:
    publication = observation.publication if observation is not None else None
    return (
        ("pr_number", observation.pr_number if observation is not None else None),
        ("head_sha", observation.head_sha if observation is not None else None),
        ("head_branch", observation.head_branch if observation is not None else None),
        ("base_branch", observation.base_branch if observation is not None else None),
        ("head_reachable", observation.head_reachable if observation is not None else None),
        (
            "evidence_error_present",
            bool(observation and observation.evidence_error),
        ),
        ("slice_id", _publication_record_text(publication, "slice_id")),
        ("owner_id", _publication_record_text(publication, "author_agent")),
        ("invocation_id", _publication_record_text(publication, "invocation_id")),
        ("succession_invocation_ids", _publication_record_succession(publication)),
    )


def _active_invocation_ids(current: SliceState) -> tuple[str, ...]:
    return tuple(
        value
        for value in (current.dispatch_invocation_id, _recorded_recovery_invocation(current))
        if value is not None
    )


def _rejected_publication(
    reason_code: str,
    current: SliceState,
    observation: WatcherObservation | None,
    head_sha: str | None,
    owner_id: str | None,
) -> PublicationValidation:
    return PublicationValidation(
        None,
        _publication_rejection(reason_code, current, observation, head_sha, owner_id),
    )


def publication_ownership_malformed(snapshot: object) -> bool:
    """Whether a watcher presents a record whose ownership response is malformed.

    Ownership fields omitted, non-boolean, or contradictory fail the complete
    ownership contract and are refused. An explicit ``False`` verdict is
    deliberately excluded: the reconciliation and heartbeat park paths handle
    that case.
    """
    observation = _watcher_observation(snapshot)
    if observation is None:
        return False
    if observation.publication is None and not observation.publication_present:
        return False
    if (
        observation.ownership_verified_present
        and observation.publication_ownership_verified is False
    ):
        return False
    return observation.ownership_status()[0] is not True


def publication_ownership_unresolved(snapshot: object) -> bool:
    """Whether a watcher presents publication evidence with unresolved ownership.

    Covers both an explicit unverified verdict and malformed ownership metadata
    on a present record. Merge paths that do not park must refuse both.
    """
    observation = _watcher_observation(snapshot)
    if observation is None:
        return False
    if observation.ownership_verified_present and observation.ownership_status()[0] is not True:
        return True
    return (
        observation.publication is not None or observation.publication_present
    ) and observation.ownership_status()[0] is not True


def publication_refused(
    current: SliceState,
    snapshot: object,
    head_sha: str | None,
    owner_id: str | None,
) -> bool:
    """Whether a watcher presents a record that fails ownership/provenance.

    A genuinely absent record is not a refusal (established compatibility
    behavior applies), and an explicitly unresolved ownership observation is
    not a refusal (its park path is preserved).
    """
    observation = _watcher_observation(snapshot)
    if observation is None:
        return False
    if observation.publication is None and not observation.publication_present:
        return False
    if observation.publication_ownership_verified is not True:
        return False
    validation = validate_publication_from_watcher(current, observation, head_sha, owner_id)
    return validation.rejection is not None


@dataclass(frozen=True)
class ObservationReduction:
    """Deterministic fold result for one watcher edge or snapshot."""

    state: SliceState
    provenance: ObservationProvenance
    changed: bool
    accepted: bool
    reason: str


@dataclass(frozen=True)
class InternalTransition:
    """A persisted lifecycle transition derived without issuing an effect."""

    transition: str
    reason: str
    target_id: str | None = None

    @property
    def name(self) -> str:
        return self.transition


@dataclass(frozen=True)
class ExternalIntent:
    """An effect request whose arguments come only from persisted state."""

    operation: str
    target_id: str
    arguments: Mapping[str, object]

    def __post_init__(self) -> None:
        object.__setattr__(self, "arguments", MappingProxyType(dict(self.arguments)))

    @property
    def kind(self) -> str:
        return self.operation

    @property
    def target(self) -> str:
        return self.target_id


@dataclass(frozen=True)
class Quiescent:
    """A deterministic wait reason; no effect is safe from current evidence."""

    reason: str


MergeDecision = InternalTransition | ExternalIntent | Quiescent


def action_key(decision: MergeDecision) -> str:
    """Return the stable identity of one derived action or transition.

    Shared by the convergence livelock detector and the run-level
    repeated-action gate so both name the same occurrence.
    """
    if isinstance(decision, ExternalIntent):
        payload: dict[str, object] = {
            "operation": decision.operation,
            "target": decision.target_id,
            "arguments": dict(decision.arguments),
        }
    elif isinstance(decision, InternalTransition):
        payload = {
            "transition": decision.transition,
            "reason": decision.reason,
            "target": decision.target_id,
        }
    else:
        payload = {"wait": decision.reason}
    return hashlib.sha256(
        dumps_json(payload, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()[:32]


def repeated_action_gate_name(decision: MergeDecision) -> str:
    """Return the run-level gate name for one repeated action."""
    return f"{REPEATED_ACTION_GATE_PREFIX}{action_key(decision)}"


def derive_next_action(
    persisted_state: SliceState | RunState,
    *,
    reviewer_max_rounds: int | None = None,
    review_freshness_window_secs: int | None = None,
    now: datetime | None = None,
) -> MergeDecision:
    """Derive one merge/review action from durable evidence only.

    The function deliberately accepts no watcher response or effect client.
    Repeated calls over the same checkpoint therefore produce the same result,
    independent of event arrival order.
    """
    if isinstance(persisted_state, RunState):
        identity_gate = next(
            (gate for gate in persisted_state.gates if gate.name == REPOSITORY_IDENTITY_GATE_NAME),
            None,
        )
        if identity_gate is not None and identity_gate.status is not GateStatus.APPROVED:
            return Quiescent("await_repository_identity_gate")
        return _apply_repeated_action_gate(
            persisted_state,
            _derive_run_action(
                persisted_state,
                reviewer_max_rounds=reviewer_max_rounds,
                review_freshness_window_secs=review_freshness_window_secs,
                now=now,
            ),
        )
    return _derive_slice_action(
        persisted_state,
        reviewer_max_rounds=reviewer_max_rounds,
        review_freshness_window_secs=review_freshness_window_secs,
        now=now,
    )


def _apply_repeated_action_gate(
    state: RunState,
    decision: MergeDecision,
) -> MergeDecision:
    """Hold a run-level action behind its repeated-action gate.

    A repeated action that could not be isolated to a parkable slice opens
    ``tl-repeated-action-<action-key>``. While that gate is pending or
    rejected the action is not re-proposed (no crash, no spin, and the
    operator's answer is preserved); an approved gate authorizes one retry.
    """
    if isinstance(decision, Quiescent):
        return decision
    gate_name = repeated_action_gate_name(decision)
    gate = next((candidate for candidate in state.gates if candidate.name == gate_name), None)
    if gate is None or gate.status is GateStatus.APPROVED:
        return decision
    if gate.status is GateStatus.REJECTED:
        return Quiescent("repeated_action_rejected")
    return Quiescent("await_repeated_action_gate")


def _derive_run_action(
    state: RunState,
    *,
    reviewer_max_rounds: int | None = None,
    review_freshness_window_secs: int | None = None,
    now: datetime | None = None,
) -> MergeDecision:
    active = tuple(
        current
        for _, current in sorted(state.slices.items())
        if current.status not in {SliceStatus.FAILED, SliceStatus.PARKED, SliceStatus.BLOCKED}
        and not (
            current.status is SliceStatus.MERGED
            and (current.post_merge is None or current.post_merge.phase is PostMergePhase.COMPLETE)
        )
    )
    effective_reviewer_max_rounds = (
        state.reviewer_max_rounds
        if state.reviewer_max_rounds_source is not None
        else reviewer_max_rounds
    )
    integration = state.integration
    if integration.candidates:
        return _derive_candidate_run_action(
            state,
            reviewer_max_rounds=effective_reviewer_max_rounds,
            review_freshness_window_secs=review_freshness_window_secs,
            now=now,
        )
    if integration.lifecycle is IntegrationLifecycle.MERGED:
        pending_post_merge = next(
            (
                current
                for current in state.slices.values()
                if current.status is SliceStatus.MERGED
                and (
                    current.post_merge is None
                    or current.post_merge.phase is not PostMergePhase.COMPLETE
                )
            ),
            None,
        )
        if pending_post_merge is not None:
            return _post_merge_recovery_intent(pending_post_merge)
        return InternalTransition("terminal", "aggregate_merged")
    if integration.lifecycle in {IntegrationLifecycle.FAILED, IntegrationLifecycle.PARKED}:
        return Quiescent(f"aggregate_{integration.lifecycle.value.lower()}")
    if integration.lifecycle is IntegrationLifecycle.INTEGRATION_CONFLICT:
        return ExternalIntent(
            "repair_aggregate",
            integration.integration_owner_id or state.run_id,
            {"reason": "integration_conflict"},
        )
    if integration.lifecycle is IntegrationLifecycle.NEEDS_BASE_REVALIDATION:
        return ExternalIntent(
            "revalidate_base",
            integration.integration_owner_id or state.run_id,
            {"base_sha": integration.validated_base_sha},
        )
    if integration.lifecycle is IntegrationLifecycle.REPAIRING_AGGREGATE:
        return ExternalIntent(
            "repair_aggregate",
            integration.integration_owner_id or state.run_id,
            {"reason": "aggregate_repair"},
        )
    if integration.lifecycle is IntegrationLifecycle.INTEGRATION_VALIDATED:
        if not _aggregate_merge_gates_ready(integration):
            return Quiescent("await_integration_evidence")
        return ExternalIntent(
            "merge_aggregate",
            integration.integration_owner_id or state.run_id,
            {"pr_number": integration.aggregate_pr_number, "head_sha": integration.head_sha},
        )
    if integration.lifecycle is IntegrationLifecycle.READY_FOR_INTEGRATION:
        return ExternalIntent(
            "validate_integration",
            integration.integration_owner_id or state.run_id,
            {"head_sha": integration.head_sha},
        )
    if integration.lifecycle is IntegrationLifecycle.AGGREGATE_PR_OPEN:
        return Quiescent("await_aggregate_completion_evidence")
    if integration.lifecycle is IntegrationLifecycle.CODE_REVIEWED:
        return Quiescent("await_aggregate_completion_evidence")
    if integration.lifecycle is IntegrationLifecycle.MERGING:
        pending_post_merge = next(
            (
                current
                for current in state.slices.values()
                if current.status is SliceStatus.MERGED
                and (
                    current.post_merge is None
                    or current.post_merge.phase is not PostMergePhase.COMPLETE
                )
            ),
            None,
        )
        if pending_post_merge is not None:
            return _post_merge_recovery_intent(pending_post_merge)
        return Quiescent("await_merge_recovery")
    if integration.lifecycle is IntegrationLifecycle.CHILDREN_MERGED:
        return ExternalIntent(
            "publish_aggregate",
            integration.integration_owner_id or state.run_id,
            {"patch_digest": integration.aggregate_patch_digest},
        )
    if active:
        first_wait: Quiescent | None = None
        for current in active:
            repository_identity = (
                _review_api_coordinates(state.repository_identity.remote_url, current)
                if state.repository_identity is not None
                else None
            )
            decision = _derive_slice_action(
                current,
                repository_identity=repository_identity,
                reviewer_max_rounds=effective_reviewer_max_rounds,
                review_freshness_window_secs=review_freshness_window_secs,
                now=now,
            )
            if (
                isinstance(decision, InternalTransition)
                and decision.transition == "revalidate_review"
                and decision.target_id is None
            ):
                decision = replace(decision, target_id=current.id)
            if not isinstance(decision, Quiescent):
                return decision
            if first_wait is None:
                first_wait = decision
        return first_wait or Quiescent("no_active_slices")
    return Quiescent("no_active_slices")


def _derive_candidate_run_action(
    state: RunState,
    *,
    reviewer_max_rounds: int | None,
    review_freshness_window_secs: int | None,
    now: datetime | None,
) -> MergeDecision:
    """Derive one aggregate action in stable persisted stage order."""
    del reviewer_max_rounds, review_freshness_window_secs, now
    if any(
        gate.name in {"tl-integration-revalidation", "tl-integration-conflict"}
        and gate.status is GateStatus.PENDING
        for gate in state.gates
    ):
        return Quiescent("await_integration_gate")
    candidate_ids = _candidate_ids_in_order(state)
    if not candidate_ids:
        return Quiescent("no_active_candidates")
    for candidate_id in candidate_ids:
        candidate = state.integration.candidates[candidate_id]
        lifecycle = candidate.lifecycle
        current = state.slices.get(candidate_id)
        if lifecycle is IntegrationLifecycle.AGGREGATE_PR_OPEN:
            return Quiescent("await_aggregate_completion_evidence")
        if lifecycle is IntegrationLifecycle.CODE_REVIEWED:
            return Quiescent("await_aggregate_completion_evidence")
        if lifecycle is IntegrationLifecycle.READY_FOR_INTEGRATION:
            return ExternalIntent(
                "validate_integration",
                candidate.integration_owner_id or candidate_id,
                {"head_sha": candidate.head_sha},
            )
        if lifecycle is IntegrationLifecycle.INTEGRATION_VALIDATED:
            if not _aggregate_merge_gates_ready(candidate):
                return Quiescent("await_integration_evidence")
            return ExternalIntent(
                "merge_aggregate",
                candidate.integration_owner_id or candidate_id,
                {"pr_number": candidate.aggregate_pr_number, "head_sha": candidate.head_sha},
            )
        if lifecycle in {
            IntegrationLifecycle.NEEDS_BASE_REVALIDATION,
            IntegrationLifecycle.REPAIRING_AGGREGATE,
            IntegrationLifecycle.INTEGRATION_CONFLICT,
        }:
            operation = (
                "revalidate_base"
                if lifecycle is IntegrationLifecycle.NEEDS_BASE_REVALIDATION
                else "repair_aggregate"
            )
            return ExternalIntent(
                operation,
                candidate.integration_owner_id or candidate_id,
                {"base_sha": candidate.validated_base_sha}
                if operation == "revalidate_base"
                else {"reason": "aggregate_repair"},
            )
        if lifecycle is IntegrationLifecycle.MERGING:
            if (
                current is not None
                and current.status is SliceStatus.MERGED
                and (
                    current.post_merge is None
                    or current.post_merge.phase is not PostMergePhase.COMPLETE
                )
            ):
                return _post_merge_recovery_intent(current)
            return Quiescent("await_merge_recovery")
        if lifecycle is IntegrationLifecycle.MERGED:
            if (
                current is not None
                and current.status is SliceStatus.MERGED
                and (
                    current.post_merge is None
                    or current.post_merge.phase is not PostMergePhase.COMPLETE
                )
            ):
                return _post_merge_recovery_intent(current)
            continue
        if lifecycle in {IntegrationLifecycle.FAILED, IntegrationLifecycle.PARKED}:
            return Quiescent(f"aggregate_{lifecycle.value.lower()}")
        if lifecycle is IntegrationLifecycle.CHILDREN_MERGED:
            return ExternalIntent(
                "publish_aggregate",
                candidate.integration_owner_id or candidate_id,
                {"patch_digest": candidate.aggregate_patch_digest},
            )
        return Quiescent("await_aggregate_progress")
    return InternalTransition("terminal", "aggregate_merged")


def _post_merge_recovery_intent(current: SliceState) -> ExternalIntent:
    """Give each persisted post-merge evidence boundary a distinct action key.

    Checkpoints do not always advance the run-level state version. Including a
    digest of the post-merge state lets convergence proceed after real durable
    progress while keeping an unchanged, repeatedly proposed action detectable.
    """
    post_merge = current.post_merge
    phase = post_merge.phase.value if post_merge is not None else "missing"
    evidence = post_merge.evidence if post_merge is not None else {}
    encoded = dumps_json(dict(evidence), sort_keys=True, separators=(",", ":"))
    evidence_digest = hashlib.sha256(encoded.encode("utf-8")).hexdigest()
    return ExternalIntent(
        "post_merge_recovery",
        current.id,
        {"post_merge_phase": phase, "post_merge_evidence_sha256": evidence_digest},
    )


def _candidate_ids_in_order(state: RunState) -> tuple[str, ...]:
    """Order candidate IDs by persisted stage order, then stable ID."""
    ordered = [
        candidate_id
        for stage in state.ordered_stages
        for candidate_id in sorted(stage.sub_tls)
        if candidate_id in state.integration.candidates
    ]
    remaining = sorted(set(state.integration.candidates) - set(ordered))
    return (*ordered, *remaining)


def _derive_slice_action(
    state: SliceState,
    *,
    repository_identity: Mapping[str, object] | None = None,
    reviewer_max_rounds: int | None = None,
    review_freshness_window_secs: int | None = None,
    now: datetime | None = None,
) -> MergeDecision:
    current_head = _persisted_head(state)
    if (
        reviewer_max_rounds is not None
        and state.review_rounds >= reviewer_max_rounds
        and state.verdict is Verdict.NO_GO
        and state.reviewed_head == current_head
        and not _is_aggregate_review(state)
        and state.status
        not in {
            SliceStatus.MERGED,
            SliceStatus.FAILED,
            SliceStatus.PARKED,
            SliceStatus.BLOCKED,
            SliceStatus.SKIPPED,
        }
    ):
        return InternalTransition("parked", "review_rounds_exhausted")
    current_contract_digest = (
        state.review_contract.get("digest") if state.review_contract is not None else None
    )
    contract_changed = (
        state.action is not None
        and state.action.kind is ActionKind.REVIEWER_SPAWN
        and state.action.contract_digest is not None
        and current_contract_digest is not None
        and state.action.contract_digest != current_contract_digest
    )
    if state.status is SliceStatus.MERGED:
        if state.post_merge is None or state.post_merge.phase is not PostMergePhase.COMPLETE:
            return _post_merge_recovery_intent(state)
        return InternalTransition("terminal", "merged")
    if (
        state.verdict is not None
        and state.reviewed_head == current_head
        and not state.review_validation_required
        and review_freshness_window_secs is not None
        and (
            state.reviewer_agent_id is None
            or not review_validation_is_fresh(
                state.review_evidence,
                now=now,
                freshness_window_secs=review_freshness_window_secs,
                expected_pr_number=state.pr_number,
                expected_head_sha=current_head,
                expected_verdict=state.verdict,
                expected_reviewer_agent_id=state.reviewer_agent_id,
            )
        )
    ):
        return InternalTransition(
            "revalidate_review",
            "review_validation_expired",
            target_id=state.id,
        )
    if state.action is not None:
        if (
            state.action.kind
            in {
                ActionKind.REPAIR,
                ActionKind.REVIEWER_SPAWN,
            }
            and state.action.phase
            in {
                ActionPhase.INTENDED,
                ActionPhase.IN_FLIGHT,
                ActionPhase.UNKNOWN,
                ActionPhase.CONFIRMED,
                ActionPhase.RECONCILED,
            }
            and not contract_changed
        ):
            return Quiescent(f"await_{state.action.kind.value}_reconciliation")
        if state.action.kind is ActionKind.MERGE:
            if state.action.phase in {
                ActionPhase.INTENDED,
                ActionPhase.IN_FLIGHT,
                ActionPhase.UNKNOWN,
            }:
                return Quiescent("await_merge_recovery")
            if state.action.phase in {ActionPhase.CONFIRMED, ActionPhase.RECONCILED}:
                return Quiescent("await_merge_reconciliation")
    if state.status in {
        SliceStatus.DISPATCH_RETRY_SCHEDULED,
        SliceStatus.DISPATCH_FAILED,
        SliceStatus.FAILED,
        SliceStatus.PARKED,
        SliceStatus.BLOCKED,
        SliceStatus.SKIPPED,
    }:
        return Quiescent(f"closed_{state.status.value}")
    if state.review_validation_required:
        return Quiescent("await_review_revalidation")
    if state.status is SliceStatus.REPAIRING:
        return ExternalIntent("repair", state.id, {"head_sha": current_head})
    if _has_conflict(state):
        return InternalTransition("repairing", "conflict")
    if (
        state.reviewed_head is not None
        and current_head is not None
        and state.reviewed_head != current_head
    ):
        return InternalTransition("in_review", "head_reset")
    if state.pr_number is None or current_head is None:
        return Quiescent("await_publication")
    if (
        state.handoff is None
        or state.handoff.pr_number != state.pr_number
        or state.handoff.head_sha != current_head
    ):
        return Quiescent("await_handoff")
    if state.publication is not None and state.publication.pr_number != state.pr_number:
        return Quiescent("await_publication")
    snapshot_merge_ready = (
        isinstance(state.reconciliation, Mapping)
        and state.reconciliation.get("next_action") == "queue_merge"
    )
    if contract_changed or (
        state.reviewer_attempt.get(current_head, 0) == 0 and not snapshot_merge_ready
    ):
        arguments: dict[str, object] = {
            "pr_number": state.pr_number,
            "head_sha": current_head,
        }
        if state.review_contract is not None:
            digest = state.review_contract.get("digest")
            if isinstance(digest, str) and digest:
                arguments["review_contract_digest"] = digest
        if repository_identity is not None:
            arguments["repository_identity"] = dict(repository_identity)
        return ExternalIntent(
            "spawn_reviewer",
            state.id,
            arguments,
        )
    if state.verdict is None or state.reviewed_head != current_head:
        return Quiescent("await_review")
    if state.verdict is Verdict.NO_GO:
        return ExternalIntent("repair", state.id, {"head_sha": current_head})
    ci_status = state.ci_state.get(current_head, "unknown")
    if ci_status not in CI_STATUS_VALUES:
        return Quiescent("await_ci")
    if ci_status in {"unknown", "pending"}:
        return Quiescent("await_ci")
    if ci_status == "failure":
        return ExternalIntent("repair", state.id, {"head_sha": current_head})
    if state.verdict in {Verdict.GO, Verdict.GO_WITH_NITS} and ci_status in {
        "success",
        "neutral",
    }:
        return ExternalIntent(
            "merge",
            state.id,
            {"pr_number": state.pr_number, "head_sha": current_head},
        )
    return Quiescent("await_merge_gate")


def _review_api_coordinates(
    remote_url: str,
    state: SliceState,
) -> dict[str, object]:
    """Build transient reviewer API coordinates from the canonical URL."""
    owner, repo = repository_api_coordinates(remote_url)
    coordinates: dict[str, object] = {"owner": owner, "repo": repo}
    base_branch = state.publication.base_branch if state.publication is not None else state.base_ref
    if base_branch:
        coordinates["base_branch"] = base_branch
    return coordinates


def _persisted_head(state: SliceState) -> str | None:
    if state.publication is not None:
        return state.publication.head_sha
    if state.handoff is not None:
        return state.handoff.head_sha
    return state.reviewed_head


def _is_aggregate_review(state: SliceState) -> bool:
    """Keep aggregate integration's repair ceiling separate from leaf reviews."""
    return state.dispatch_agent_id is not None and (
        state.dispatch_last_boundary
        in {"aggregate_pr_open", "integration_conflict", "integration_gate"}
        or state.dispatch_agent_id.endswith(":integration")
    )


def _has_conflict(state: SliceState) -> bool:
    if state.dispatch_error is not None and "conflict" in state.dispatch_error.lower():
        return True
    reconciliation = state.reconciliation
    return isinstance(reconciliation, Mapping) and bool(reconciliation.get("conflicts"))


def _aggregate_merge_gates_ready(state: object) -> bool:
    required_text = (
        "head_sha",
        "aggregate_patch_digest",
        "patch_digest",
        "merge_tree_sha",
        "validated_base_sha",
        "integration_owner_id",
        "integration_owner_run_id",
        "integration_owner_branch",
        "integration_owner_worktree",
    )
    if any(not isinstance(getattr(state, name, None), str) for name in required_text):
        return False
    if not isinstance(getattr(state, "aggregate_pr_number", None), int):
        return False
    if getattr(state, "ci_status", "unknown") not in {"success", "neutral"}:
        return False
    return getattr(state, "stage_verification", "pending") == "passed"


def reduce_observation(
    slice_state: SliceState,
    observation: Mapping[str, object],
) -> ObservationReduction:
    """Fold one watcher observation without allowing delayed edges to regress state."""
    provenance = _observation_provenance(observation)
    current = slice_state.observation_provenance
    is_snapshot = observation.get("kind") == "snapshot" or observation.get("is_snapshot") is True
    reason = _ordering_reason(current, provenance, is_snapshot=is_snapshot)
    if reason != "accepted":
        return ObservationReduction(slice_state, provenance, False, False, reason)

    pr_number = observation.get("pr_number")
    if (
        pr_number is not None
        and pr_number != slice_state.pr_number
        and slice_state.pr_number is not None
    ):
        return ObservationReduction(slice_state, provenance, False, False, "identity_conflict")
    updated = _apply_head_evidence(slice_state, observation)
    updated = replace(updated, observation_provenance=provenance)
    return ObservationReduction(updated, provenance, updated != slice_state, True, "accepted")


def _observation_provenance(observation: Mapping[str, object]) -> ObservationProvenance:
    source = observation.get("source", "watcher")
    observed_at = observation.get("observed_at")
    if not isinstance(source, str) or not source:
        raise ValueError("observation source must be a non-empty string")
    if not isinstance(observed_at, str) or not observed_at:
        raise ValueError("observation observed_at must be a non-empty string")
    coverage = observation.get("coverage", ())
    if isinstance(coverage, list):
        coverage = tuple(coverage)
    if not isinstance(coverage, tuple):
        raise TypeError("observation coverage must be an array")
    return ObservationProvenance(
        source=source,
        observed_at=observed_at,
        event_seq=_optional_non_negative(observation.get("event_seq")),
        snapshot_id=_optional_text(observation.get("snapshot_id")),
        ledger_run_seq=_optional_non_negative(
            observation.get("ledger_run_seq", observation.get("run_seq"))
        ),
        snapshot_high_watermark=_optional_non_negative(observation.get("snapshot_high_watermark")),
        source_epoch=_non_negative(observation.get("source_epoch", 0), "source_epoch"),
        source_revision=_non_negative(observation.get("source_revision", 0), "source_revision"),
        coverage=cast(tuple[str, ...], coverage),
    )


def _ordering_reason(
    current: ObservationProvenance | None,
    incoming: ObservationProvenance,
    *,
    is_snapshot: bool,
) -> str:
    if current is None:
        return "accepted"
    if incoming.source_epoch < current.source_epoch:
        return "dominated_epoch"
    if incoming.source_epoch > current.source_epoch and not is_snapshot:
        return "baseline_required"
    if incoming.source_epoch == current.source_epoch:
        if (
            incoming.snapshot_high_watermark is not None
            and current.snapshot_high_watermark is not None
            and incoming.snapshot_high_watermark <= current.snapshot_high_watermark
        ):
            return "dominated_snapshot"
        if (
            incoming.ledger_run_seq is not None
            and current.ledger_run_seq is not None
            and incoming.ledger_run_seq <= current.ledger_run_seq
        ):
            return "dominated_sequence"
        if (
            current.snapshot_high_watermark is not None
            and incoming.ledger_run_seq is not None
            and incoming.ledger_run_seq <= current.snapshot_high_watermark
        ):
            return "dominated_sequence"
        if incoming.source_revision < current.source_revision:
            return "dominated_revision"
    return "accepted"


def _apply_head_evidence(slice_state: SliceState, observation: Mapping[str, object]) -> SliceState:
    head_sha = observation.get("head_sha")
    if not isinstance(head_sha, str) or not head_sha:
        return slice_state
    ci_status = observation.get("ci_status")
    findings = observation.get("review_findings")
    review_findings: tuple[dict[str, str], ...] = ()
    if isinstance(findings, list):
        review_findings = tuple(dict(item) for item in findings if isinstance(item, Mapping))
    current_head = slice_state.reviewed_head
    transitioned = slice_transition(
        slice_state,
        HeadEvidenceObserved(
            head_sha=head_sha,
            ci_status=ci_status if isinstance(ci_status, str) and ci_status else None,
            review_findings=review_findings,
            bind_reviewed_head=current_head is None or current_head == head_sha,
        ),
    )
    pr_number = observation.get("pr_number")
    return replace(
        transitioned,
        pr_number=pr_number if type(pr_number) is int else transitioned.pr_number,
    )


def _optional_non_negative(value: object) -> int | None:
    if value is None:
        return None
    return _non_negative(value, "observation sequence")


def _optional_text(value: object) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str) or not value:
        raise ValueError("observation text must be non-empty or null")
    return value


def _non_negative(value: object, name: str) -> int:
    if type(value) is not int or value < 0:
        raise ValueError(f"{name} must be a non-negative integer")
    return value


def reconcile_slice(
    slice_state: SliceState,
    *,
    authoritative_owner_id: str | None,
    watcher: WatcherObservation | Mapping[str, object] | None,
) -> ReconciliationResult:
    """Choose one safe next action without mutating lifecycle state."""
    evidence: list[str] = []
    missing: list[str] = []
    conflicts: list[str] = []
    watcher = _as_watcher_observation(watcher)

    if slice_state.status in {
        SliceStatus.DISPATCHING,
        SliceStatus.DISPATCH_UNCONFIRMED,
    }:
        if slice_state.dispatch_intent_id:
            evidence.append("dispatch_intent")
        else:
            missing.append("dispatch_intent")
        return _result(
            slice_state,
            "dispatch",
            evidence,
            missing,
            conflicts,
            "await_authoritative_spawn_event",
        )

    if slice_state.status is SliceStatus.DISPATCH_RETRY_SCHEDULED:
        # Resource creation never completed, so there is no intent, owner, or
        # publication to reconcile. The machine code and the scheduled instant
        # are the whole evidence for this boundary.
        if slice_state.dispatch_error_code:
            evidence.append("dispatch_error_code")
        else:
            missing.append("dispatch_error_code")
        if slice_state.dispatch_next_attempt_at is not None:
            evidence.append("dispatch_next_attempt_at")
        else:
            missing.append("dispatch_next_attempt_at")
        return _result(
            slice_state,
            "dispatch_retry",
            evidence,
            missing,
            conflicts,
            "await_dispatch_retry_boundary",
        )

    if slice_state.status is SliceStatus.MERGED:
        if (
            slice_state.post_merge is not None
            and slice_state.post_merge.phase is not PostMergePhase.COMPLETE
        ):
            return _result(slice_state, "post_merge", (), (), (), "post_merge_recovery")
        return _result(slice_state, "merged", (), (), (), "no_action")
    if slice_state.status not in {
        SliceStatus.SPAWNED,
        SliceStatus.IN_REVIEW,
        SliceStatus.REPAIRING,
    }:
        return _result(
            slice_state,
            slice_state.status.value,
            (),
            (),
            (),
            "no_action",
        )

    if slice_state.dispatch_agent_id:
        evidence.append("dispatch_owner")
    else:
        missing.append("dispatch_owner")
    if authoritative_owner_id is not None:
        if (
            slice_state.dispatch_agent_id
            and authoritative_owner_id != slice_state.dispatch_agent_id
        ):
            conflicts.append("authoritative owner disagrees with persisted dispatch owner")
        else:
            evidence.append("runtime_owner")
    else:
        missing.append("runtime_owner")

    if watcher is not None and watcher.found is True:
        # Evidence may have been recovered via slice_id lookup even when
        # slice_state.pr_number was never persisted (e.g. a crash between
        # pr.filed being acknowledged and identity association).
        evidence.append("published_pr")
        _append_watcher_evidence(slice_state, watcher, evidence, missing, conflicts)
    elif slice_state.pr_number is None:
        missing.append("pr_number")
    else:
        missing.append("published_pr")

    pr_state = _pr_state(watcher)
    ownership_verified, ownership_reason = _publication_ownership_status(watcher)
    ownership_unresolved = watcher is not None and not ownership_verified
    closed_unmerged = (
        watcher is not None
        and watcher.found is True
        and pr_state == "closed"
        # proto3 sends a boolean as its default, so a PR that was never
        # merged carries no `merged` key rather than a literal false.
        and watcher.merged is not True
    )
    head_unreachable = (
        watcher is not None and watcher.found is True and watcher.head_reachable is False
    )
    merge_observation = (
        reconcile_merge_observation(slice_state, watcher) if watcher is not None else None
    )
    if ownership_unresolved:
        conflicts.append(
            "publication ownership is unresolved"
            + (f": {ownership_reason}" if ownership_reason else "")
        )
        action = "park_publication_ownership_unresolved"
    elif closed_unmerged:
        action = "park_closed_unmerged_pr"
    elif head_unreachable:
        action = "park_unreachable_pr_head"
    elif conflicts:
        action = "open_integrity_gate"
    elif missing:
        action = "await_authoritative_evidence"
    elif watcher and watcher.merged is True:
        action = "adopt_merged_state"
    elif (
        slice_state.status is SliceStatus.IN_REVIEW
        and merge_observation is not None
        and merge_observation.reconciliation is not None
        and merge_observation.reconciliation.get("next_action") == "queue_merge"
    ):
        action = "queue_merge"
    elif slice_state.status is SliceStatus.SPAWNED:
        action = "await_review_event"
    elif slice_state.status is SliceStatus.REPAIRING:
        action = "await_repair_event"
    else:
        action = "await_merge_event"
    return _result(slice_state, "lifecycle", evidence, missing, conflicts, action)


def _append_watcher_evidence(
    slice_state: SliceState,
    watcher: WatcherObservation,
    evidence: list[str],
    missing: list[str],
    conflicts: list[str],
) -> None:
    head_sha = watcher.head_sha
    if isinstance(head_sha, str) and head_sha:
        evidence.append("published_head")
        # A present publication record is the host's proof that this head is
        # either the registered head or an owned descendant (the Rust watcher
        # verifies ancestry before it marks ownership verified and registers a
        # repair head). A head outside that record has no such proof and stays
        # a conflict. The merge path still requires reviewed_head == head_sha,
        # so a new head always needs a fresh review.
        publication = watcher.publication
        if (
            slice_state.reviewed_head
            and slice_state.reviewed_head != head_sha
            and not (
                publication is not None and publication.slice_id == slice_state.id
            )
        ):
            conflicts.append("authoritative head disagrees with review evidence")
    else:
        missing.append("published_head")
    review_state = watcher.review_state
    if isinstance(review_state, str) and review_state:
        evidence.append("review_state")
    else:
        missing.append("review_state")
    ci_status = watcher.ci_status
    if isinstance(ci_status, str) and ci_status:
        evidence.append("ci_state")
    else:
        missing.append("ci_state")
    pr_state = _pr_state(watcher)
    if pr_state == "unknown":
        evidence.append("pr_state_unknown")
    else:
        evidence.append("pr_state")
    if watcher.head_reachable is False:
        evidence.append("pr_head_unreachable")


def _pr_state(watcher: WatcherObservation | Mapping[str, object] | None) -> str:
    """Return an explicit compatibility state for older watcher payloads."""
    if watcher is None:
        return "unknown"
    observation = _as_watcher_observation(watcher)
    assert observation is not None
    value = observation.pr_state
    if isinstance(value, str) and value.lower() in {"open", "closed"}:
        return value.lower()
    return "unknown"


def _publication_ownership_status(
    watcher: WatcherObservation | Mapping[str, object] | None,
) -> tuple[bool, str | None]:
    """Decode the required ownership contract without proto3 ambiguity.

    The guest serializes default-valued fields deliberately.  Missing fields
    therefore identify an old or malformed responder and fail closed instead
    of being mistaken for an uninteresting observation.
    """
    if watcher is None:
        return True, None
    observation = _as_watcher_observation(watcher)
    assert observation is not None
    return observation.ownership_status()


def _as_watcher_observation(
    watcher: WatcherObservation | Mapping[str, object] | None,
) -> WatcherObservation | None:
    if watcher is None or isinstance(watcher, WatcherObservation):
        return watcher
    return WatcherObservation.from_response(watcher)


def _result(
    slice_state: SliceState,
    stage: str,
    evidence: tuple[str, ...] | list[str],
    missing: tuple[str, ...] | list[str],
    conflicts: tuple[str, ...] | list[str],
    action: str,
) -> ReconciliationResult:
    return ReconciliationResult(
        slice_id=slice_state.id,
        confirmed_stage=stage,
        authoritative_evidence=tuple(dict.fromkeys(evidence)),
        missing_evidence=tuple(dict.fromkeys(missing)),
        conflicts=tuple(dict.fromkeys(conflicts)),
        next_action=action,
    )
