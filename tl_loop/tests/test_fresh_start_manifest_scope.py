"""Fresh starts treat the shared ledger as a record, not as prior run input.

The ledger is workspace-wide and append-only.  A fresh ``--start`` must seed its
durable cursor at the current ledger tail, and every live/replayed
``agent.task_blocked`` event must be scoped to the accepted plan manifest, so an
unrelated slice from an older plan can neither gate the new run nor suppress its
first dispatch.
"""

from __future__ import annotations

import json
import queue as queue_module
import threading
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path

from tl_loop.client.effects import EffectClient
from tl_loop.client.readonly import ReadOnlyEffectClient
from tl_loop.client.transport import JsonObject
from tl_loop.events.envelope import EventEnvelope, project
from tl_loop.events.queue import LedgerQueue
from tl_loop.events.reader import LedgerReader, LedgerSnapshot, SequenceStatus
from tl_loop.loop.driver import (
    EventQueue,
    LoopCancelled,
    TLLoopConfig,
    WorkPlan,
    _blocking_quarantine_reason,
    _candidate_manifest,
    _run_loop,
    tl_run,
)
from tl_loop.loop.shadow import TLEventDecoder
from tl_loop.select.capability import CapabilityMap
from tl_loop.select.classify import Difficulty
from tl_loop.select.policy import load_policy
from tl_loop.state.schema import RepositoryIdentity, RunState
from tl_loop.state.store import RunStore
from tl_loop.tests.checkpoint_fixtures import create
from tl_loop.tests.replay import POLICY_ROOT, RecordingTransport

RUN_ID = "workspace-run"
REPOSITORY = RepositoryIdentity("https://forge.example.test/test/repository.git")

PLAN_DOCUMENT: dict[str, object] = {
    "leaves": [
        {
            "name": "fresh-leaf",
            "task": "implement the current plan slice",
            "chainlink_issue_id": None,
        }
    ]
}


@dataclass
class _CancelAfterSpawn(RecordingTransport):
    """Record effects and stop the loop once the first leaf dispatch is made."""

    cancel: threading.Event = field(default_factory=threading.Event)

    def call_tool(
        self,
        role: str,
        name: str,
        tool_name: str,
        arguments: JsonObject,
    ) -> JsonObject:
        result = super().call_tool(role, name, tool_name, arguments)
        if tool_name == "spawn_leaf":
            self.cancel.set()
        return result


def test_fresh_start_ignores_stale_task_blocked_and_dispatches(tmp_path: Path) -> None:
    segments = tmp_path / ".exo" / "ledger" / "segments"
    state_root = tmp_path / ".exo" / "tl-loop"
    _write_segment(segments, [_task_blocked_row(1, "stale-leaf")])
    ledger_before = _ledger_bytes(segments)

    source = _ledger_queue(segments, state_root)
    transport = _CancelAfterSpawn()
    config = _config(
        tmp_path,
        source,
        EffectClient(transport),
        session_mode="start",
        cancel_event=transport.cancel,
    )
    try:
        _run_tl_run_or_stop(
            {"run_id": RUN_ID, "plan": WorkPlan.from_mapping(PLAN_DOCUMENT)},
            config,
        )
    finally:
        source.close(timeout=2)

    state = RunStore(RUN_ID, state_root).load()
    assert not _task_blocked_owner_gates(state)
    assert _spawned_leaf_names(transport) == ["fresh-leaf"]
    assert _ledger_bytes(segments) == ledger_before


def test_live_stale_task_blocked_is_ignored_without_gating(tmp_path: Path) -> None:
    state_root = tmp_path / ".exo" / "tl-loop"
    store, plan = _existing_run(state_root)
    source = _CancelOnAcknowledge([_event(3, "stale-leaf")])

    config = TLLoopConfig(
        root_dir=state_root,
        run_id=RUN_ID,
        active=True,
        poll_interval=0.001,
    )
    _run_loop_or_stop(
        RUN_ID,
        plan,
        source,
        EffectClient(RecordingTransport()),
        config,
        store,
    )

    state = store.load()
    assert not _task_blocked_owner_gates(state)
    assert state.events.last_consumed_offset == 3
    assert source.acknowledged == [3]


