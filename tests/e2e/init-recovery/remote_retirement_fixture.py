#!/usr/bin/env python3
"""Seed and inspect the disposable #1611 remote-retirement fixtures.

The fixtures are real repositories with a real bare remote. Nothing is stubbed
at the compiled-binary boundary; only the Forgejo HTTP endpoint is a
run-owned mock. Every name is generic.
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
    result = subprocess.run(list(command), cwd=cwd, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        die(f"{' '.join(command)} failed ({result.returncode}): {result.stderr.strip()}")
    return result.stdout


def git(repo: Path, *arguments: str) -> str:
    return run("git", "-C", str(repo), *arguments).strip()


def read_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def commit_file(repo: Path, branch: str, name: str, text: str) -> str:
    git(repo, "checkout", "-q", "-B", branch, "main")
    (repo / name).write_text(text, encoding="utf-8")
    git(repo, "add", name)
    git(repo, "commit", "-q", "-m", f"{branch} {name}")
    head = git(repo, "rev-parse", "HEAD")
    git(repo, "checkout", "-q", "main")
    return head


def push_branch(repo: Path, branch: str) -> None:
    git(repo, "push", "-q", "origin", f"{branch}:refs/heads/{branch}")


def delete_local_branch(repo: Path, branch: str) -> None:
    subprocess.run(
        ["git", "-C", str(repo), "branch", "-D", branch],
        capture_output=True,
        check=False,
    )


def publication(number: int, branch: str, head: str, agent: str, state: str) -> dict:
    return {
        "pr_number": number,
        "head_branch": branch,
        "base_branch": "main",
        "head_sha": head,
        "author_agent": agent,
        "author_role": "dev",
        "provenance": "ledger_owned",
        "slice_id": agent,
        "pr_state": state,
    }


def write_prior_operation(repo: Path, operation_id: str, target: dict) -> None:
    directory = repo / EXO / "tl-loop" / "fresh-cleanup" / operation_id
    archive = directory / "targets" / f"{target['kind']}_{target['branch']}"
    archive.mkdir(parents=True, exist_ok=True)
    (archive / "identity.json").write_text("{}\n", encoding="utf-8")
    backup = f"refs/exo-cleanup/{operation_id}/{target['branch']}"
    git(repo, "update-ref", backup, target["actual_head"])
    record = {
        "schema_version": 1,
        "operation_id": operation_id,
        "authorization_sha256": "a" * 64,
        "inventory_fingerprint": "b" * 64,
        "reason": "operator: prior approved fresh-plan retirement",
        "actor": "exomonad cleanup apply (fixture)",
        "started_at": 1700000000000,
        "completed_at": 1700000000001,
        "targets": [
            {
                **target,
                "head_source": "local",
                "remote_mode": "preserve_remote",
                "pr_state": target.get("pr_state"),
                "pr_head": target.get("recorded_head"),
                "identity_note": "no durable identity"
                if target["identity"] in {"missing", "absent"}
                else "durable identity present",
                "stale_invocation": None,
                "backup_ref": backup,
                "archive_dir": str(archive),
                "before": {},
                "after": {},
                "phases": ["target_completed"],
            }
        ],
    }
    write_json(directory / "operation.json", record)


def seed_ledger(repo: Path, owners: list[str]) -> None:
    segments = repo / EXO / "ledger" / "segments"
    segments.mkdir(parents=True, exist_ok=True)
    rows = []
    for index, owner in enumerate(owners, start=1):
        rows.append(
            {
                "schema_version": 1,
                "id": f"seed-{index}",
                "event_id": f"seed-{index}",
                "event_time": "2026-11-15T00:00:00.000Z",
                "observed_at": "2026-11-15T00:00:00.000Z",
                "run_seq": index,
                "type": "tl.dispatch_intended",
                "agent_id": owner,
                "run_id": "root",
                "session_id": "remote-retirement",
                "invocation_id": None,
                "generation": 1,
                "source": "rust",
                "lifecycle_state": "emitted",
                "data": {"slice": owner},
            }
        )
    with (segments / "segment-000000000000.jsonl").open("w", encoding="utf-8") as handle:
        for row in rows:
            handle.write(json.dumps(row) + "\n")
    (segments / ".append.lock").write_text("", encoding="utf-8")
    (repo / EXO / "ledger" / "run_seq").write_text(f"{len(rows)}\n", encoding="utf-8")


def identity(repo: Path, agent: str, branch: str, worktree: Path, slice_id: str) -> None:
    write_json(
        repo / EXO / "agents" / agent / "identity.json",
        {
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
        },
    )


def no_pid_invocation(repo: Path, agent: str, branch: str, slice_id: str) -> None:
    write_json(
        repo / EXO / "agents" / agent / "invocation.json",
        {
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
        },
    )


def write_controller_lock(repo: Path) -> None:
    path = repo / EXO / "tl-loop" / "controller-lifecycle.lock"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('{"pid": 424242, "acquired_at": 1700000000.0}\n', encoding="utf-8")


def seed_stage(repo: Path, with_lock: bool) -> None:
    branch = "main.stage"
    git(repo, "branch", "-f", branch, "main")
    worktree = repo / EXO / "worktrees" / "stage"
    if worktree.exists():
        run("git", "-C", str(repo), "worktree", "remove", "--force", str(worktree))
    git(repo, "worktree", "add", "-q", str(worktree), branch)
    identity(repo, "stage", branch, worktree, "stage")
    no_pid_invocation(repo, "stage", branch, "stage")
    if with_lock:
        write_controller_lock(repo)


def merge_publication(repo: Path, head: dict, state: str) -> None:
    path = repo / EXO / "published-heads.json"
    document = read_json(path) if path.is_file() else {"schema_version": 2, "heads": []}
    document["heads"] = [
        item for item in document.get("heads", []) if item.get("head_branch") != head["head_branch"]
    ] + [head]
    write_json(path, document)
    states_path = repo / EXO / "pr-states.json"
    states = read_json(states_path) if states_path.is_file() else {}
    states[str(head["pr_number"])] = {"state": state, "merged": state == "merged"}
    write_json(states_path, states)


def write_plan(repo: Path, ordered: list[str], leaves: list[str]) -> None:
    write_json(
        repo / EXO / "tl-loop" / "plan.json",
        {
            "run_id": "root",
            "plan": {
                "sub_tls": [
                    {"name": name, "agent_id": name, "order": index}
                    for index, name in enumerate(ordered, start=1)
                ],
                "leaves": [
                    {"name": name, "task": name, "chainlink_issue_id": None, "agent_type": "codex"}
                    for name in leaves
                ],
            },
        },
    )


def write_run(repo: Path) -> None:
    write_json(
        repo / EXO / "tl-loop" / "root" / "run.json",
        {
            "fsm": {"phase": "tl_running"},
            "controller_epoch": "controller-seeded",
            "events": {"last_consumed_offset": 0},
            "slices": {
                "arch": {"status": "merged"},
                "leaf-remote": {"status": "in_review"},
                "leaf-cleaned": {"status": "merged"},
                "stage": {"status": "dispatched"},
            },
        },
    )


def seed_production(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    # Remote-only leaf #811: no local ref, no worktree, no identity.
    remote_head = commit_file(repo, "main.leaf-remote", "remote.txt", "remote only\n")
    push_branch(repo, "main.leaf-remote")
    delete_local_branch(repo, "main.leaf-remote")

    # Already-cleaned leaf #812: prior op preserved Y at the backup ref while
    # the closed PR records the older X.
    recorded = commit_file(repo, "main.leaf-cleaned", "cleaned.txt", "recorded\n")
    actual = commit_file(repo, "main.leaf-cleaned", "cleaned-new.txt", "actual\n")
    push_branch(repo, "main.leaf-cleaned")
    identity(
        repo,
        "leaf-cleaned",
        "main.leaf-cleaned",
        repo / EXO / "worktrees" / "leaf-cleaned",
        "leaf-cleaned",
    )
    delete_local_branch(repo, "main.leaf-cleaned")
    write_prior_operation(
        repo,
        "priorleaf000000000000000000000001",
        {
            "id": "leaf:main.leaf-cleaned",
            "kind": "leaf_branch",
            "branch": "main.leaf-cleaned",
            "agent": "leaf-cleaned",
            "worktree": None,
            "actual_head": actual,
            "recorded_head": recorded,
            "remote_name": "origin",
            "remote_head": actual,
            "pr_numbers": [812],
            "identity": "present",
            "durable_slice": "merged",
            "invocation": "none",
        },
    )

    # Already-cleaned merged architecture PR #46.
    arch_head = commit_file(repo, "main.arch", "arch.txt", "architecture\n")
    push_branch(repo, "main.arch")
    delete_local_branch(repo, "main.arch")
    write_prior_operation(
        repo,
        "priorarch000000000000000000000001",
        {
            "id": "ordered:main.arch",
            "kind": "ordered_branch",
            "branch": "main.arch",
            "agent": "arch",
            "worktree": None,
            "actual_head": arch_head,
            "recorded_head": arch_head,
            "remote_name": "origin",
            "remote_head": arch_head,
            "pr_numbers": [46],
            "identity": "absent",
            "durable_slice": "merged",
            "invocation": "none",
        },
    )

    seed_stage(repo, with_lock=True)
    write_plan(repo, ["arch", "stage"], ["leaf-remote", "leaf-cleaned"])
    write_run(repo)
    write_json(
        repo / EXO / "published-heads.json",
        {
            "schema_version": 2,
            "heads": [
                publication(811, "main.leaf-remote", remote_head, "leaf-remote", "closed"),
                publication(812, "main.leaf-cleaned", recorded, "leaf-cleaned", "closed"),
                publication(46, "main.arch", arch_head, "arch", "merged"),
            ],
        },
    )
    write_json(
        repo / EXO / "pr-states.json",
        {
            "811": {"state": "closed", "merged": False},
            "812": {"state": "closed", "merged": False},
            "46": {"state": "closed", "merged": True},
        },
    )
    seed_ledger(repo, ["leaf-remote", "leaf-cleaned", "arch", "stage"])
    print(
        json.dumps(
            {
                "remote_leaf_branch": "main.leaf-remote",
                "remote_leaf_head": remote_head,
                "cleaned_branch": "main.leaf-cleaned",
                "cleaned_actual": actual,
                "cleaned_recorded": recorded,
                "arch_branch": "main.arch",
                "arch_head": arch_head,
                "stage_branch": "main.stage",
                "ledger_tail": 4,
            }
        )
    )


def seed_remote_only(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    branch = args.branch
    head = commit_file(repo, branch, f"{branch}.txt", f"{branch}\n")
    push_branch(repo, branch)
    delete_local_branch(repo, branch)
    write_run(repo)
    merge_publication(repo, publication(args.pr, branch, head, args.agent, args.state), args.state)
    print(json.dumps({"branch": branch, "head": head, "pr": args.pr}))


def seed_remote_ordered(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    branch = args.branch
    head = commit_file(repo, branch, f"{branch}.txt", f"{branch}\n")
    push_branch(repo, branch)
    delete_local_branch(repo, branch)
    plan_path = repo / EXO / "tl-loop" / "plan.json"
    document = read_json(plan_path) if plan_path.is_file() else {"run_id": "root", "plan": {}}
    plan = document.setdefault("plan", {})
    plan.setdefault("sub_tls", []).append(
        {"name": args.agent, "agent_id": args.agent, "order": len(plan.get("sub_tls", [])) + 1}
    )
    write_json(plan_path, document)
    write_run(repo)
    merge_publication(repo, publication(args.pr, branch, head, args.agent, args.state), args.state)
    print(json.dumps({"branch": branch, "head": head, "pr": args.pr}))


def seed_unknown_legacy(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    seed_stage(repo, with_lock=False)
    lock = repo / EXO / "tl-loop" / "controller-lifecycle.lock"
    if args.empty_lock:
        lock.parent.mkdir(parents=True, exist_ok=True)
        lock.write_text("", encoding="utf-8")
    write_plan(repo, ["stage"], [])
    write_run(repo)
    print(json.dumps({"branch": "main.stage", "lock": str(lock)}))


def seed_incomplete_operation(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    document = read_json(Path(args.inventory))
    target = next(item for item in document["targets"] if item["id"] == args.target)
    operation = "otherop0000000000000000000000001"
    directory = repo / EXO / "tl-loop" / "fresh-cleanup" / operation
    write_json(
        directory / "authorization.json",
        {
            "schema_version": 1,
            "operation_id": operation,
            "authorization_sha256": "c" * 64,
            "authorization": {
                "schema_version": 1,
                "inventory_fingerprint": "d" * 64,
                "reason": "operator: an unrelated half-done operation",
                "remote_mode": "preserve_remote",
                "targets": [{"id": args.target, "evidence_sha256": "e" * 64}],
            },
            "targets": [target],
            "created_at": 1700000000000,
        },
    )
    (directory / "journal.jsonl").write_text("", encoding="utf-8")
    print(json.dumps({"operation": operation, "target": args.target}))


def fingerprints(args: argparse.Namespace) -> None:
    repo = Path(args.repo).resolve()
    document = {}
    for name in args.operation or []:
        directory = repo / EXO / "tl-loop" / "fresh-cleanup" / name
        record = directory / "operation.json"
        journal = directory / "journal.jsonl"
        if record.is_file():
            document[f"{name}/operation.json"] = sha256_file(record)
        if journal.is_file():
            document[f"{name}/journal.jsonl"] = sha256_file(journal)
    document["backup_refs"] = {
        line.split()[0]: line.split()[1]
        for line in git(repo, "for-each-ref", "--format=%(refname) %(objectname)", "refs/exo-cleanup").splitlines()
        if line.strip()
    }
    document["remote_heads"] = {}
    for line in git(repo, "ls-remote", "--heads", "origin").splitlines():
        if line.strip():
            sha, ref = line.split()
            document["remote_heads"][ref] = sha
    for label, path in (args.file or {}).items():
        candidate = repo / path
        if candidate.is_file():
            document[label] = sha256_file(candidate)
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(json.dumps(document, sort_keys=True))


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)

    production = sub.add_parser("seed-production")
    production.add_argument("--repo", required=True)
    production.set_defaults(handler=seed_production)

    remote = sub.add_parser("seed-remote-only")
    remote.add_argument("--repo", required=True)
    remote.add_argument("--branch", required=True)
    remote.add_argument("--pr", type=int, required=True)
    remote.add_argument("--agent", default="leaf-remote")
    remote.add_argument("--state", choices=("closed", "merged"), default="closed")
    remote.set_defaults(handler=seed_remote_only)

    ordered = sub.add_parser("seed-remote-ordered")
    ordered.add_argument("--repo", required=True)
    ordered.add_argument("--branch", required=True)
    ordered.add_argument("--pr", type=int, required=True)
    ordered.add_argument("--agent", default="arch")
    ordered.add_argument("--state", choices=("closed", "merged"), default="merged")
    ordered.set_defaults(handler=seed_remote_ordered)

    legacy = sub.add_parser("seed-unknown-legacy")
    legacy.add_argument("--repo", required=True)
    legacy.add_argument("--empty-lock", action="store_true")
    legacy.set_defaults(handler=seed_unknown_legacy)

    incomplete = sub.add_parser("seed-incomplete-operation")
    incomplete.add_argument("--repo", required=True)
    incomplete.add_argument("--target", required=True)
    incomplete.add_argument("--inventory", required=True)
    incomplete.set_defaults(handler=seed_incomplete_operation)

    prints = sub.add_parser("fingerprints")
    prints.add_argument("--repo", required=True)
    prints.add_argument("--out", required=True)
    prints.add_argument("--operation", action="append", default=[])
    prints.add_argument("--file", action="append", default=[], metavar="LABEL=PATH")
    prints.set_defaults(handler=fingerprints)

    args = parser.parse_args(argv)
    if args.command == "fingerprints":
        pairs = []
        for item in args.file:
            if "=" not in item:
                die(f"--file expects LABEL=PATH, got {item}")
            pairs.append(item.split("=", 1))
        args.file = dict(pairs)
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    args.handler(args)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
