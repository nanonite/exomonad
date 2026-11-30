#!/usr/bin/env python3
"""Seed and verify the disposable #1610 acceptance fixtures.

The acceptance driver (``stale-cleanup-acceptance.sh``) builds every fixture
here so the compiled ``exomonad`` binary sees only durable, real files: a
recorded-running invocation with its process identity, real branches and
worktrees, and a real immutable ledger. Nothing is stubbed at the binary
boundary; only the Forgejo HTTP endpoint is a run-owned mock.

Commands:
  seed-ordered   - one ordered sub-TL branch/worktree/identity/invocation
  seed-cleanup   - the three #1609 stale classes plus an unrelated dirty
                   branch/worktree and a prior run checkpoint/ledger
  verify-cleanup - post-apply assertions (refs, archives, untouched state)
  verify-recovery- exactly one audit record whose before/after hashes match
  inventory      - assert which inventory targets are cleanable
  ledger-tail    - the current immutable-ledger tail
  new-rows       - ledger rows after a sequence that reference given slice ids
  fingerprints   - retained artifact digests
"""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
from pathlib import Path
from typing import NoReturn

EXO = Path(".exo")


def die(message: str) -> NoReturn:
    raise SystemExit(f"FIXTURE-ERROR: {message}")


def run(*command: str, cwd: Path | None = None) -> str:
    result = subprocess.run(
        list(command), cwd=cwd, capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        die(
            f"{' '.join(command)} failed ({result.returncode}): "
            f"{result.stderr.strip() or result.stdout.strip()}"
        )
    return result.stdout


def git(repo: Path, *arguments: str) -> str:
    return run("git", "-C", str(repo), *arguments).strip()


def read_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def boot_id() -> str:
    return Path("/proc/sys/kernel/random/boot_id").read_text(encoding="utf-8").strip()


def process_start_ticks(pid: int) -> int:
    raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    # The comm field is parenthesised and may contain spaces or parentheses.
    fields = raw.rsplit(") ", 1)[1].split()
    return int(fields[19])


def dead_process_identity() -> dict:
    """Spawn and reap a child, capturing its real start ticks while alive."""
    child = subprocess.Popen(["sleep", "0.2"])
    try:
        ticks = process_start_ticks(child.pid)
        pid = child.pid
    finally:
        child.wait()
    return {"pid": pid, "start_ticks": ticks, "boot_id": boot_id()}


def ordered_identity(agent: str, branch: str, slice_id: str, worktree: Path) -> dict:
    return {
        "agent_name": agent,
        "slug": agent,
        "agent_type": "codex",
        "birth_branch": branch,
        "parent_branch": "main",
        "working_dir": str(worktree.resolve()),
        "display_name": f"\U0001f916 {agent}",
        "topology": "worktree_per_agent",
        "model": None,
        "effort": None,
        "ledger_owned": True,
        "slice_id": slice_id,
    }


def invocation(
    agent: str,
    branch: str,
    slice_id: str,
    process: dict | None,
) -> dict:
    record = {
        "invocation_id": f"inv-{agent}",
        "runtime": "codex",
        "trigger": "spawn",
        "mode": "interactive",
        "routing": {"window_id": "@7"},
        "started_at": 1700000000,
        "ended_at": None,
        "status": "running",
        "exit_code": None,
        "generation": 1,
        "slice_id": slice_id,
        "branch": branch,
    }
    if process is not None:
        record["process"] = process
    return record


def seed_ordered(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    agent = args.agent
    slice_id = args.slice
    branch = f"main.{agent}"
    plan_path = repo / EXO / "tl-loop" / "plan.json"
    write_json(
        plan_path,
        {"run_id": "root", "plan": {"sub_tls": [{"name": slice_id, "agent_id": agent, "order": 1}]}},
    )
    git(repo, "branch", "-f", branch, "main")
    worktree = repo / EXO / "worktrees" / agent
    if worktree.exists():
        run("git", "-C", str(repo), "worktree", "remove", "--force", str(worktree))
    git(repo, "worktree", "add", "-q", str(worktree), branch)
    agent_dir = repo / EXO / "agents" / agent
    agent_dir.mkdir(parents=True, exist_ok=True)
    write_json(agent_dir / "identity.json", ordered_identity(agent, branch, slice_id, worktree))

    if args.process == "dead":
        process = dead_process_identity()
    elif args.process == "live":
        process = {
            "pid": args.pid,
            "start_ticks": args.start_ticks,
            "boot_id": boot_id(),
        }
    elif args.process == "reuse":
        # The PID is live but the recorded start ticks belong to a process that
        # no longer exists, so this PID now names a different process.
        process = {
            "pid": args.pid,
            "start_ticks": args.start_ticks + 1,
            "boot_id": boot_id(),
        }
    elif args.process == "none":
        process = None
    else:  # pragma: no cover - argparse restricts the values
        die(f"unknown process mode {args.process}")

    write_json(
        agent_dir / "invocation.json",
        invocation(agent, branch, slice_id, process),
    )
    print(
        json.dumps(
            {
                "agent": agent,
                "branch": branch,
                "slice": slice_id,
                "invocation": f"inv-{agent}",
                "invocation_sha256": sha256_file(agent_dir / "invocation.json"),
                "process": process,
            }
        )
    )


def seed_cleanup(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    base = git(repo, "rev-parse", "main")

    # Class 1: an issue-owned leaf with a publication and no durable identity.
    git(repo, "checkout", "-q", "-b", "main.leaf-alpha", "main")
    (repo / "alpha.txt").write_text("alpha work\n", encoding="utf-8")
    git(repo, "add", "alpha.txt")
    git(repo, "commit", "-q", "-m", "alpha work")
    alpha_head = git(repo, "rev-parse", "HEAD")
    git(repo, "checkout", "-q", "main")

    # Class 2: a closed publication whose recorded head differs from the
    # branch's actual head.
    git(repo, "checkout", "-q", "-b", "main.leaf-beta", "main")
    (repo / "beta.txt").write_text("beta work\n", encoding="utf-8")
    git(repo, "add", "beta.txt")
    git(repo, "commit", "-q", "-m", "beta recorded work")
    beta_recorded = git(repo, "rev-parse", "HEAD")
    git(repo, "reset", "-q", "--hard", "main")
    (repo / "beta-new.txt").write_text("beta newer work\n", encoding="utf-8")
    git(repo, "add", "beta-new.txt")
    git(repo, "commit", "-q", "-m", "beta newer work")
    beta_actual = git(repo, "rev-parse", "HEAD")
    git(repo, "checkout", "-q", "main")
    beta_agent_dir = repo / EXO / "agents" / "leaf-beta"
    beta_agent_dir.mkdir(parents=True, exist_ok=True)
    write_json(
        beta_agent_dir / "identity.json",
        {
            "agent_name": "leaf-beta",
            "slug": "leaf-beta",
            "agent_type": "codex",
            "birth_branch": "main.leaf-beta",
            "parent_branch": "main",
            "working_dir": f".exo/worktrees/leaf-beta",
            "display_name": "leaf-beta",
            "topology": "worktree_per_agent",
            "model": None,
            "effort": None,
            "ledger_owned": True,
            "slice_id": "leaf-beta",
        },
    )

    # Class 3: a positive-stage ordered invocation recorded running while its
    # recorded process is dead and the tmux server is absent.
    agent = "stage-alpha"
    branch = "main.stage-alpha"
    git(repo, "branch", "-f", branch, "main")
    worktree = repo / EXO / "worktrees" / agent
    if worktree.exists():
        run("git", "-C", str(repo), "worktree", "remove", "--force", str(worktree))
    git(repo, "worktree", "add", "-q", str(worktree), branch)
    agent_dir = repo / EXO / "agents" / agent
    agent_dir.mkdir(parents=True, exist_ok=True)
    write_json(agent_dir / "identity.json", ordered_identity(agent, branch, "stage-alpha", worktree))
    dead = dead_process_identity()
    write_json(agent_dir / "invocation.json", invocation(agent, branch, "stage-alpha", dead))

    # An unrelated branch/worktree with a dirty file must never be touched.
    git(repo, "branch", "-f", "feature-unrelated", "main")
    unrelated = repo / EXO / "worktrees" / "unrelated"
    if unrelated.exists():
        run("git", "-C", str(repo), "worktree", "remove", "--force", str(unrelated))
    git(repo, "worktree", "add", "-q", str(unrelated), "feature-unrelated")
    (unrelated / "unrelated-dirty.txt").write_text("keep me\n", encoding="utf-8")
    unrelated_head = git(repo, "rev-parse", "feature-unrelated")

    write_json(
        repo / EXO / "tl-loop" / "plan.json",
        {
            "run_id": "root",
            "plan": {
                "sub_tls": [{"name": "stage-alpha", "agent_id": "stage-alpha", "order": 1}],
                "leaves": [
                    {
                        "name": "leaf-alpha",
                        "task": "alpha work",
                        "chainlink_issue_id": None,
                        "agent_type": "codex",
                    }
                ],
            },
        },
    )
    write_json(
        repo / EXO / "published-heads.json",
        {
            "schema_version": 2,
            "heads": [
                {
                    "pr_number": 101,
                    "head_branch": "main.leaf-alpha",
                    "base_branch": "main",
                    "head_sha": alpha_head,
                    "author_agent": "leaf-alpha",
                    "author_role": "dev",
                    "provenance": "ledger_owned",
                    "slice_id": "leaf-alpha",
                },
                {
                    "pr_number": 102,
                    "head_branch": "main.leaf-beta",
                    "base_branch": "main",
                    "head_sha": beta_recorded,
                    "author_agent": "leaf-beta",
                    "author_role": "dev",
                    "provenance": "ledger_owned",
                    "slice_id": "leaf-beta",
                },
            ],
        },
    )
    write_json(
        repo / EXO / "tl-loop" / "root" / "run.json",
        {
            "fsm": {"phase": "tl_running"},
            "controller_epoch": "controller-seeded",
            "events": {"last_consumed_offset": 0},
            "slices": {
                "stage-alpha": {"status": "dispatched"},
                "leaf-alpha": {"status": "in_review"},
                "leaf-beta": {"status": "merged"},
            },
        },
    )

    # A real immutable ledger with prior rows for the retired slices. The
    # append lock must exist next to segments or init's readiness probe holds.
    segments = repo / EXO / "ledger" / "segments"
    segments.mkdir(parents=True, exist_ok=True)
    rows = [
        ("tl.dispatch_intended", "stage-alpha", {"slice": "stage-alpha"}),
        ("tl.spawn_requested", "stage-alpha", {"slice": "stage-alpha"}),
        ("tl.review_submitted", "leaf-alpha", {"slice": "leaf-alpha"}),
    ]
    with (segments / "segment-000000000000.jsonl").open("w", encoding="utf-8") as handle:
        for index, (kind, owner, data) in enumerate(rows, start=1):
            handle.write(
                json.dumps(
                    {
                        "schema_version": 1,
                        "id": f"seed-{index}",
                        "event_id": f"seed-{index}",
                        "event_time": "2026-11-15T00:00:00.000Z",
                        "observed_at": "2026-11-15T00:00:00.000Z",
                        "run_seq": index,
                        "type": kind,
                        "agent_id": owner,
                        "run_id": "root",
                        "session_id": "stale-cleanup",
                        "invocation_id": None,
                        "generation": 1,
                        "source": "rust",
                        "lifecycle_state": "emitted",
                        "data": data,
                    }
                )
                + "\n"
            )
    (segments / ".append.lock").write_text("", encoding="utf-8")
    (repo / EXO / "ledger" / "run_seq").write_text(f"{len(rows)}\n", encoding="utf-8")

    print(
        json.dumps(
            {
                "base": base,
                "alpha_head": alpha_head,
                "beta_recorded": beta_recorded,
                "beta_actual": beta_actual,
                "stage_head": base,
                "unrelated_head": unrelated_head,
                "seeded_tail": len(rows),
            }
        )
    )


def target_archive_dir(repo: Path, operation_id: str, target_id: str) -> Path:
    root = repo / EXO / "tl-loop" / "fresh-cleanup" / operation_id / "targets"
    matches = sorted(root.glob(f"{target_id.split(':', 1)[0]}_*-*"))
    wanted = target_id.split(":", 1)[1].replace("/", "_")
    for candidate in matches:
        if wanted in candidate.name:
            return candidate
    die(f"no archive directory for {target_id} under {root}")


def verify_cleanup(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    operation_id = args.operation
    operation_dir = repo / EXO / "tl-loop" / "fresh-cleanup" / operation_id
    record = read_json(operation_dir / "operation.json")
    assert record["operation_id"] == operation_id
    assert record["targets"], "operation record names no targets"

    expected = {
        "ordered:main.stage-alpha": args.stage_head,
        "leaf:main.leaf-alpha": args.alpha_head,
        "leaf:main.leaf-beta": args.beta_actual,
    }
    for target_id, head in expected.items():
        reference = f"refs/exo-cleanup/{operation_id}/{target_id.split(':', 1)[1]}"
        observed = git(repo, "rev-parse", "--verify", reference)
        assert observed == head, f"{reference} is {observed}, expected {head}"
        branch = target_id.split(":", 1)[1]
    for branch in ("main.leaf-alpha", "main.leaf-beta", "main.stage-alpha"):
        assert subprocess.run(
            ["git", "-C", str(repo), "show-ref", "--verify", "--quiet", f"refs/heads/{branch}"],
            check=False,
        ).returncode != 0, f"local branch {branch} survived cleanup"
    for worktree in ("leaf-alpha", "leaf-beta", "stage-alpha"):
        assert not (repo / EXO / "worktrees" / worktree).exists(), f"{worktree} worktree survived"
    assert (repo / EXO / "worktrees" / "unrelated" / "unrelated-dirty.txt").is_file(), (
        "unrelated dirty worktree was touched"
    )
    assert git(repo, "rev-parse", "feature-unrelated") == args.unrelated_head
    assert git(repo, "rev-parse", "main") == args.base

    # Archives hold the original bytes of every record cleanup preserved.
    for target_id, files in {
        "ordered:main.stage-alpha": ("identity.json", "invocation.json"),
        "leaf:main.leaf-beta": ("identity.json",),
        "leaf:main.leaf-alpha": ("published-heads.json", "pr-observation.json"),
        "leaf:main.leaf-beta": ("published-heads.json", "pr-observation.json"),
    }.items():
        archive = target_archive_dir(repo, operation_id, target_id)
        for name in files:
            assert (archive / name).is_file(), f"{target_id} archive is missing {name}"
        if "identity.json" in files:
            agent = target_id.split(":", 1)[1].split(".", 1)[1]
            for name in ("identity.json", "invocation.json"):
                source = repo / EXO / "agents" / agent / name
                if source.is_file():
                    assert sha256_file(archive / name) == sha256_file(source), (
                        f"{target_id} archive {name} differs from the original"
                    )
        for name in ("published-heads.json", "pr-observation.json"):
            if name in files and (archive / name).is_file():
                if name == "published-heads.json":
                    assert sha256_file(archive / name) == sha256_file(
                        repo / EXO / "published-heads.json"
                    ), f"{target_id} archived published-heads.json changed"

    # The ordered stale invocation was recovered by the audited cleanup actor.
    recovery = repo / EXO / "tl-loop" / "invocation-recovery" / "stage-alpha-inv-stage-alpha.json"
    audit = read_json(recovery)
    assert audit["action"] == "reclassified_stale_invocation"
    assert audit["actor"].startswith("exomonad cleanup apply ")
    assert audit["invocation_before_sha256"] == audit["invocation_after_sha256"]
    assert audit["invocation_after_sha256"] == sha256_file(
        repo / EXO / "agents" / "stage-alpha" / "invocation.json"
    )
    journal = [
        json.loads(line)
        for line in (operation_dir / "journal.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    phases = [(event["phase"], event.get("target")) for event in journal]
    assert ("invocation_recovery", "ordered:main.stage-alpha") in phases
    assert ("backup_ref", "ordered:main.stage-alpha") in phases
    assert ("worktree_removed", "ordered:main.stage-alpha") in phases
    assert ("branch_removed", "ordered:main.stage-alpha") in phases
    print(json.dumps({"operation": operation_id, "targets": len(record["targets"])}))


def verify_recovery(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    directory = repo / EXO / "tl-loop" / "invocation-recovery"
    records = sorted(directory.glob("*.json")) if directory.is_dir() else []
    expected_name = f"{args.agent}-{args.invocation}.json"
    assert [record.name for record in records] == [expected_name], (
        f"expected exactly {expected_name}, found {[record.name for record in records]}"
    )
    record = read_json(records[0])
    assert record["agent"] == args.agent
    assert record["invocation_id"] == args.invocation
    assert record["recovered_status_before"] == "running"
    assert record["recovered_status_after"] == "stale"
    assert record["invocation_before_sha256"] == args.invocation_sha
    assert record["invocation_after_sha256"] == args.invocation_sha
    # The destructive recreate may retire the ordered agent directory after the
    # recovery is recorded; the record's before/after pair is the proof that the
    # historical bytes were read unchanged at the recovery boundary.
    evidence = record["evidence"]
    assert evidence["tmux_server"], "audit record omits the tmux absence detail"
    if args.expect_outcome:
        assert args.expect_outcome in evidence["process_outcome"], (
            f"process outcome {evidence['process_outcome']!r} lacks {args.expect_outcome!r}"
        )
    print(json.dumps({"record": record["invocation_id"], "outcome": evidence["process_outcome"]}))


def inventory(args: argparse.Namespace) -> None:
    document = read_json(Path(args.inventory))
    by_id = {target["id"]: target for target in document["targets"]}
    for target_id in args.cleanable:
        target = by_id.get(target_id) or die(f"inventory is missing {target_id}")
        assert target["cleanable"], f"{target_id} must be cleanable: {target['blocking_reasons']}"
        assert target["evidence_sha256"], f"{target_id} has no evidence hash"
    for target_id in args.blocked:
        target = by_id.get(target_id) or die(f"inventory is missing {target_id}")
        assert not target["cleanable"], f"{target_id} must not be cleanable"
    assert document["fingerprint"], "inventory has no fingerprint"
    print(json.dumps({"fingerprint": document["fingerprint"], "targets": len(by_id)}))


def ledger_rows(repo: Path) -> list[dict]:
    rows: list[dict] = []
    for segment in sorted((repo / EXO / "ledger" / "segments").glob("segment-*.jsonl")):
        for line in segment.read_text(encoding="utf-8").splitlines():
            if line.strip():
                rows.append(json.loads(line))
    return rows


def ledger_tail(args: argparse.Namespace) -> None:
    rows = ledger_rows(Path(args.repo).resolve())
    print(max((int(row["run_seq"]) for row in rows), default=0))


def new_rows(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    ids = set(args.slice_ids)
    leaked = []
    dispatch = []
    for row in ledger_rows(repo):
        if int(row["run_seq"]) <= args.since:
            continue
        haystack = json.dumps(row)
        if any(needle in haystack for needle in ids) or row.get("agent_id") in ids:
            leaked.append(row)
        if row.get("type") in {
            "tl.dispatch_intended",
            "tl.spawn_requested",
            "agent.spawned",
        }:
            dispatch.append(row)
    if leaked:
        die(f"fresh run replayed {len(leaked)} prior-plan row(s): {json.dumps(leaked[:2])}")
    if dispatch:
        die(f"fresh run dispatched retired work: {json.dumps(dispatch[:2])}")
    print(json.dumps({"new_rows_for_retired_slices": 0, "dispatch_rows": 0}))


def fingerprints(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    operation_dir = repo / EXO / "tl-loop" / "fresh-cleanup" / args.operation
    backup_refs = {}
    for line in git(
        repo,
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        f"refs/exo-cleanup/{args.operation}",
    ).splitlines():
        if line.strip():
            name, sha = line.split()
            backup_refs[name] = sha
    ledger_hashes = {
        str(path.relative_to(repo)): sha256_file(path)
        for path in sorted((repo / EXO / "ledger" / "segments").glob("*.jsonl"))
    }
    document = {
        "operation_record_sha256": sha256_file(operation_dir / "operation.json"),
        "journal_sha256": sha256_file(operation_dir / "journal.jsonl"),
        "backup_refs": backup_refs,
        "ledger_segments": ledger_hashes,
        "recovery_record_sha256": sha256_file(
            repo / EXO / "tl-loop" / "invocation-recovery" / "stage-alpha-inv-stage-alpha.json"
        ),
    }
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(document, sort_keys=True))


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)

    ordered = sub.add_parser("seed-ordered")
    ordered.add_argument("--repo", required=True)
    ordered.add_argument("--agent", default="stage-alpha")
    ordered.add_argument("--slice", default="stage-alpha")
    ordered.add_argument("--process", choices=("dead", "live", "reuse", "none"), default="dead")
    ordered.add_argument("--pid", type=int, default=0)
    ordered.add_argument("--start-ticks", type=int, default=0)
    ordered.set_defaults(handler=seed_ordered)

    cleanup = sub.add_parser("seed-cleanup")
    cleanup.add_argument("--repo", required=True)
    cleanup.set_defaults(handler=seed_cleanup)

    cleanup_verify = sub.add_parser("verify-cleanup")
    cleanup_verify.add_argument("--repo", required=True)
    cleanup_verify.add_argument("--operation", required=True)
    cleanup_verify.add_argument("--base", required=True)
    cleanup_verify.add_argument("--alpha-head", required=True)
    cleanup_verify.add_argument("--beta-actual", required=True)
    cleanup_verify.add_argument("--stage-head", required=True)
    cleanup_verify.add_argument("--unrelated-head", required=True)
    cleanup_verify.set_defaults(handler=verify_cleanup)

    recovery = sub.add_parser("verify-recovery")
    recovery.add_argument("--repo", required=True)
    recovery.add_argument("--agent", default="stage-alpha")
    recovery.add_argument("--invocation", default="inv-stage-alpha")
    recovery.add_argument("--invocation-sha", required=True)
    recovery.add_argument("--expect-outcome", default="")
    recovery.set_defaults(handler=verify_recovery)

    inventory_parser = sub.add_parser("inventory")
    inventory_parser.add_argument("--inventory", required=True)
    inventory_parser.add_argument("--cleanable", nargs="*", default=[])
    inventory_parser.add_argument("--blocked", nargs="*", default=[])
    inventory_parser.set_defaults(handler=inventory)

    tail = sub.add_parser("ledger-tail")
    tail.add_argument("--repo", required=True)
    tail.set_defaults(handler=ledger_tail)

    new_rows_parser = sub.add_parser("new-rows")
    new_rows_parser.add_argument("--repo", required=True)
    new_rows_parser.add_argument("--since", type=int, required=True)
    new_rows_parser.add_argument("--slice-ids", nargs="+", required=True)
    new_rows_parser.set_defaults(handler=new_rows)

    fingerprint_parser = sub.add_parser("fingerprints")
    fingerprint_parser.add_argument("--repo", required=True)
    fingerprint_parser.add_argument("--operation", required=True)
    fingerprint_parser.add_argument("--out", required=True)
    fingerprint_parser.set_defaults(handler=fingerprints)

    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    args.handler(args)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
