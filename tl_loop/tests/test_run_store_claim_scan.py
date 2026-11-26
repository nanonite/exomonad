"""Worktree-claim scan must ignore operator repair snapshots, not live owners."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from tl_loop.fsm.phase import TLPhase
from tl_loop.state.store import RunStore, WorktreeClaimError
from tl_loop.tests.checkpoint_fixtures import create


def _set_checkpoint_phase(store: RunStore, phase: TLPhase) -> None:
    document = json.loads(store.path.read_text(encoding="utf-8"))
    document["fsm"] = {"phase": phase.value, "waiting": list(document["fsm"]["waiting"])}
    store.path.write_text(json.dumps(document), encoding="utf-8")


def _archive_running_checkpoint(
    tl_root: Path,
    snapshot: str,
    worktree: str,
    *,
    nested: tuple[str, ...] = (),
) -> Path:
    """Move a real tl_running checkpoint into the operator repair-snapshot tree."""
    source = tl_root / "captured"
    create(
        "captured",
        {"owner_branch": "main.captured", "owner_worktree": worktree},
        root_dir=tl_root,
    )
    _set_checkpoint_phase(RunStore("captured", tl_root), TLPhase.TLRunning)
    destination = tl_root / "repair-backups" / snapshot
    for part in nested:
        destination /= part
    destination.parent.mkdir(parents=True, exist_ok=True)
    source.rename(destination)
    return destination


def _write_running_checkpoint(directory: Path, run_id: str, worktree: str) -> None:
    directory.mkdir(parents=True)
    (directory / "run.json").write_text(
        json.dumps(
            {
                "version": 1,
                "revision": 1,
                "run_id": run_id,
                "owner_worktree": worktree,
                "fsm": {"phase": TLPhase.TLRunning.value, "waiting": []},
            }
        ),
        encoding="utf-8",
    )


def test_repair_backup_checkpoint_does_not_claim_worktree(tmp_path: Path) -> None:
    tl_root = tmp_path / ".exo" / "tl-loop"
    worktree = str(tmp_path / ".worktrees" / "root")
    backup = _archive_running_checkpoint(
        tl_root, "continuation-1205-20261015T013356Z", worktree
    )
    assert (backup / "run.json").is_file()

    create("root", {"owner_branch": "main", "owner_worktree": worktree}, root_dir=tl_root)

    assert (tl_root / "root" / "run.json").is_file()


def test_nested_repair_backup_checkpoint_does_not_claim_worktree(tmp_path: Path) -> None:
    tl_root = tmp_path / ".exo" / "tl-loop"
    worktree = str(tmp_path / ".worktrees" / "root")
    backup = _archive_running_checkpoint(
        tl_root,
        "continuation-1207-20261016T020000Z",
        worktree,
        nested=("root", "stage-a"),
    )
    assert (backup / "run.json").is_file()

    create("root", {"owner_branch": "main", "owner_worktree": worktree}, root_dir=tl_root)

    assert (tl_root / "root" / "run.json").is_file()


def test_repair_backup_does_not_hide_a_live_sibling_claim(tmp_path: Path) -> None:
    tl_root = tmp_path / ".exo" / "tl-loop"
    worktree = str(tmp_path / ".worktrees" / "shared")
    _archive_running_checkpoint(tl_root, "continuation-1209-20261017T030000Z", worktree)
    create("first", {"owner_branch": "main.first", "owner_worktree": worktree}, root_dir=tl_root)

    with pytest.raises(WorktreeClaimError, match="already claimed"):
        create(
            "second",
            {"owner_branch": "main.second", "owner_worktree": worktree},
            root_dir=tl_root,
        )


def test_backup_lookalike_outside_repair_backups_still_claims(tmp_path: Path) -> None:
    tl_root = tmp_path / ".exo" / "tl-loop"
    sibling_worktree = str(tmp_path / ".worktrees" / "sibling")
    nested_worktree = str(tmp_path / ".worktrees" / "nested")
    create(
        "root",
        {"owner_branch": "main", "owner_worktree": str(tmp_path / ".worktrees" / "root")},
        root_dir=tl_root,
    )
    _write_running_checkpoint(
        tl_root / "repair-backups-old" / "snapshot", "repair-backups-old", sibling_worktree
    )
    _write_running_checkpoint(
        tl_root / "root" / "repair-backups" / "snapshot",
        "nested-repair-backups",
        nested_worktree,
    )

    with pytest.raises(WorktreeClaimError, match="already claimed"):
        create(
            "sibling",
            {"owner_branch": "main.sibling", "owner_worktree": sibling_worktree},
            root_dir=tl_root,
        )
    with pytest.raises(WorktreeClaimError, match="already claimed"):
        create(
            "nested",
            {"owner_branch": "main.nested", "owner_worktree": nested_worktree},
            root_dir=tl_root / "root",
        )


def test_run_id_cannot_use_reserved_repair_backup_directory(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="reserved repair-backup directory"):
        create(
            "repair-backups",
            {"owner_branch": "main.lookalike", "owner_worktree": str(tmp_path / "shared")},
            root_dir=tmp_path,
        )