def test_task_blocked_for_current_manifest_leaf_still_recovers(tmp_path: Path) -> None:
    state_root = tmp_path / ".exo" / "tl-loop"
    store, plan = _existing_run(state_root)
    source = _CancelOnAcknowledge([_event(4, "fresh-leaf")])

    config = TLLoopConfig(
        root_dir=state_root,
        run_id=RUN_ID,
        active=True,
        poll_interval=0.001,
    )
    _run_loop_or_stop(
        RUN_ID,
        plan,
        source,
        EffectClient(RecordingTransport()),
        config,
        store,
    )

    state = store.load()
    leaf = state.slices["fresh-leaf"]
    assert leaf.recovery is not None or _task_blocked_owner_gates(state)
    assert 4 in source.acknowledged or _task_blocked_owner_gates(state)


def test_quarantined_stale_task_blocked_does_not_hold_current_run(
    tmp_path: Path,
) -> None:
    """The startup quarantine re-check uses the same manifest scope."""
    state_root = tmp_path / ".exo" / "tl-loop"
    store, _plan = _existing_run(state_root)
    store.quarantine_event(_task_blocked_row(3, "stale-leaf"))

    assert _blocking_quarantine_reason(store.load(), store, {"fresh-leaf"}, RUN_ID) is None


def test_continue_replays_unconsumed_task_blocked_for_current_manifest(
    tmp_path: Path,
) -> None:
    state_root = tmp_path / ".exo" / "tl-loop"
    store, plan = _existing_run(state_root)
    segments = tmp_path / ".exo" / "ledger" / "segments"
    _write_segment(segments, [_task_blocked_row(5, "fresh-leaf")])
    source = _ledger_queue(segments, state_root)

    config = _config(
        tmp_path,
        source,
        ReadOnlyEffectClient(EffectClient(RecordingTransport())),
        session_mode="continue",
        active=False,
        keep_alive_on_waiting=False,
    )
    try:
        result = tl_run(
            {"run_id": RUN_ID, "plan": plan},
            config,
            {"tokens": 0, "wall_seconds": 0},
        )
    finally:
        source.close(timeout=2)

    state = store.load()
    assert result.diagnostics["received"] == 1
    assert _task_blocked_owner_gates(state) == ["task-blocked-owner:5"]


def test_fresh_start_with_owner_metadata_keeps_ledger_tail_cursor(
    tmp_path: Path,
) -> None:
    """Owner metadata must not discard the fresh-start ledger tail.

    ``run_tl_loop`` builds owner coordinates (parent branch, worktree, depth)
    for nested/sub-TL runs in a second state branch.  That branch must add to
    the fresh-start state, not replace it, or the durable cursor falls back to
    zero and the new run replays pre-start history.
    """
    segments = tmp_path / ".exo" / "ledger" / "segments"
    state_root = tmp_path / ".exo" / "tl-loop"
    # Seq 1 belongs to an older plan; seq 2 names the current manifest's own
    # leaf.  Neither is run input for a fresh start: only the seeded tail keeps
    # seq 2 from replaying and gating the new run.
    _write_segment(
        segments,
        [
            _task_blocked_row(1, "stale-leaf"),
            _task_blocked_row(2, "fresh-leaf"),
        ],
    )
    ledger_before = _ledger_bytes(segments)

    source = _ledger_queue(segments, state_root)
    transport = _CancelAfterSpawn()
    config = _config(
        tmp_path,
        source,
        EffectClient(transport),
        session_mode="start",
        cancel_event=transport.cancel,
        depth=1,
    )
    try:
        _run_tl_run_or_stop(
            {"run_id": RUN_ID, "plan": WorkPlan.from_mapping(PLAN_DOCUMENT)},
            config,
        )
    finally:
        source.close(timeout=2)

    store = RunStore(RUN_ID, state_root)
    after_start = store.load()
    assert after_start.depth == 1
    assert after_start.events.last_consumed_offset == 2
    assert not _task_blocked_owner_gates(after_start)
    assert _spawned_leaf_names(transport) == ["fresh-leaf"]
    assert _ledger_bytes(segments) == ledger_before

    second_source = _ledger_queue(segments, state_root)
    second_config = _config(
        tmp_path,
        second_source,
        ReadOnlyEffectClient(EffectClient(RecordingTransport())),
        session_mode="continue",
        active=False,
        keep_alive_on_waiting=False,
        depth=1,
    )
    try:
        result = tl_run(
            {"run_id": RUN_ID, "plan": WorkPlan.from_mapping(PLAN_DOCUMENT)},
            second_config,
            {"tokens": 0, "wall_seconds": 0},
        )
    finally:
        second_source.close(timeout=2)

    after_restart = store.load()
    assert after_restart.events.last_consumed_offset == 2
    assert not _task_blocked_owner_gates(after_restart)
    assert result.diagnostics["received"] == 0


def test_restart_after_start_does_not_replay_history(tmp_path: Path) -> None:
    segments = tmp_path / ".exo" / "ledger" / "segments"
    state_root = tmp_path / ".exo" / "tl-loop"
    _write_segment(segments, [_task_blocked_row(1, "stale-leaf")])

    first_source = _ledger_queue(segments, state_root)
    first_transport = _CancelAfterSpawn()
    first_config = _config(
        tmp_path,
        first_source,
        EffectClient(first_transport),
        session_mode="start",
        cancel_event=first_transport.cancel,
    )
    try:
        _run_tl_run_or_stop(
            {"run_id": RUN_ID, "plan": WorkPlan.from_mapping(PLAN_DOCUMENT)},
            first_config,
        )
    finally:
        first_source.close(timeout=2)

    store = RunStore(RUN_ID, state_root)
    after_start = store.load()
    assert not _task_blocked_owner_gates(after_start)
    assert after_start.events.last_consumed_offset == 1

    second_source = _ledger_queue(segments, state_root)
    second_config = _config(
        tmp_path,
        second_source,
        ReadOnlyEffectClient(EffectClient(RecordingTransport())),
        session_mode="continue",
        active=False,
        keep_alive_on_waiting=False,
    )
    try:
        result = tl_run(
            {"run_id": RUN_ID, "plan": WorkPlan.from_mapping(PLAN_DOCUMENT)},
            second_config,
            {"tokens": 0, "wall_seconds": 0},
        )
    finally:
        second_source.close(timeout=2)

    after_restart = store.load()
    assert not _task_blocked_owner_gates(after_restart)
    assert after_restart.events.last_consumed_offset == 1
    assert result.diagnostics["received"] == 0


class _CancelOnAcknowledge:
    """Synthetic source that stops the loop after the first acknowledgement."""

    def __init__(self, events: list[EventEnvelope]) -> None:
        self.events = events
        self.acknowledged: list[int] = []
        self._cancel = threading.Event()

    def get(self, timeout: float | None = None) -> EventEnvelope:
        del timeout
        if self._cancel.is_set():
            raise LoopCancelled("test source stopped")
        if not self.events:
            raise queue_module.Empty
        return self.events.pop(0)

    def acknowledge(self, event: EventEnvelope) -> int:
        assert event.run_seq is not None
        self.acknowledged.append(event.run_seq)
        self._cancel.set()
        return event.run_seq

    def capture_snapshot(self, cursor: int) -> LedgerSnapshot:
        return LedgerSnapshot((), cursor, SequenceStatus.UNKNOWN, (), None)


def _run_loop_or_stop(
    run_id: str,
    plan: WorkPlan,
    source: EventQueue,
    effects: EffectClient | ReadOnlyEffectClient,
    config: TLLoopConfig,
    store: RunStore,
) -> None:
    try:
        _run_loop(
            run_id,
            plan,
            source,
            effects,
            config,
            store,
            store.load(),
            [],
            TLEventDecoder(),
        )
    except LoopCancelled:
        pass


def _run_tl_run_or_stop(root_spec: Mapping[str, object], config: TLLoopConfig) -> None:
    try:
        tl_run(root_spec, config, {"tokens": 0, "wall_seconds": 0})
    except LoopCancelled:
        pass


def _config(
    tmp_path: Path,
    source: EventQueue,
    effects: EffectClient | ReadOnlyEffectClient,
    *,
    session_mode: str,
    active: bool = True,
    keep_alive_on_waiting: bool = True,
    cancel_event: threading.Event | None = None,
    depth: int = 0,
) -> TLLoopConfig:
    return TLLoopConfig(
        active=active,
        source=source,
        effects=effects,
        root_dir=tmp_path / ".exo" / "tl-loop",
        project_root=tmp_path,
        run_id=RUN_ID,
        policy=load_policy(POLICY_ROOT / "selector_policy_cheap_only.toml"),
        capabilities=CapabilityMap({"codex/gpt-luna": Difficulty.STANDARD}),
        max_workers=1,
        max_leaves=1,
        keep_alive_on_waiting=keep_alive_on_waiting,
        poll_interval=0.001,
        session_mode=session_mode,
        ledger_run_id=RUN_ID,
        repository_identity=REPOSITORY,
        role_route_configuration_fingerprint="sha256:v1:" + "3" * 64,
        cancel_event=cancel_event,
        depth=depth,
    )


def _existing_run(state_root: Path) -> tuple[RunStore, WorkPlan]:
    plan = WorkPlan.from_mapping(PLAN_DOCUMENT)
    manifest_config = TLLoopConfig(
        root_dir=state_root,
        run_id=RUN_ID,
        repository_identity=REPOSITORY,
    )
    manifest = _candidate_manifest(plan, RUN_ID, manifest_config)
    create(
        RUN_ID,
        {
            "plan_manifest": manifest.to_document(),
            "fsm": {"phase": "tl_planning", "waiting": []},
        },
        root_dir=state_root,
    )
    return RunStore(RUN_ID, state_root), plan


def _ledger_queue(segments: Path, state_root: Path) -> LedgerQueue:
    return LedgerQueue(
        LedgerReader(segments, run_id=RUN_ID, state_root=state_root, ledger_run_id=RUN_ID),
        poll_interval=0.001,
    ).start()


def _write_segment(segments: Path, rows: list[Mapping[str, object]]) -> None:
    segments.mkdir(parents=True, exist_ok=True)
    path = segments / "segment-000000000001.jsonl"
    path.write_text(
        "".join(json.dumps(row, sort_keys=True, separators=(",", ":")) + "\n" for row in rows),
        encoding="utf-8",
    )


def _ledger_bytes(segments: Path) -> dict[str, bytes]:
    return {path.name: path.read_bytes() for path in sorted(segments.glob("*.jsonl"))}


def _event(run_seq: int, slice_id: str) -> EventEnvelope:
    return project(_task_blocked_row(run_seq, slice_id))


def _task_blocked_row(run_seq: int, slice_id: str) -> dict[str, object]:
    event_id = f"task-blocked-{run_seq}"
    return {
        "schema_version": 1,
        "event_id": event_id,
        "id": event_id,
        "event_time": "2026-10-07T00:00:00Z",
        "observed_at": "2026-10-07T00:00:00Z",
        "run_seq": run_seq,
        "type": "agent.task_blocked",
        "agent_id": slice_id,
        "run_id": RUN_ID,
        "session_id": "session-1",
        "invocation_id": None,
        "generation": None,
        "provider": "openai",
        "runtime": "codex",
        "harness": "codex",
        "role": "worker",
        "source": "rust",
        "lifecycle_state": "emitted",
        "data": {
            "outcome": "blocked",
            "slice_id": slice_id,
            "cause": "human_decision_required",
            "scope_attribution": "agent_lifecycle",
            "needs_human": True,
            "retryable": False,
            "recovery_action": "await_human",
            "declared_difficulty": "standard",
            "matched_difficulty_rule": "missing_handoff:nonzero_exit",
            "attempt": 1,
        },
    }


def _task_blocked_owner_gates(state: RunState) -> list[str]:
    return [gate.name for gate in state.gates if gate.name.startswith("task-blocked-owner:")]


def _spawned_leaf_names(transport: RecordingTransport) -> list[str]:
    return [
        str(arguments.get("name"))
        for tool_name, arguments in transport.calls
        if tool_name == "spawn_leaf"
    ]
