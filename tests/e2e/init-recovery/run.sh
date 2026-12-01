#!/usr/bin/env bash
set -euo pipefail

# E2E init-recovery test (chainlink #907).
#
# Drives the real `exomonad init` binary against a real tmux session and
# asserts the crash-recovery properties fixed in #903: a dead Server,
# Watcher, or TL window is replaced by exactly one healthy window instead
# of accumulating duplicates, and concurrent `exomonad init` invocations
# converge on the same single-window-per-role outcome instead of racing.
#
# Phases 1-6 do not exercise TL business logic — the seeded plan has no
# work, so the TL controller exits immediately after each `exomonad init`
# call there. That failure is expected and tolerated: those phases assert
# tmux window state and server socket health, not controller outcomes.
#
# Aggregate recovery exercises what phases 1-6 deliberately don't: continuation of a
# reviewed, completed leaf through the embedded controller, real watcher,
# real ledger, and production merge tool. It verifies merge and post-merge
# completion, not just tmux repair. The checkpoint's review, handoff, and
# publication evidence are seeded from exact mock-Forgejo records so this
# phase tests the installed controller/tool boundary without simulating an
# agent or claiming a reviewer was recovered from the event stream. Its Kani
# worktree also carries uninitialized reference gitlinks through recovery.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lib/harness.sh
source "$SCRIPT_DIR/../lib/harness.sh"
# shellcheck source=tl-window-state.sh
source "$SCRIPT_DIR/tl-window-state.sh"

# This recovery fixture never invokes a model. Keep project scaffolding
# deterministic when the isolated Codex home has no host model configuration.
export EXOMONAD_CODEX_MODEL="${EXOMONAD_CODEX_MODEL:-e2e-unused-model}"
# Tracing writes ANSI escapes into redirected logs unless colour is disabled,
# which would defeat literal matches on startup fields.
export NO_COLOR=1

# The composed acceptance mode is self-contained: it selects the aggregate
# fixture, the accepted terminal-provider shape and the historical parent
# stall without requiring the caller to pass those flags separately.
if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
    export E2E_AGGREGATE_ONLY=1
    export E2E_TERMINAL_PROVIDER_FAILURE=1
    export E2E_HISTORICAL_PARENT_STALL=1
fi

SESSION="e2e-init-recovery"
CONTINUATION_SESSION="e2e-init-recovery-continuation"
AGGREGATE_SESSION="e2e-init-aggregate-recovery"
CONFIGURED_ROUTE_SOURCE="proven_preexecution_retry"
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    CONFIGURED_ROUTE_SOURCE="proven_terminal_provider_failure"
fi
if [[ "${E2E_HISTORICAL_PARENT_STALL:-0}" == "1" && "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" != "1" ]]; then
    printf 'E2E_HISTORICAL_PARENT_STALL requires E2E_TERMINAL_PROVIDER_FAILURE=1\n' >&2
    exit 2
fi
MOCK_PID=""
WASM_ARTIFACT_DIR=""
FAST_SERVER_PID=""
FAST_SESSION="e2e-init-fast-handoff"
INITIAL_TMUX="${TMUX:-}"
INITIAL_TMUX_TMPDIR="${TMUX_TMPDIR:-}"
AGGREGATE_TMUX_TMPDIR=""

build_guest_wasm() {
    local role="$1"
    local package="wasm-guest-$role"
    local build_dir="${E2E_WASM_BUILD_DIR:-$WORK_DIR/wasm-build}"
    mkdir -p "$build_dir" "$WASM_ARTIFACT_DIR"
    (
        cd "$PROJECT_ROOT"
        nix develop .#wasm --command bash -c '
            set -euo pipefail
            export PATH="$PWD/.codex/tmp/bin:$PATH"
            build_dir="$1"
            package="$2"
            artifact_dir="$3"
            wasm32-wasi-cabal build --project-file=cabal.project.wasm \
                --builddir="$build_dir" "$package"
            mapfile -t artifacts < <(find "$build_dir" -type f -name "$package.wasm" -print)
            if (( ${#artifacts[@]} != 1 )); then
                printf "expected one fresh %s artifact under %s, found %s\\n" \
                    "$package" "$build_dir" "${#artifacts[@]}" >&2
                exit 1
            fi
            install -m 0644 "${artifacts[0]}" "$artifact_dir/$package.wasm"
            sha256sum "$artifact_dir/$package.wasm"
        ' e2e-wasm-build "$build_dir" "$package" "$WASM_ARTIFACT_DIR"
    )
}

install_verified_wasm_and_roles() {
    mkdir -p .exo/wasm
    for wasm_file in "$WASM_ARTIFACT_DIR"/wasm-guest-*.wasm; do
        [[ -s "$wasm_file" ]] || e2e_fail "verified scratch WASM artifact is missing: $wasm_file"
        ln -sf "$wasm_file" ".exo/wasm/$(basename "$wasm_file")"
    done
    if [[ -d "$PROJECT_ROOT/.exo/roles" ]]; then
        rm -rf .exo/roles
        cp -r "$PROJECT_ROOT/.exo/roles" .exo/roles
    fi
}

# The checked-in repository policy allows only the Codex reviewer, while the
# fixture configs below leave the reviewer at its built-in Claude default. init
# now rejects that config/policy disagreement, so the copied fixture policy has
# to allow the default reviewer harness too. The capability map already rates
# claude/sonnet.
allow_default_reviewer_harness() {
    python3 - .exo/harness_policy.toml <<'PY'
import sys
from pathlib import Path

path = Path(sys.argv[1])
policy = path.read_text(encoding="utf-8")
before = (
    '[roles.reviewer]\nallow = ["codex/gpt-5.6-luna"]\n'
    'cost_rank = { "codex/gpt-5.6-luna" = 1 }'
)
after = (
    '[roles.reviewer]\nallow = ["codex/gpt-5.6-luna", "claude/sonnet"]\n'
    'cost_rank = { "codex/gpt-5.6-luna" = 1, "claude/sonnet" = 2 }'
)
if policy.count(before) != 1:
    raise SystemExit("expected the copied policy to allow the default reviewer harness")
path.write_text(policy.replace(before, after), encoding="utf-8")
PY
}

count_pull_publications() {
    python3 - "$1" <<'PY'
import json
import sys
from pathlib import Path

log_path = Path(sys.argv[1])
count = 0
if log_path.is_file():
    for line in log_path.read_text(encoding="utf-8").splitlines():
        try:
            request = json.loads(line)
        except json.JSONDecodeError:
            continue
        path = str(request.get("path", "")).split("?", 1)[0]
        if request.get("method") == "POST" and path.endswith("/api/v1/repos/owner/repo/pulls"):
            count += 1
print(count)
PY
}

assert_configured_retry_dispatch_events() {
    python3 - "$1" "${2:-proven_preexecution_retry}" <<'PY'
import json
import sys
from pathlib import Path

repository = Path(sys.argv[1])
source = sys.argv[2]
required = {
    "tl.dispatch_intended",
    "tl.spawn_requested",
    "tl.spawn_request_accepted",
    "tl.dispatch_confirmed",
}
slice_id = "issue-814-substitution-model-kani"
ledger = [
    json.loads(line)
    for segment in sorted((repository / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
accepted = [
    event for event in ledger
    if event.get("agent_id") == "kani"
    and event.get("type") in required
    and isinstance(event.get("data"), dict)
    and event["data"].get("slice_id") == slice_id
    and event["data"].get("route_reconciliation_source") == source
]
assert {event["type"] for event in accepted} == required, (
    f"canonical ledger is missing configured retry dispatch events: "
    f"{sorted(required - {event['type'] for event in accepted})}"
)
for event_type in required:
    matching = [event for event in accepted if event["type"] == event_type]
    assert len(matching) == 1, f"expected one canonical {event_type}, found {len(matching)}"

attempts = [
    event for event in ledger
    if event.get("agent_id") == "kani"
    and event.get("type") == "tool.called"
    and isinstance(event.get("data"), dict)
    and isinstance(event["data"].get("arguments"), dict)
    and event["data"]["arguments"].get("event_type") in required
    and isinstance(event["data"]["arguments"].get("payload"), dict)
    and event["data"]["arguments"]["payload"].get("slice_id") == slice_id
    and event["data"]["arguments"]["payload"].get("route_reconciliation_source") == source
]
assert {event["data"]["arguments"]["event_type"] for event in attempts} == required
for event_type in required:
    matching = [
        event for event in attempts
        if event["data"]["arguments"]["event_type"] == event_type
    ]
    assert len(matching) == 1, f"expected one attempted {event_type}, found {len(matching)}"
    assert matching[0]["data"].get("success") is True, (
        f"{event_type} controller emit was rejected: {matching[0]['data'].get('error')}"
    )
PY
}

emit_active_kani_blocker() {
    python3 - "$PROJECT_ROOT" "$AGG_REPO" "$AGG_DIR/blocker-before.json" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

project_root = Path(sys.argv[1])
repository = Path(sys.argv[2])
before_path = Path(sys.argv[3])
sys.path.insert(0, str(project_root))

from tl_loop.client.transport import TransportClient

root_dir = repository / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text(encoding="utf-8"))
kani_path = root_dir / "kani/run.json"
kani = json.loads(kani_path.read_text(encoding="utf-8"))
leaf = kani["slices"]["issue-814-substitution-model-kani"]
assert leaf["status"] == "blocked", "#814 must be actively blocked before publication"
assert leaf["attempts"] == 1
assert leaf["pr_number"] is None and leaf.get("publication") is None
assert root["slices"]["architecture"]["status"] == "merged"
assert root["current_order"] == 2
assert root["slices"]["kani"]["status"] != "merged"
assert root["slices"]["handoff-proof"]["status"] == "pending"

response = TransportClient(project_root=repository, timeout=10).call_tool(
    "tl",
    "kani",
    "emit_controller_event",
    {
        "event_type": "agent.task_blocked",
        "payload": {
            "outcome": "blocked",
            "slice_id": "issue-814-substitution-model-kani",
            "cause": "human_decision_required",
            "scope_attribution": "agent_lifecycle",
            "needs_human": True,
            "retryable": True,
            "recovery_action": "resume the preserved configured assignment",
            "declared_difficulty": "standard",
            "matched_difficulty_rule": "missing_handoff:nonzero_exit",
            "attempt": leaf["attempts"],
        },
    },
)
assert response.get("success") is True, f"production blocker event emit failed: {response!r}"
result = response.get("result")
assert isinstance(result, dict), f"blocker emit omitted its durable result: {response!r}"
event_id = result.get("event_id")
assert isinstance(event_id, str) and event_id

segments = repository / ".exo/ledger/segments"
records = [
    json.loads(line)
    for segment in sorted(segments.glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
matches = [record for record in records if record.get("event_id") == event_id]
assert len(matches) == 1, "production event was not retained exactly once"
record = matches[0]
run_seq = record.get("run_seq")
assert type(run_seq) is int and run_seq > 0, "canonical event omitted its durable sequence"
runtime_run_id = (repository / ".exo/run_id").read_text(encoding="utf-8").strip()
assert record.get("run_id") == runtime_run_id
assert record.get("agent_id") == "kani"
assert record.get("type") == "agent.task_blocked"
assert record.get("invocation_id") is None and record.get("generation") is None
assert record["data"].get("slice_id") == "issue-814-substitution-model-kani"
assert record["data"].get("attempt") == leaf["attempts"]

def fingerprint(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()

def optional_fingerprint(path: Path) -> str | None:
    return fingerprint(path) if path.is_file() else None

before = {
    "event_id": event_id,
    "run_seq": run_seq,
    "runtime_run_id": runtime_run_id,
    "architecture_slice": root["slices"]["architecture"],
    "kani_slice": root["slices"]["kani"],
    "kani_leaf": leaf,
    "architecture_run_sha256": fingerprint(root_dir / "architecture/run.json"),
    "architecture_journal_sha256": optional_fingerprint(root_dir / "architecture/action-journal.json"),
    "kani_run_sha256": fingerprint(kani_path),
    "kani_journal_sha256": optional_fingerprint(root_dir / "kani/action-journal.json"),
    "existing_gate_names": sorted(gate["name"] for gate in root.get("gates", [])),
}
before_path.write_text(json.dumps(before, sort_keys=True) + "\n", encoding="utf-8")

# Reproduce the generated unresolved owner gate left by the earlier routing
# failure. This is a pending gate, never an approval.
sys.path.insert(0, str(project_root / "tl_loop"))
from tl_loop.state.schema import GateStatus
from tl_loop.state.store import RunStore

RunStore("root", root_dir.parent).set_gate(f"task-blocked-owner:{run_seq}", GateStatus.PENDING)
print(event_id, run_seq)
PY
}

assert_active_kani_blocker_replayed() {
    python3 - "$PROJECT_ROOT" "$AGG_REPO" "$AGG_DIR/blocker-before.json" "$1" "$2" <<'PY'
import hashlib
import json
import sys
import time
from pathlib import Path

project_root = Path(sys.argv[1])
repository = Path(sys.argv[2])
before = json.loads(Path(sys.argv[3]).read_text(encoding="utf-8"))
event_id = sys.argv[4]
run_seq = int(sys.argv[5])
sys.path.insert(0, str(project_root))

from tl_loop.state.store import RunStore

root_dir = repository / ".exo/tl-loop/root"
store = RunStore("root", root_dir.parent)
child_store = RunStore("kani", root_dir)
deadline = time.monotonic() + 30
state = store.load()
while time.monotonic() < deadline:
    child_state = child_store.load()
    recovery = child_state.slices["issue-814-substitution-model-kani"].recovery
    if state.events.last_consumed_offset >= run_seq and recovery is not None and recovery.phase.value == "human_gate":
        state = store.load()
        break
    time.sleep(0.1)

child_state = child_store.load()
leaf_state = child_state.slices["issue-814-substitution-model-kani"]
recovery = leaf_state.recovery
assert recovery is not None and recovery.phase.value == "human_gate"
assert recovery.cause == "human_decision_required"
assert recovery.slice_attempt == 1
assert recovery.evidence.get("matched_difficulty_rule") == "missing_handoff:nonzero_exit"
assert state.events.last_consumed_offset >= run_seq, "event was not acknowledged after durable projection"
assert not any(gate.name == f"task-blocked-owner:{run_seq}" for gate in state.gates)
assert any(
    gate.name == "tl-ordered-child-recovery-kani" and gate.status.value == "pending"
    for gate in state.gates
), "root recovery projection did not retain its pending approval gate"
assert state.slices["architecture"].status.value == "merged"
assert state.slices["kani"].status.value != "merged"
assert state.current_order == 2

root_document = json.loads((root_dir / "run.json").read_text(encoding="utf-8"))
assert root_document["slices"]["architecture"] == before["architecture_slice"]
assert root_document["slices"]["kani"]["status"] == before["kani_slice"]["status"]
assert root_document["slices"]["handoff-proof"]["status"] == "pending"
assert root_document["slices"]["kani"]["dispatch_intent_id"] == before["kani_slice"]["dispatch_intent_id"]
assert root_document["slices"]["kani"]["dispatch_invocation_id"] == before["kani_slice"]["dispatch_invocation_id"]
assert leaf_state.status.value == "blocked"
assert any(
    gate.name == "tl-dispatch-failed-issue-814-substitution-model-kani"
    and gate.status.value == "pending"
    for gate in child_state.gates
), "child human-recovery projection did not retain its pending approval gate"

def fingerprint(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()

def optional_fingerprint(path: Path) -> str | None:
    return fingerprint(path) if path.is_file() else None

for path, key in ((root_dir / "architecture/run.json", "architecture_run_sha256"),):
    assert fingerprint(path) == before[key], f"blocker replay mutated completed sibling evidence: {path}"
for path, key in ((root_dir / "architecture/action-journal.json", "architecture_journal_sha256"),):
    assert optional_fingerprint(path) == before[key], f"blocker replay mutated retained journal state: {path}"
assert optional_fingerprint(root_dir / "kani/action-journal.json") == before["kani_journal_sha256"], \
    "blocker replay rewrote the original rejected child spawn journal"

current_gate_names = {gate.name for gate in state.gates}
for gate_name in before["existing_gate_names"]:
    assert gate_name in current_gate_names, f"replay removed unrelated gate {gate_name!r}"

owner_scopes = []
for checkpoint in root_dir.glob("*/run.json"):
    child = json.loads(checkpoint.read_text(encoding="utf-8"))
    if "issue-814-substitution-model-kani" in child.get("slices", {}):
        owner_scopes.append(child.get("run_id"))
assert owner_scopes == ["kani"], f"expected unique Kani leaf ownership, got {owner_scopes!r}"

ledger = [
    json.loads(line)
    for segment in sorted((repository / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
events = [row for row in ledger if row.get("event_id") == event_id]
assert len(events) == 1 and events[0].get("type") == "agent.task_blocked"
assert events[0].get("run_id") == before["runtime_run_id"]
assert events[0].get("agent_id") == "kani"
assert events[0].get("invocation_id") is None and events[0].get("generation") is None
print("active Kani blocker projected to the child human gate before acknowledgment")
PY
}

assert_kani_blocker_acknowledged_once() {
    python3 - "$AGG_REPO" "$1" "$2" <<'PY'
import json
import sys
from pathlib import Path

repository = Path(sys.argv[1])
event_id = sys.argv[2]
run_seq = int(sys.argv[3])
root_dir = repository / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text(encoding="utf-8"))
events = [
    json.loads(line)
    for segment in sorted((repository / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
    if json.loads(line).get("event_id") == event_id
]
assert len(events) == 1 and events[0].get("type") == "agent.task_blocked"
assert root["events"]["last_consumed_offset"] >= run_seq
assert not any(gate.get("name") == f"task-blocked-owner:{run_seq}" for gate in root.get("gates", []))
PY
}

assert_init_status() {
    local status="$1"
    local log_path="$2"
    local context="$3"
    if [[ "$status" -eq 0 ]]; then
        return
    fi
    if rg -Fq 'open terminal failed: not a terminal' "$log_path"; then
        e2e_log "$context returned the known detached-terminal status after init completed"
        return
    fi
    cat "$log_path"
    e2e_fail "$context exited with status $status"
}

assert_blocked_human_gate_hold() {
    local status="$1"
    local log_path="$2"
    local controller_log_path="$3"
    [[ "$status" -ne 0 ]] \
        || e2e_fail "active blocker replay unexpectedly passed an unapproved human recovery gate"
    rg -Fq "required leaf recovery gate 'tl-dispatch-failed-issue-814-substitution-model-kani' is not approved" "$controller_log_path" \
        || { cat "$log_path" "$controller_log_path"; e2e_fail "active blocker replay did not stop at the precise pending leaf recovery gate"; }
    rg -Fq 'tl-ordered-child-recovery-kani status=pending' "$controller_log_path" \
        || { cat "$log_path" "$controller_log_path"; e2e_fail "active blocker replay omitted the pending parent recovery gate"; }
}

assert_one_live_window() {
    local role="$1"
    local count pane_dead
    count="$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_name}' | grep -Fxc "$role" || true)"
    [[ "$count" == "1" ]] || e2e_fail "repeat init did not retain exactly one $role window"
    pane_dead="$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_name} #{pane_dead}' | awk -v role="$role" '$1 == role { print $2; exit }')"
    [[ "$pane_dead" == "0" ]] || e2e_fail "repeat init returned without a live $role window"
}

wait_for_repeated_server_socket() {
    for _ in $(seq 1 200); do
        if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
        then
            return 0
        fi
        sleep 0.05
    done
    tmux capture-pane -p -t "$AGGREGATE_SESSION:Server" \
        > "$AGG_DIR/repeated-server-pane.log" 2>&1 || true
    cat "$AGG_DIR/repeated-server-pane.log"
    return 1
}

write_repeated_worker_route() {
    local harness="$1" model="$2" effort="$3"
    python3 - "$AGG_REPO/.exo/config.toml" "$harness" "$model" "$effort" <<'PY'
import re
import sys
from pathlib import Path

path, harness, model, effort = sys.argv[1:]
target = Path(path)
text = target.read_text(encoding="utf-8")
if not re.search(r'(?m)^spawn_agent_type = ".*"$', text):
    raise SystemExit("config.toml has no spawn_agent_type")
text = re.sub(
    r'(?m)^spawn_agent_type = ".*"$',
    f'spawn_agent_type = "{harness}"',
    text,
    count=1,
)
worker_model = f'worker_model = "{model}"'
if re.search(r'(?m)^worker_model = ', text):
    text = re.sub(r'(?m)^worker_model = .*$', worker_model, text, count=1)
else:
    text = re.sub(
        r'(?m)^(spawn_agent_type = ".*")$',
        lambda match: f"{match.group(1)}\n{worker_model}",
        text,
        count=1,
    )
if not re.search(r'(?m)^worker_effort_level = ', text):
    raise SystemExit("config.toml has no worker_effort_level")
text = re.sub(
    r'(?m)^worker_effort_level = .*$',
    f'worker_effort_level = "{effort}"',
    text,
    count=1,
)
target.write_text(text, encoding="utf-8")
PY
}

write_repeated_worker_policy() {
    local route="$1"
    python3 - "$AGG_REPO/.exo/harness_policy.toml" "$route" <<'PY'
import re
import sys
from pathlib import Path

path, route = sys.argv[1:]
target = Path(path)
text = target.read_text(encoding="utf-8")
block = (
    "[roles.worker]\n"
    f'allow = ["{route}"]\n'
    f'cost_rank = {{ "{route}" = 1 }}\n'
    "token_budget = 120000\n"
    f'per_harness_budget = {{ "{route}" = 80000 }}\n'
    "escalate_after_attempts = 1\n\n"
)
updated, count = re.subn(
    r'(?ms)^\[roles\.worker\]\n.*?(?=^\[|\Z)',
    block,
    text,
    count=1,
)
if count != 1:
    raise SystemExit("harness policy has no worker role")
target.write_text(updated, encoding="utf-8")
PY
}

augment_repeated_worker_capabilities() {
    python3 - "$AGG_REPO/.exo/harness_capability.toml" <<'PY'
import sys
from pathlib import Path

path = Path(sys.argv[1])
text = path.read_text(encoding="utf-8")
entries = {
    '"codex/gpt-6-luna"': '"hard"',
    '"codex/gpt-6.1-sol"': '"standard"',
    '"claude/claude-sonnet-4-5"': '"hard"',
    '"opencode/opencode-go/deepseek-v4.1-flash"': '"standard"',
}
missing = [
    f"{harness} = {level}"
    for harness, level in entries.items()
    if f"{harness} =" not in text
]
if missing:
    text = text.rstrip() + "\n" + "\n".join(missing) + "\n"
    path.write_text(text, encoding="utf-8")
PY
}

reset_repeated_session() {
    tmux new-session -d -s "${AGGREGATE_SESSION}-keepalive" "exec sleep 3600" 2>/dev/null || true
    tmux kill-session -t "$AGGREGATE_SESSION" 2>/dev/null || true
    tmux new-session -d -s "$AGGREGATE_SESSION" -n Bootstrap "exec sleep 300"
    tmux set-environment -t "$AGGREGATE_SESSION" GIT_SSH_COMMAND "$AGG_DIR/git-ssh"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_GIT_REMOTE_DIR "$AGG_REMOTE"
    tmux set-environment -t "$AGGREGATE_SESSION" PATH "$PATH"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_AGENT_LOG "$AGENT_EVENT_LOG"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_SOURCE_WORKTREE "$HANDOFF_WORKTREE"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_ROOT_ONLY_DIRTY_FILE "$ROOT_ONLY_DIRTY_FILE"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_HANDOFF_HEAD_FILE "$HANDOFF_HEAD_FILE"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_MOCK_URL "$AGG_MOCK_URL"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_MCP_SOCKET "$AGG_REPO/.exo/server.sock"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_AGG_REPO "$AGG_REPO"
    tmux set-environment -t "$AGGREGATE_SESSION" CODEX_HOME "$CODEX_HOME"
    tmux set-environment -t "$AGGREGATE_SESSION" HOME "$AGG_HOME"
}

restart_repeated_server() {
    local attempt="$1" harness="$2" model="$3" effort="$4"
    tmux send-keys -t "$AGGREGATE_SESSION:Server" C-c 2>/dev/null || true
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.05
    done
    tmux kill-window -t "$AGGREGATE_SESSION:Server" 2>/dev/null || true
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_REPEATED_ROUTE_TRANSITIONS 1
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_BLOCKED_ATTEMPT "$attempt"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_EXPECTED_AGENT_TYPE "$harness"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_EXPECTED_MODEL "$model"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_EXPECTED_EFFORT "$effort"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_REPO "$AGG_REPO"
    local command="E2E_REPEATED_ROUTE_TRANSITIONS=1 E2E_BLOCKED_ATTEMPT=$attempt E2E_EXPECTED_AGENT_TYPE=$harness E2E_EXPECTED_MODEL=$model E2E_EXPECTED_EFFORT=$effort E2E_REPO=$AGG_REPO EXOMONAD_TMUX_SESSION=$AGGREGATE_SESSION $EXOMONAD_BIN serve"
    tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$command"
    tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
    wait_for_repeated_server_socket \
        || e2e_fail "repeated-route server did not create its socket for attempt $attempt"
}

composed_target_fields() {
    python3 - "$1" <<'PY'
import json
import sys
from pathlib import Path

try:
    record = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
except (OSError, json.JSONDecodeError):
    raise SystemExit(0)
print(
    record.get("window_id", ""),
    record.get("pane_id", ""),
    record.get("pane_pid", ""),
    record.get("pane_start_ticks", ""),
    record.get("controller_epoch", ""),
    record.get("tmux_server_pid", ""),
    record.get("tmux_server_start_ticks", ""),
)
PY
}

restart_entire_aggregate_tmux_server() {
    [[ -n "${AGGREGATE_TMUX_TMPDIR:-}" ]] \
        || e2e_fail "refusing to restart tmux without this run's isolated TMUX_TMPDIR"
    [[ -z "${TMUX:-}" ]] \
        || e2e_fail "refusing to restart tmux from a shell that inherited TMUX"
    local socket
    socket="$(tmux display-message -p '#{socket_path}')" \
        || e2e_fail "could not resolve the aggregate tmux server socket before restart"
    case "$socket" in
        "$AGGREGATE_TMUX_TMPDIR"/tmux-*/*) ;;
        *) e2e_fail "refusing to kill tmux socket $socket outside this run's isolated TMUX_TMPDIR $AGGREGATE_TMUX_TMPDIR" ;;
    esac
    [[ "$socket" != /tmp/tmux-* ]] \
        || e2e_fail "refusing to kill the default tmux server socket $socket"
    e2e_log "Restarting the whole isolated tmux server at $socket"
    tmux kill-server 2>/dev/null || true
    for _ in $(seq 1 200); do
        if ! python3 - "$socket" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
        then
            break
        fi
        sleep 0.05
    done
    python3 - "$socket" <<'PY' \
        || e2e_fail "isolated tmux server at $socket still accepts connections after kill-server"
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
try:
    client.connect(sys.argv[1])
except OSError:
    raise SystemExit(0)
finally:
    client.close()
raise SystemExit(1)
PY

    # Recreate the same first window (the original bootstrap TL) so the fresh
    # server allocates the same numeric ids the recorded controller used. The
    # Server window follows, and init will create Watcher and the new TL in the
    # same order as the recorded startup.
    tmux new-session -d -s "$AGGREGATE_SESSION" -n TL "exec sleep 300"
    COMPOSED_BOOTSTRAP_WINDOW="$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_name} #{window_id}' | awk '$1 == "TL" { print $2; exit }')"
    tmux set-window-option -t "$AGGREGATE_SESSION:TL" remain-on-exit on
    tmux set-environment -t "$AGGREGATE_SESSION" GIT_SSH_COMMAND "$AGG_DIR/git-ssh"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_GIT_REMOTE_DIR "$AGG_REMOTE"
    tmux set-environment -t "$AGGREGATE_SESSION" PATH "$PATH"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_AGENT_LOG "$AGENT_EVENT_LOG"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_SOURCE_WORKTREE "$HANDOFF_WORKTREE"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_ROOT_ONLY_DIRTY_FILE "$ROOT_ONLY_DIRTY_FILE"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_HANDOFF_HEAD_FILE "$HANDOFF_HEAD_FILE"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_MOCK_URL "$AGG_MOCK_URL"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_MCP_SOCKET "$AGG_REPO/.exo/server.sock"
    tmux set-environment -t "$AGGREGATE_SESSION" E2E_AGG_REPO "$AGG_REPO"
    tmux set-environment -t "$AGGREGATE_SESSION" CODEX_HOME "$CODEX_HOME"
    tmux set-environment -t "$AGGREGATE_SESSION" HOME "$AGG_HOME"
    tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_SERVER_COMMAND"
    tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on

    # init creates the Watcher and then the controller TL window when neither
    # exists. Fill the fresh server's numeric window sequence up to the same
    # point as the recorded startup so Watcher and TL receive the recorded ids.
    # Each filler also advances the pane sequence by one, so the reused TL pane
    # id matches too.
    local old_index="${COMPOSED_OLD_WINDOW#@}" filler max_window
    [[ "$old_index" =~ ^[0-9]+$ && "$old_index" -ge 3 ]] \
        || e2e_fail "recorded controller window $COMPOSED_OLD_WINDOW cannot be reproduced on a fresh server"
    filler=2
    while (( filler < old_index - 1 )); do
        tmux new-window -d -t "$AGGREGATE_SESSION" -n "ComposedFiller$filler" "exec sleep 300"
        filler=$((filler + 1))
    done
    max_window="$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_id}' \
        | sed 's/^@//' | sort -n | tail -1)"
    [[ -n "$max_window" && $((max_window + 1)) -eq $((old_index - 1)) ]] \
        || e2e_fail "fresh tmux server window sequence is at @$((max_window + 1)); cannot reuse recorded Watcher @$((old_index - 1)) and controller $COMPOSED_OLD_WINDOW"
    wait_for_repeated_server_socket \
        || { tmux capture-pane -p -t "$AGGREGATE_SESSION:Server" > "$AGG_DIR/composed-server-pane.log" 2>&1 || true; cat "$AGG_DIR/composed-server-pane.log"; e2e_fail "fresh composed tmux server did not start its Server socket"; }
}

# Interrupt init after it has persisted the pending controller target, quiesce
# that pending startup through the supported workspace shutdown command, and
# retry. The first startup must reconcile the recorded historical controller
# whose numeric target the fresh tmux server recycled.
run_composed_failed_startup_and_retry() {
    local startup_path="$AGG_REPO/.exo/tl-loop/root/controller-startup.json"
    local pending_path="$AGG_REPO/.exo/tl-loop/root/controller-target.pending.json"
    local first_pid first_status target_window target_pane target_pid target_ticks target_epoch
    local target_server_pid target_server_ticks phase
    local retry_status=0
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/composed-interrupted-startup.log" 2>&1 &
    first_pid=$!

    for _ in $(seq 1 1200); do
        if [[ -s "$pending_path" ]]; then
            # Freeze the startup as soon as the pending target is durable so the
            # interruption point is deterministic and precedes the release fence.
            kill -STOP "$first_pid" 2>/dev/null || true
            break
        fi
        if ! kill -0 "$first_pid" 2>/dev/null; then
            wait "$first_pid" || first_status=$?
            cat "$AGG_DIR/composed-interrupted-startup.log"
            e2e_fail "init exited before persisting the pending controller target (status ${first_status:-0})"
        fi
        sleep 0.05
    done
    [[ -s "$pending_path" ]] \
        || e2e_fail "first composed startup did not persist a pending controller target within the bounded wait"
    phase="$(python3 - "$startup_path" <<'PY'
import json
import sys
from pathlib import Path

try:
    record = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
except (OSError, json.JSONDecodeError):
    print("")
else:
    print(record.get("phase", ""))
PY
)"
    read -r target_window target_pane target_pid target_ticks target_epoch target_server_pid target_server_ticks \
        < <(composed_target_fields "$pending_path")
    [[ -n "$target_window" && -n "$target_pane" && -n "$target_epoch" ]] \
        || { cat "$pending_path"; e2e_fail "pending controller target is incomplete"; }
    [[ "$target_window" == "$COMPOSED_OLD_WINDOW" && "$target_pane" == "$COMPOSED_OLD_PANE" ]] \
        || e2e_fail "fresh tmux server did not reuse the recorded controller ids: old=$COMPOSED_OLD_WINDOW/$COMPOSED_OLD_PANE new=$target_window/$target_pane"
    [[ "$target_pid" != "$COMPOSED_OLD_PANE_PID" || "$target_ticks" != "$COMPOSED_OLD_PANE_TICKS" ]] \
        || e2e_fail "reused controller target kept the historical pane process identity $target_pid/$target_ticks"
    [[ "$target_server_pid" != "$COMPOSED_OLD_SERVER_PID" || "$target_server_ticks" != "$COMPOSED_OLD_SERVER_TICKS" ]] \
        || e2e_fail "reused controller target kept the historical tmux server identity $target_server_pid/$target_server_ticks"
    [[ "$target_epoch" != "$COMPOSED_OLD_EPOCH" ]] \
        || e2e_fail "reused controller target kept the historical controller epoch $target_epoch"
    case "$phase" in
        target_created|state_reconciled|released) ;;
        *) e2e_fail "interrupted startup reached unexpected phase '$phase' with a pending target" ;;
    esac
    e2e_log "PASS: COMPOSED-2 tmux server restarted; numeric ids reused"

    # The recreated bootstrap TL existed only to advance the fresh server's
    # numeric ids to the recorded controller target. It is not a controller.
    if [[ -n "${COMPOSED_BOOTSTRAP_WINDOW:-}" ]]; then
        tmux kill-window -t "$COMPOSED_BOOTSTRAP_WINDOW" 2>/dev/null || true
    fi

    # End the interrupted startup before the release fence lets the controller
    # run. The fence and pending target must survive for the supported shutdown.
    kill -KILL "$first_pid" 2>/dev/null || true
    wait "$first_pid" 2>/dev/null || true
    [[ -s "$startup_path" && -s "$pending_path" ]] \
        || e2e_fail "interrupted startup removed its fence or pending target before shutdown"

    local shutdown_status=0
    (
        cd "$AGG_REPO"
        HOME="$AGG_HOME" "$EXOMONAD_BIN" shutdown --workspace
    ) > "$AGG_DIR/composed-failed-startup-shutdown.log" 2>&1 || shutdown_status=$?
    [[ "$shutdown_status" == "0" ]] \
        || { cat "$AGG_DIR/composed-failed-startup-shutdown.log"; e2e_fail "supported workspace shutdown did not quiesce the interrupted pending startup"; }
    python3 - "$AGG_REPO" "$target_window" "$target_pane" "$target_epoch" <<'PY' \
        || e2e_fail "workspace shutdown did not record the interrupted pending target"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
window, pane, epoch = sys.argv[2:]
target = json.loads((repo / ".exo/tl-loop/root/controller-target.pending.json").read_text(encoding="utf-8"))
shutdown = json.loads((repo / ".exo/controller-lifecycle/workspace-shutdown.json").read_text(encoding="utf-8"))
assert shutdown["phase"] == "complete"
assert shutdown["target"]["controller_epoch"] == epoch
assert shutdown["target"]["window_id"] == window
assert shutdown["target"]["pane_id"] == pane
assert target["controller_epoch"] == epoch
PY
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "workspace shutdown did not retire the Server before the retry"
    COMPOSED_PENDING_PANE_ALIVE="$(tmux list-panes -s -t "$AGGREGATE_SESSION" \
        -F '#{pane_id} #{pane_dead}' | awk -v pane="$target_pane" '$1 == pane && $2 == "0" { print "yes" }')"
    [[ -z "$COMPOSED_PENDING_PANE_ALIVE" ]] \
        || e2e_fail "workspace shutdown left the interrupted pending controller pane $target_pane live"

    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init-after-terminal-approval.log" 2>&1 || retry_status=$?
    COMPOSED_RETRY_STATUS="$retry_status"
    assert_init_status "$retry_status" "$AGG_DIR/init-after-terminal-approval.log" \
        "composed retry init --continue after quiescing a failed startup"
    for _ in $(seq 1 200); do
        [[ ! -e "$startup_path" && ! -e "$pending_path" ]] && break
        sleep 0.05
    done
    [[ ! -e "$startup_path" && ! -e "$pending_path" ]] \
        || e2e_fail "successful retry kept the interrupted startup fence or pending target"
    local retry_epoch
    retry_epoch="$(composed_target_fields "$AGG_REPO/.exo/tl-loop/root/controller-target.json" | awk '{ print $5 }')"
    [[ -n "$retry_epoch" && "$retry_epoch" != "$target_epoch" ]] \
        || e2e_fail "retry startup did not advance the controller epoch past the interrupted target"
    e2e_log "PASS: COMPOSED-3 failed startup shut down through the supported command and retried"
}

# Wait for the one accepted Luna/xhigh worker, then prove its route in the
# outgoing request, the generated runtime configuration and the durable owner
# record.
assert_composed_luna_worker() {
    local state=""
    for _ in $(seq 1 1200); do
        state="$(python3 - "$AGG_REPO" "$AGENT_EVENT_LOG" "$AGG_DIR/preexisting-opencode-owner.json" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
agent_log = Path(sys.argv[2])
baseline = json.loads(Path(sys.argv[3]).read_text(encoding="utf-8"))
root_dir = repo / ".exo/tl-loop/root"
try:
    child = json.loads((root_dir / "kani/run.json").read_text(encoding="utf-8"))
    owner = json.loads((Path(baseline["owner_dir"]) / "invocation.json").read_text(encoding="utf-8"))
except (OSError, json.JSONDecodeError):
    print("waiting checkpoint=unavailable")
    raise SystemExit(0)
leaf = child.get("slices", {}).get("issue-814-substitution-model-kani", {})
try:
    journal = json.loads((root_dir / "kani/action-journal.json").read_text(encoding="utf-8"))
except (OSError, json.JSONDecodeError):
    journal = []
resumes = [
    row for row in journal
    if row.get("operation") == "resume_blocked_leaf"
    and row.get("target") == "issue-814-substitution-model-kani"
    and row.get("status") == "confirmed"
]
current = resumes[-1] if resumes else {}
result = (current.get("result") or {}).get("result") or {}
invocation = result.get("invocation") or {}
arguments = current.get("arguments") or {}
route = invocation.get("role_route") or {}
role_route = owner.get("role_route") or {}
try:
    events = [json.loads(line) for line in agent_log.read_text(encoding="utf-8").splitlines()]
except (OSError, json.JSONDecodeError):
    events = []
ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
launch_rows = [
    row for row in ledger
    if row.get("type") == "agent.spawned"
    and row.get("data", {}).get("invocation_id") == owner.get("invocation_id")
]
worker_starts = [row for row in events if row.get("event") == "recovery_worker_started"]
ready = (
    len(worker_starts) == 1
    and len(launch_rows) == 1
    and leaf.get("dispatch_last_boundary") == "agent.spawned"
    and owner.get("runtime") == "codex"
    and owner.get("model") == "gpt-6-luna"
    and owner.get("effort") == "xhigh"
    and owner.get("generation", 0) >= 3
    and leaf.get("dispatch_invocation_id") == owner.get("invocation_id")
    and leaf.get("dispatch_agent_id") == baseline["owner_agent_name"]
    and invocation.get("invocation_id") == owner.get("invocation_id")
    and arguments.get("desired_harness") == "codex/gpt-6-luna"
    and arguments.get("desired_model") == "gpt-6-luna"
    and arguments.get("desired_effort") == "xhigh"
    and route.get("harness") == "codex/gpt-6-luna"
    and route.get("model") == "gpt-6-luna"
    and route.get("effort") == "xhigh"
    and role_route == route
)
print("ready" if ready else "waiting worker=%s/%s/%s resumes=%s" % (
    owner.get("runtime"), owner.get("model"), owner.get("effort"),
    len(resumes),
))
PY
)"
        [[ "$state" == "ready" ]] && break
        sleep 0.1
    done
    [[ "$state" == "ready" ]] \
        || { cat "$AGG_REPO/.exo/tl-loop/root/controller-output.log" 2>/dev/null || true; e2e_fail "composed run did not reach exactly one accepted Luna/xhigh worker: '$state'"; }

    python3 - "$AGG_REPO" "$AGENT_EVENT_LOG" "$AGG_DIR/preexisting-opencode-owner.json" <<'PY' \
        || e2e_fail "composed worker route differs across request, runtime config, shim argv and durable records"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
agent_log = Path(sys.argv[2])
baseline = json.loads(Path(sys.argv[3]).read_text(encoding="utf-8"))
root_dir = repo / ".exo/tl-loop/root"
child = json.loads((root_dir / "kani/run.json").read_text(encoding="utf-8"))
leaf = child["slices"]["issue-814-substitution-model-kani"]
owner = json.loads((Path(baseline["owner_dir"]) / "invocation.json").read_text(encoding="utf-8"))
journal = json.loads((root_dir / "kani/action-journal.json").read_text(encoding="utf-8"))
resumes = [
    row for row in journal
    if row.get("operation") == "resume_blocked_leaf"
    and row.get("target") == "issue-814-substitution-model-kani"
    and row.get("status") == "confirmed"
]
assert len(resumes) == 2, f"expected the retained Sol successor plus one Luna resume, found {len(resumes)}"
historical = resumes[0]
historical_result = historical["result"]["result"]
historical_agent = historical_result["agent"]
historical_invocation = historical_result["invocation"]
assert historical["result"]["success"] is True
assert historical_result["success"] is True
# The saved historical result is the genuine pre-launch-row projection: the
# old host never wrote owner/scope/intent/route fields, so the actual Sol/xhigh
# outcome is proven only by the durable invocation/identity lineage that the
# fixture records before registry rotation.
modern_response_fields = {
    "id", "agent_id", "issue", "intent_id", "model", "effort",
    "generation", "prior_invocation_id", "role_route",
}
assert not set(historical_agent) & modern_response_fields, historical_agent
assert not set(historical_invocation) & modern_response_fields, historical_invocation
assert historical_invocation["invocation_id"] == "f285efc5-4b0d-4a42-bcf8-c50a329f4a1d"
historical_baseline = baseline["historical_wrong_route_successor"]
assert historical_baseline["response"] == historical_result
assert historical_baseline["invocation"]["runtime"] == "codex"
assert historical_baseline["invocation"]["model"] == "gpt-6.1-sol"
assert historical_baseline["invocation"]["effort"] == "xhigh"
assert historical_baseline["invocation"]["generation"] == 2
assert historical_baseline["invocation"]["prior_invocation_id"] == "f4460477-40bf-4824-941b-dcc3d0ebc9a1"
current = resumes[-1]
arguments = current["arguments"]
result = current["result"]["result"]
invocation = result["invocation"]
assert arguments["desired_harness"] == "codex/gpt-6-luna"
assert arguments["desired_model"] == "gpt-6-luna"
assert arguments["desired_effort"] == "xhigh"
assert arguments["prior_runtime"] == "codex"
assert arguments["prior_model"] == "gpt-6.1-sol"
assert arguments["prior_effort"] == "xhigh"
assert arguments["expected_invocation_id"] == historical_invocation["invocation_id"]
assert invocation["invocation_id"] == owner["invocation_id"]
assert owner["generation"] == 3
assert owner["runtime"] == "codex"
assert owner["model"] == "gpt-6-luna"
assert owner["effort"] == "xhigh"
route = invocation["role_route"]
assert route["role"] == "worker"
assert route["harness"] == "codex/gpt-6-luna"
assert route["model"] == "gpt-6-luna"
assert route["effort"] == "xhigh"
assert owner["role_route"] == route
assert result["agent"]["role_route"] == route
assert result["invocation"]["role_route"] == route
init_records = [
    json.loads(line)
    for line in (repo / ".exo/logs/init.jsonl").read_text(encoding="utf-8").splitlines()
    if line.strip()
]
resolved = [
    row["resolved"] for row in init_records
    if isinstance(row.get("resolved"), dict)
    and row["resolved"].get("role_route_config_fingerprint")
]
assert resolved, "generated runtime configuration was not recorded"
latest = resolved[-1]
assert latest["spawn_agent_type"] == "codex"
assert latest["worker_effort"]["level"] == "xhigh"
assert latest["reviewer_model"] == "gpt-6.1-sol"
assert latest["reviewer_effort"]["level"] == "medium"
events = [json.loads(line) for line in agent_log.read_text(encoding="utf-8").splitlines()]
worker_starts = [row for row in events if row.get("event") == "recovery_worker_started"]
assert len(worker_starts) == 1
ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
launch_rows = [
    row for row in ledger
    if row.get("type") == "agent.spawned"
    and row.get("data", {}).get("invocation_id") == owner["invocation_id"]
]
assert len(launch_rows) == 1, f"expected one host launch row for the resumed worker, found {len(launch_rows)}"
assert leaf.get("dispatch_last_boundary") == "agent.spawned"
worker = worker_starts[0]
assert worker["model"].split("#", 1)[0] == "gpt-6-luna"
assert worker["effort"] == "xhigh"
reviews = [row for row in events if row.get("event") == "reviewer_approved"]
assert all(row.get("model") == "gpt-6.1-sol" and row.get("effort") == "medium" for row in reviews)
print(json.dumps({"worker_invocation": owner["invocation_id"], "generation": owner["generation"]}))
PY
    e2e_log "PASS: COMPOSED-4 exactly one accepted Luna xhigh worker; Sol medium TL/reviewer"
}

# Shut down while the accepted worker is outstanding, continue again, and prove
# the child controller restarts while adopting the same worker invocation once.
assert_composed_shutdown_continue() {
    local before="$AGG_DIR/composed-effects-before-continue.json"
    python3 - "$AGG_REPO" "$AGENT_EVENT_LOG" "$AGG_REPO/.exo/agents/kani/invocation.json" "$before" <<'PY' \
        || e2e_fail "could not capture the pre-continuation worker and effect identities"
import json
import sys
from pathlib import Path

repo, agent_log, controller_path, output = map(Path, sys.argv[1:])
root_dir = repo / ".exo/tl-loop/root"
child = json.loads((root_dir / "kani/run.json").read_text(encoding="utf-8"))
leaf = child["slices"]["issue-814-substitution-model-kani"]
controller = json.loads(controller_path.read_text(encoding="utf-8"))
try:
    events = [json.loads(line) for line in agent_log.read_text(encoding="utf-8").splitlines()]
except (OSError, json.JSONDecodeError):
    events = []
ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
dispatch = [
    row for row in ledger
    if row.get("type") in {"tl.dispatch_intended", "tl.spawn_requested", "tl.spawn_request_accepted", "tl.dispatch_confirmed"}
    and row.get("data", {}).get("slice_id") == "issue-814-substitution-model-kani"
]
try:
    published_heads = json.loads(
        (repo / ".exo/published-heads.json").read_text(encoding="utf-8")
    ).get("heads", [])
except (OSError, json.JSONDecodeError):
    published_heads = []
publications = sum(
    isinstance(row, dict)
    and row.get("slice_id") == "issue-814-substitution-model-kani"
    for row in published_heads
)
journal = json.loads((root_dir / "kani/action-journal.json").read_text(encoding="utf-8"))
resumes = [
    row for row in journal
    if row.get("operation") == "resume_blocked_leaf"
    and row.get("target") == "issue-814-substitution-model-kani"
    and row.get("status") == "confirmed"
]
output.write_text(json.dumps({
    "controller_invocation_id": controller["invocation_id"],
    "controller_generation": controller["generation"],
    "worker_invocation_id": leaf["dispatch_invocation_id"],
    "leaf_pr_number": leaf.get("pr_number"),
    "leaf_head_sha": (leaf.get("publication") or {}).get("head_sha"),
    "resume_count": len(resumes),
    "worker_starts": sum(row.get("event") == "recovery_worker_started" for row in events),
    "worker_prs": sum(row.get("event") == "recovery_worker_filed_pr" for row in events),
    "reviewer_approvals": sum(row.get("event") == "reviewer_approved" for row in events),
    "publications": publications,
    "dispatch_event_ids": [row.get("event_id") for row in dispatch],
}, sort_keys=True) + "\n", encoding="utf-8")
PY

    local shutdown_status=0
    (
        cd "$AGG_REPO"
        HOME="$AGG_HOME" "$EXOMONAD_BIN" shutdown --workspace
    ) > "$AGG_DIR/composed-worker-shutdown.log" 2>&1 || shutdown_status=$?
    [[ "$shutdown_status" == "0" ]] \
        || { cat "$AGG_DIR/composed-worker-shutdown.log"; e2e_fail "workspace shutdown did not quiesce the controller with an outstanding accepted worker"; }
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "workspace shutdown with an outstanding worker did not retire the Server"

    local continue_status=0
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/composed-worker-continue.log" 2>&1 || continue_status=$?
    COMPOSED_CONTINUE_STATUS="$continue_status"
    assert_init_status "$continue_status" "$AGG_DIR/composed-worker-continue.log" \
        "composed init --continue after shutting down with an accepted worker"

    local resumed=""
    for _ in $(seq 1 1200); do
        resumed="$(python3 - "$AGG_REPO" "$before" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
before = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))
try:
    controller = json.loads((repo / ".exo/agents/kani/invocation.json").read_text(encoding="utf-8"))
    child = json.loads((repo / ".exo/tl-loop/root/kani/run.json").read_text(encoding="utf-8"))
except (OSError, json.JSONDecodeError):
    print("waiting checkpoint=unavailable")
    raise SystemExit(0)
leaf = child.get("slices", {}).get("issue-814-substitution-model-kani", {})
ready = (
    controller.get("invocation_id") != before["controller_invocation_id"]
    and controller.get("generation", 0) == before["controller_generation"] + 1
    and controller.get("prior_invocation_id") == before["controller_invocation_id"]
    and leaf.get("dispatch_invocation_id") == before["worker_invocation_id"]
)
print("ready" if ready else "waiting controller=%s/%s leaf=%s" % (
    controller.get("generation"), controller.get("invocation_id"),
    leaf.get("dispatch_invocation_id"),
))
PY
)"
        [[ "$resumed" == "ready" ]] && break
        sleep 0.1
    done
    [[ "$resumed" == "ready" ]] \
        || { cat "$AGG_REPO/.exo/tl-loop/root/controller-output.log" 2>/dev/null || true; e2e_fail "continued root did not restart the child controller and adopt the same worker: '$resumed'"; }

    local summary
    summary="$(python3 - "$AGG_REPO" "$AGENT_EVENT_LOG" "$before" <<'PY'
import json
import sys
from pathlib import Path

repo, agent_log, before_path = Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3])
before = json.loads(before_path.read_text(encoding="utf-8"))
root_dir = repo / ".exo/tl-loop/root"
child = json.loads((root_dir / "kani/run.json").read_text(encoding="utf-8"))
leaf = child["slices"]["issue-814-substitution-model-kani"]
controller = json.loads((repo / ".exo/agents/kani/invocation.json").read_text(encoding="utf-8"))
events = [json.loads(line) for line in agent_log.read_text(encoding="utf-8").splitlines()]
ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
dispatch = [
    row for row in ledger
    if row.get("type") in {"tl.dispatch_intended", "tl.spawn_requested", "tl.spawn_request_accepted", "tl.dispatch_confirmed"}
    and row.get("data", {}).get("slice_id") == "issue-814-substitution-model-kani"
]
try:
    published_heads = json.loads(
        (repo / ".exo/published-heads.json").read_text(encoding="utf-8")
    ).get("heads", [])
except (OSError, json.JSONDecodeError):
    published_heads = []
publications = sum(
    isinstance(row, dict)
    and row.get("slice_id") == "issue-814-substitution-model-kani"
    for row in published_heads
)
journal = json.loads((root_dir / "kani/action-journal.json").read_text(encoding="utf-8"))
resumes = [
    row for row in journal
    if row.get("operation") == "resume_blocked_leaf"
    and row.get("target") == "issue-814-substitution-model-kani"
    and row.get("status") == "confirmed"
]
assert controller["invocation_id"] != before["controller_invocation_id"]
assert controller["generation"] == before["controller_generation"] + 1
assert controller["prior_invocation_id"] == before["controller_invocation_id"]
assert controller["trigger"] == "controller_restart"
assert leaf["dispatch_invocation_id"] == before["worker_invocation_id"]
assert leaf.get("pr_number") == before["leaf_pr_number"]
assert (leaf.get("publication") or {}).get("head_sha") == before["leaf_head_sha"]
assert len(resumes) == before["resume_count"]
assert sum(row.get("event") == "recovery_worker_started" for row in events) == before["worker_starts"]
# The already-accepted worker may complete its single publication after the
# continuation. That is the same invocation finishing, never a second worker.
worker_prs = sum(row.get("event") == "recovery_worker_filed_pr" for row in events)
assert worker_prs in {before["worker_prs"], before["worker_prs"] + 1}
assert worker_prs <= 1
assert [row.get("event_id") for row in dispatch] == before["dispatch_event_ids"]
assert before["publications"] <= publications <= before["publications"] + 1
assert publications <= 1
review_head = before["leaf_head_sha"]
if review_head is not None:
    matching_reviews = [
        row for row in events
        if row.get("event") == "reviewer_approved"
        and row.get("pr_number") == before["leaf_pr_number"]
        and row.get("head_sha") == review_head
    ]
    assert len(matching_reviews) <= 1, "continuation duplicated the exact-head reviewer approval"
controller_events = [
    json.loads(line)
    for line in (repo / ".exo/events/kani.jsonl").read_text(encoding="utf-8").splitlines()
]
controller_restarts = sum(
    row.get("type") == "agent.invocation.started"
    and row.get("data", {}).get("trigger") == "controller_restart"
    for row in controller_events
)
print(json.dumps({
    "controller_invocation": controller["invocation_id"],
    "controller_generation": controller["generation"],
    "controller_restarts": controller_restarts,
    "worker_invocation": leaf["dispatch_invocation_id"],
}))
PY
)" || e2e_fail "shutdown/continue duplicated or rewrote worker, PR, review, successor or dispatch effects"
    printf '%s\n' "$summary"
    COMPOSED_CONTROLLER_INVOCATION_ID="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["controller_invocation"])' <<< "$summary")"
    COMPOSED_CONTROLLER_GENERATION="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["controller_generation"])' <<< "$summary")"
    COMPOSED_CONTROLLER_RESTARTS="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["controller_restarts"])' <<< "$summary")"
    e2e_log "PASS: COMPOSED-5 shutdown and continue again; child controller resumed; same worker adopted"
}

run_repeated_route_transitions() {
    local specs=(
        "codex|gpt-6-luna|xhigh"
        "codex|gpt-6.1-sol|xhigh"
        "codex|gpt-6-luna|high"
        "claude|claude-sonnet-4-5|high"
        "opencode|opencode-go/deepseek-v4.1-flash|high"
        "codex|gpt-6-luna|xhigh"
    )
    local expected="$AGG_DIR/repeated-routes.json"
    python3 - "$expected" "${specs[@]}" <<'PY'
import json
import sys
from pathlib import Path

output = Path(sys.argv[1])
routes = []
for spec in sys.argv[2:]:
    harness, model, effort = spec.split("|", 2)
    routes.append(
        {
            "harness": f"{harness}/{model}",
            "agent_type": harness,
            "model": model,
            "effort": effort,
        }
    )
output.write_text(json.dumps(routes, sort_keys=True, indent=2) + "\n", encoding="utf-8")
PY
    install -m 0755 "$SCRIPT_DIR/fake-codex.sh" "$FAKE_CODEX_BIN/claude"
    install -m 0755 "$SCRIPT_DIR/fake-codex.sh" "$FAKE_CODEX_BIN/opencode"
    augment_repeated_worker_capabilities
    python3 "$SCRIPT_DIR/configured-owner-resume.py" bind-child-controller \
        --repo "$AGG_REPO" > "$AGG_DIR/repeated-child-binding.log" 2>&1 \
        || { cat "$AGG_DIR/repeated-child-binding.log"; e2e_fail "could not bind the seeded parent to the live Kani controller"; }
    local cycle=0 spec harness model effort attempt init_pid init_status
    for spec in "${specs[@]}"; do
        cycle=$((cycle + 1))
        IFS='|' read -r harness model effort <<< "$spec"
        attempt=$((cycle + 1))
        write_repeated_worker_route "$harness" "$model" "$effort"
        write_repeated_worker_policy "$harness/$model"
        python3 "$SCRIPT_DIR/configured-owner-resume.py" reset-child-controller             --repo "$AGG_REPO" > "$AGG_DIR/repeated-cycle-$cycle-child-reset.log" 2>&1 \
            || { cat "$AGG_DIR/repeated-cycle-$cycle-child-reset.log"; e2e_fail "could not reopen the disposable child controller dispatch"; }
        restart_repeated_server "$attempt" "$harness" "$model" "$effort"
        HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
            "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
            > "$AGG_DIR/repeated-cycle-$cycle-init.log" 2>&1 &
        init_pid=$!
        local started=""
        for _ in $(seq 1 1200); do
            python3 "$SCRIPT_DIR/configured-owner-resume.py" bind-child-controller \
                --repo "$AGG_REPO" > "$AGG_DIR/repeated-cycle-$cycle-child-binding.log" 2>&1 || true
            started="$(python3 - "$E2E_AGENT_LOG" "$attempt" <<'PY'
import json
import sys
from pathlib import Path

path, attempt = Path(sys.argv[1]), int(sys.argv[2])
try:
    rows = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
except (OSError, json.JSONDecodeError):
    rows = []
print("yes" if any(
    row.get("event") == "repeated_route_worker_started" and row.get("attempt") == attempt
    for row in rows
) else "")
PY
)"
            [[ "$started" == "yes" ]] && break
            if ! kill -0 "$init_pid" 2>/dev/null; then
                wait "$init_pid" || init_status=$?
                [[ "$init_status" == "0" || "$init_status" == "1" ]]                     || { cat "$AGG_DIR/repeated-cycle-$cycle-init.log"; e2e_fail "repeated transition $cycle init exited with status $init_status"; }
                # A detached non-TTY init returns after handing the controller
                # to tmux; the controller keeps running and launches the shim.
            fi
            sleep 0.05
        done
        [[ "$started" == "yes" ]] \
            || e2e_fail "repeated transition $cycle did not launch its directed worker shim"
        local terminal=""
        for _ in $(seq 1 1200); do
            terminal="$(python3 - "$AGG_DIR/preexisting-opencode-owner.json" "$attempt" <<'PY'
import json
import sys
from pathlib import Path

baseline = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
attempt = int(sys.argv[2])
try:
    current = json.loads((Path(baseline["owner_dir"]) / "invocation.json").read_text())
except (OSError, json.JSONDecodeError):
    print("waiting")
    raise SystemExit(0)
ready = (
    current.get("status") == "exited"
    and current.get("exit_code") == 0
    and current.get("exit_classification") == "one_shot_complete"
    and current.get("generation") == attempt + 1
    and current.get("pr_number") is None
)
print("ready" if ready else f"waiting {current.get('status')}/{current.get('generation')}")
PY
)"
            [[ "$terminal" == "ready" ]] && break
            sleep 0.05
        done
        [[ "$terminal" == "ready" ]] \
            || e2e_fail "repeated transition $cycle did not finish as one terminal no-PR successor: $terminal"
        local binding=""
        for _ in $(seq 1 600); do
            python3 "$SCRIPT_DIR/configured-owner-resume.py" bind-child-controller \
                --repo "$AGG_REPO" > "$AGG_DIR/repeated-cycle-$cycle-child-binding.log" 2>&1 || true
            binding="$(python3 - "$AGG_REPO" <<'PYBIND'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
controller = json.loads((repo / ".exo/agents/kani/invocation.json").read_text())
slice_state = root["slices"]["kani"]
ready = (
    slice_state.get("dispatch_invocation_id") == controller.get("invocation_id")
    and slice_state.get("dispatch_generation") == controller.get("generation")
)
print("ready" if ready else "waiting")
PYBIND
)"
            [[ "$binding" == "ready" ]] && break
            sleep 0.05
        done
        [[ "$binding" == "ready" ]] \
            || e2e_fail "repeated transition $cycle parent/child invocation binding did not settle before shutdown"
        (
            cd "$AGG_REPO"
            HOME="$AGG_HOME" "$EXOMONAD_BIN" shutdown --workspace
        ) > "$AGG_DIR/repeated-cycle-$cycle-shutdown.log" 2>&1 \
            || { cat "$AGG_DIR/repeated-cycle-$cycle-shutdown.log"; e2e_fail "repeated transition $cycle workspace shutdown failed"; }
        for _ in $(seq 1 100); do
            [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
            sleep 0.05
        done
        local settled=""
        for _ in $(seq 1 600); do
            settled="$(python3 - "$AGG_REPO" <<'PYTERMINAL'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
try:
    root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
    controller = json.loads((repo / ".exo/agents/kani/invocation.json").read_text())
except (OSError, json.JSONDecodeError):
    print("waiting")
    raise SystemExit(0)
slice_state = root["slices"]["kani"]
ready = (
    controller.get("status") in {"exited", "failed", "killed"}
    and slice_state.get("dispatch_invocation_id") == controller.get("invocation_id")
    and slice_state.get("dispatch_generation") == controller.get("generation")
)
print("ready" if ready else "waiting")
PYTERMINAL
)"
            [[ "$settled" == "ready" ]] && break
            sleep 0.05
        done
        [[ "$settled" == "ready" ]] \
            || e2e_fail "repeated transition $cycle controller did not settle to an exact terminal binding before the next init"
        REPEATED_CONTROLLER_WINDOW="$(python3 - "$AGG_REPO/.exo/tl-loop/root/controller-target.json" <<'PYTARGET'
import json
import sys
from pathlib import Path

try:
    print(json.loads(Path(sys.argv[1]).read_text()).get("window_id", ""))
except (OSError, json.JSONDecodeError):
    print("")
PYTARGET
)"
        if [[ -n "$REPEATED_CONTROLLER_WINDOW" ]]; then
            tmux kill-window -t "$AGGREGATE_SESSION:$REPEATED_CONTROLLER_WINDOW" 2>/dev/null || true
        fi
        init_status=0
        wait "$init_pid" || init_status=$?
        [[ "$init_status" == "0" || "$init_status" == "1" || "$init_status" == "130" || "$init_status" == "143" ]] \
            || { cat "$AGG_DIR/repeated-cycle-$cycle-init.log"; e2e_fail "repeated transition $cycle init ended with status $init_status"; }
        python3 - "$AGG_REPO" "$AGG_DIR/preexisting-opencode-owner.json" "$cycle" "$harness" "$model" "$effort" "$attempt" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
baseline = json.loads(Path(sys.argv[2]).read_text())
cycle = int(sys.argv[3])
harness, model, effort, attempt = sys.argv[4], sys.argv[5], sys.argv[6], int(sys.argv[7])
journal = json.loads(
    (repo / ".exo/tl-loop/root/kani/action-journal.json").read_text()
)
entries = [
    row for row in journal
    if row.get("operation") == "resume_blocked_leaf"
    and row.get("target") == "issue-814-substitution-model-kani"
]
if len(entries) != cycle + 1:
    raise SystemExit(f"cycle {cycle}: expected {cycle + 1} resume actions, found {len(entries)}")
entry = entries[-1]
if entry.get("status") != "confirmed":
    raise SystemExit(f"cycle {cycle}: last resume action is {entry.get('status')}")
arguments = entry.get("arguments") or {}
invocation = ((entry.get("result") or {}).get("result") or {}).get("invocation") or {}
route_receipt = invocation.get("role_route") or (entry.get("result") or {}).get("result", {}).get("agent", {}).get("role_route") or {}
if (
    arguments.get("desired_harness") != f"{harness}/{model}"
    or arguments.get("desired_model") != model
    or arguments.get("desired_effort") != effort
    or invocation.get("runtime") != harness
    or route_receipt.get("model") != model
    or route_receipt.get("effort") != effort
):
    raise SystemExit(f"cycle {cycle}: launched route does not match the directed route")
owner = json.loads((Path(baseline["owner_dir"]) / "invocation.json").read_text())
if owner.get("invocation_id") != invocation.get("invocation_id"):
    raise SystemExit(f"cycle {cycle}: owner did not adopt the confirmed successor")
print(f"cycle {cycle}: {harness}/{model}/{effort} invocation={owner['invocation_id']} generation={owner['generation']}")
PY
    done
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-repeated \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/preexisting-opencode-owner.json" \
        --expected "$expected" \
        > "$AGG_DIR/repeated-routes-verify.json" \
        || { cat "$AGG_DIR/repeated-routes-verify.json"; e2e_fail "repeated-route continuation history did not verify"; }
    e2e_log "PASS: compiled init executed repeated A/model-only/effort-only/Claude/OpenCode/A transitions with one linked successor per intent"
    exit 0
}

run_init_with_interrupted_handoff() {
    local startup_path="$AGG_REPO/.exo/tl-loop/root/controller-startup.json"
    local first_pid first_status phase target window pane pane_pid epoch worker worker_index controller_index
    local second_pid second_status
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init-interrupted-handoff.log" 2>&1 &
    first_pid=$!

    target=""
    for _ in $(seq 1 300); do
        if [[ -s "$startup_path" ]]; then
            target="$(python3 - "$startup_path" <<'PY'
import json
import sys
from pathlib import Path

intent = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
target = intent.get("target")
if target and intent.get("phase") in {"target_created", "state_reconciled", "released"}:
    print(" ".join((
        target["window_id"], target["pane_id"], str(target["pane_pid"]),
        intent["controller_epoch"],
    )))
PY
)"
            [[ -n "$target" ]] && break
        fi
        if ! kill -0 "$first_pid" 2>/dev/null; then
            wait "$first_pid" || first_status=$?
            cat "$AGG_DIR/init-interrupted-handoff.log"
            e2e_fail "init exited before the controller startup target was persisted (status ${first_status:-0})"
        fi
        sleep 0.05
    done
    [[ -n "$target" ]] || e2e_fail "init did not persist a controller startup target within the bounded wait"
    read -r window pane pane_pid epoch <<< "$target"

    worker="$(tmux split-window -b -d -P -F '#{pane_id}' -t "$pane" -c "$AGG_REPO" 'sleep 300')"
    [[ -n "$worker" && "$worker" != "$pane" ]] || e2e_fail "shared TL worker pane was not created"
    controller_index="$(tmux display-message -p -t "$pane" '#{pane_index}')"
    worker_index="$(tmux display-message -p -t "$worker" '#{pane_index}')"
    [[ "$worker_index" == "0" && "$controller_index" != "0" ]] \
        || e2e_fail "shared-pane fixture did not place the worker before the exact controller pane"
    tmux select-pane -t "$worker"
    tmux rename-window -t "$window" "Shared TL"
    kill -STOP "$pane_pid"

    phase=""
    for _ in $(seq 1 300); do
        phase="$(python3 - "$startup_path" <<'PY'
import json
import sys
from pathlib import Path

print(json.loads(Path(sys.argv[1]).read_text(encoding="utf-8")).get("phase", ""))
PY
        )"
        [[ "$phase" == "released" ]] && break
        if ! kill -0 "$first_pid" 2>/dev/null; then
            wait "$first_pid" || first_status=$?
            cat "$AGG_DIR/init-interrupted-handoff.log"
            e2e_fail "init exited before the startup release fence was persisted (status ${first_status:-0})"
        fi
        sleep 0.05
    done
    [[ "$phase" == "released" ]] || e2e_fail "startup did not reach the released handoff phase"
    kill -KILL "$first_pid"
    wait "$first_pid" || first_status=$?
    [[ -s "$startup_path" ]] || e2e_fail "interrupted init removed the startup intent before ownership commit"

    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init.log" 2>&1 &
    second_pid=$!
    sleep 0.5
    if ! kill -0 "$second_pid" 2>/dev/null; then
        wait "$second_pid" || second_status=$?
        cat "$AGG_DIR/init.log"
        e2e_fail "startup recovery did not wait for the exact gated controller target (status ${second_status:-0})"
    fi
    kill -CONT "$pane_pid"
    second_status=0
    wait "$second_pid" || second_status=$?
    AGG_INIT_STATUS="$second_status"

    python3 - "$AGG_REPO" "$window" "$pane" "$pane_pid" "$epoch" "$worker" <<'PY'
import json
import subprocess
import sys
from pathlib import Path

repo = Path(sys.argv[1])
window, pane, pane_pid, epoch, worker = sys.argv[2:]
owner = json.loads((repo / ".exo/tl-loop/root/controller-target.json").read_text())
assert owner["window_id"] == window and owner["pane_id"] == pane
assert str(owner["pane_pid"]) == pane_pid and owner["controller_epoch"] == epoch
assert not (repo / ".exo/tl-loop/root/controller-startup.json").exists()
assert not (repo / ".exo/tl-loop/root/controller-target.pending.json").exists()
assert subprocess.run(["tmux", "display-message", "-p", "-t", worker, "#{pane_id}"],
                      check=True, capture_output=True, text=True).stdout.strip() == worker
assert subprocess.run(["tmux", "display-message", "-p", "-t", window, "#{pane_id}"],
                      check=True, capture_output=True, text=True).stdout.strip() == worker
print(json.dumps({"controller_window": window, "controller_pane": pane,
                  "worker_pane": worker, "epoch": epoch, "handoff": "reconciled"}))
PY
    e2e_log "PASS: init recovered the interrupted released handoff to the same exact controller pane while preserving selected worker pane $worker"
}

capture_local_edit_state() {
    python3 - "$AGG_REPO" <<'PY'
import hashlib
import json
import subprocess
import sys
from pathlib import Path

repo = Path(sys.argv[1])
def git(*args: str) -> bytes:
    return subprocess.run(
        ["git", "-C", str(repo), *args], check=True, capture_output=True
    ).stdout

status = git("status", "--porcelain", "--untracked-files=all").decode()
expected_status = (
    "M  .exo/harness_policy.toml",
    "M  .exo/tracked-runtime-policy.toml",
    "M  preserved-staged.txt",
    " M CHANGELOG.md",
    " M preserved-unstaged.txt",
    " D preserved-deleted.txt",
    "?? preserved-untracked.txt",
    "?? .exo/config.toml",
)
for row in expected_status:
    assert row in status, f"expected dirty path {row!r} in:\n{status}"
print(json.dumps({
    "status": status,
    "staged_diff_sha256": hashlib.sha256(git("diff", "--cached", "--binary")).hexdigest(),
    "unstaged_diff_sha256": hashlib.sha256(git("diff", "--binary")).hexdigest(),
    "untracked_sha256": hashlib.sha256((repo / "preserved-untracked.txt").read_bytes()).hexdigest(),
    "ignored_untracked_sha256": hashlib.sha256(
        (repo / ".exo/e2e-runtime-ignored-untracked/runtime-state.txt").read_bytes()
    ).hexdigest(),
}, sort_keys=True))
PY
}

capture_index_and_worktree_bytes() {
    python3 - "$AGG_REPO" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
paths = [
    repo / ".git/index",
    repo / "preserved-staged.txt",
    repo / "preserved-unstaged.txt",
    repo / "preserved-untracked.txt",
    repo / "preserved-deleted.txt",
    repo / "CHANGELOG.md",
    repo / ".exo/harness_policy.toml",
    repo / ".exo/tracked-runtime-policy.toml",
    repo / ".exo/config.toml",
    repo / ".exo/e2e-runtime-ignored-untracked/runtime-state.txt",
]
print(json.dumps({
    str(path.relative_to(repo)): (
        hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else "absent"
    )
    for path in paths
}, sort_keys=True))
PY
}

assert_scope_handoff_commit() {
    python3 - "$AGG_REPO" "$AGGREGATE_REMOTE_HEAD" "$AGGREGATE_DIRTY_BEFORE" <<'PY'
import hashlib
import json
import subprocess
import sys
from pathlib import Path

repo = Path(sys.argv[1])
aggregate_head = sys.argv[2]
dirty_before = json.loads(sys.argv[3])

def git(*args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()

head = git("rev-parse", "HEAD")
assert head != aggregate_head, "dirty handoff did not create a commit"
assert git("rev-parse", "HEAD^") == aggregate_head, "handoff commit has an unexpected parent"
assert git("show", "-s", "--format=%s", head) == (
    "Prepare parent worktree for ordered subTL handoff"
)
body = git("show", "-s", "--format=%B", head)
for trailer in (
    "Exomonad-Handoff-Identity:",
    "Exomonad-Handoff-Fingerprint:",
    "Exomonad-Handoff-Parent:",
    "Exomonad-Handoff-Branch-SHA256:",
    "Exomonad-Handoff-Tree:",
):
    assert trailer in body, f"handoff commit omitted {trailer}"
expected_paths = {
    ".exo/config.toml",
    ".exo/harness_policy.toml",
    ".exo/tracked-runtime-policy.toml",
    "CHANGELOG.md",
    "preserved-deleted.txt",
    "preserved-staged.txt",
    "preserved-unstaged.txt",
    "preserved-untracked.txt",
}
committed_paths = set(
    git("diff-tree", "--no-commit-id", "--name-only", "-r", head).splitlines()
)
assert committed_paths == expected_paths, (committed_paths, expected_paths)
assert ".exo/e2e-runtime-ignored-untracked/runtime-state.txt" not in committed_paths
ignored_file = repo / ".exo/e2e-runtime-ignored-untracked/runtime-state.txt"
assert ignored_file.is_file()
assert hashlib.sha256(ignored_file.read_bytes()).hexdigest() == dirty_before[
    "ignored_untracked_sha256"
]
assert git("status", "--porcelain", "--untracked-files=all") == ""
print(json.dumps({"handoff_commit": head, "changed_paths": sorted(committed_paths)}, sort_keys=True))
PY
}

capture_ledger_segments_fingerprint() {
    python3 - "$1/.exo/ledger/segments" <<'PY'
import hashlib
import sys
from pathlib import Path

segments = Path(sys.argv[1])
hasher = hashlib.sha256()
for path in sorted(segments.glob("segment-*.jsonl")):
    hasher.update(path.name.encode())
    hasher.update(path.read_bytes())
print(hasher.hexdigest())
PY
}

assert_legacy_recovery_receipt() {
    local project="$1"
    local expected_lock_contents="$2"
    local expected_fingerprint="$3"
    python3 - "$project" "$expected_lock_contents" "$expected_fingerprint" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
expected = sys.argv[2].encode()
expected_fingerprint = sys.argv[3]
segments = repo / ".exo/ledger/segments"
events = [
    json.loads(line)
    for path in sorted(segments.glob("segment-*.jsonl"))
    for line in path.read_text(encoding="utf-8").splitlines()
    if line.strip()
]
intents = [event for event in events if event.get("type", event.get("event_type")) == "git.native_lock.legacy_recovery_intent"]
receipts = [event for event in events if event.get("type", event.get("event_type")) == "git.native_lock.legacy_recovered"]
assert len(intents) == 1, f"expected one legacy recovery intent, found {len(intents)}"
assert len(receipts) == 1, f"expected one legacy recovery receipt, found {len(receipts)}"
intent_id = intents[0].get("event_id", intents[0].get("id"))
intent_data = intents[0].get("data")
assert isinstance(intent_data, dict), "legacy recovery intent has no structured data"
legacy_lock = intent_data.get("original_lock")
assert isinstance(legacy_lock, dict), "legacy recovery intent has no original lock identity"
assert intent_data.get("recovery_fingerprint") == expected_fingerprint
assert intent_data.get("writer_stopped_authorization") is True
receipt = receipts[0]
data = receipt.get("data")
assert isinstance(data, dict), "legacy recovery receipt has no structured data"
assert data.get("intent_event_id") == intent_id, "legacy receipt is not linked to its authorization intent"
assert data.get("writer_stopped_authorization") is True, "receipt omitted explicit writer-stopped authorization"
assert data.get("recovery_fingerprint") == expected_fingerprint, "receipt changed the approved fingerprint"
assert data.get("index_lock_file") == str((repo / ".git/index.lock").resolve()), "receipt is for a different lock path"
quarantine = Path(data["quarantine_file"])
assert quarantine.read_bytes() == expected, "quarantined lock bytes differ from the approved legacy lock"
assert not (repo / ".git/index.lock").exists(), "recovered native lock still exists"
def matches_legacy_inode(data: object) -> bool:
    if not isinstance(data, dict):
        return False
    observed = data.get("original_lock", data.get("lock"))
    return (
        isinstance(observed, dict)
        and observed.get("device") == legacy_lock.get("device")
        and observed.get("inode") == legacy_lock.get("inode")
    )

assert not any(
    event.get("type", event.get("event_type")) == "git.native_lock.held"
    and isinstance(event.get("data"), dict)
    and matches_legacy_inode(event["data"])
    for event in events
), "legacy recovery fabricated a managed lock ownership proof"
assert not any(
    event.get("type", event.get("event_type")) == "git.native_lock.quarantined"
    and isinstance(event.get("data"), dict)
    and matches_legacy_inode(event["data"])
    for event in events
), "legacy recovery fabricated a managed quarantine receipt"
PY
}

e2e_phase "Phase 0" "Checking preconditions..."
if [[ "${E2E_ROLE_CONFIG_ONLY:-0}" == "1" || "${E2E_STORED_PROOF_ONLY:-0}" == "1" || "${E2E_DISPATCH_COLLISION_ONLY:-0}" == "1" || "${E2E_DISPATCH_INTERRUPT_ONLY:-0}" == "1" || "${E2E_STALE_CLEANUP_ONLY:-0}" == "1" || "${E2E_REMOTE_RETIREMENT_ONLY:-0}" == "1" ]]; then
    # The role-configuration, stored-proof, dispatch and stale-cleanup phases
    # never shell out to ripgrep, so their fixed `./run.sh` contracts also work
    # from a host shell that does not have rg on PATH. The other modes still
    # require it.
    e2e_require_commands nix tmux git curl chainlink python3
else
    e2e_require_commands nix tmux git curl rg chainlink python3
fi

cleanup() {
    local code=$?
    # Cleanup must always reach e2e_cleanup, including on a failing run.
    # Under `set -e`, `(exit "$code")` below would itself trigger errexit
    # for any nonzero code and abort this trap before e2e_cleanup runs,
    # leaking the tmux session and scratch work dir. Disable errexit for
    # the remainder of the trap so every step below always executes.
    set +e
    if [[ -n "$AGGREGATE_TMUX_TMPDIR" ]]; then
        if [[ -n "$FAST_SESSION" ]]; then
            env -u TMUX -u TMUX_PANE TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR" \
                tmux kill-session -t "$FAST_SESSION" 2>/dev/null
        fi
        env -u TMUX -u TMUX_PANE TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR" \
            tmux kill-session -t "$AGGREGATE_SESSION" 2>/dev/null
        case "$AGGREGATE_TMUX_TMPDIR" in
            /tmp/exo1283-tmux.*|"${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}"/exo1283-tmux.*|\
            /tmp/exo1433-literal-tmux.*|"${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}"/exo1433-literal-tmux.*|\
            /tmp/exo1433-stored-tmux.*|"${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}"/exo1433-stored-tmux.*|\
            /tmp/exo1511-dispatch-tmux.*|"${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}"/exo1511-dispatch-tmux.*|\
            /tmp/exo1610-stale-tmux.*|"${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}"/exo1610-stale-tmux.*|\
            /tmp/exo1611-remote-tmux.*|"${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}"/exo1611-remote-tmux.*)
                rm -rf -- "$AGGREGATE_TMUX_TMPDIR"
                ;;
        esac
    fi
    # The aggregate/composed and role-configuration modes run every tmux call
    # on their own run-scoped AGGREGATE_TMUX_TMPDIR. Never fall back to the
    # caller's/default server in those modes: even a kill-session for a
    # non-existent name is a write to that server, and a same-named stale
    # session there must never be removed by this harness.
    if [[ -z "$AGGREGATE_TMUX_TMPDIR" ]]; then
        if [[ -n "$INITIAL_TMUX" ]]; then
            env TMUX="$INITIAL_TMUX" tmux kill-session -t "$SESSION" 2>/dev/null
            env TMUX="$INITIAL_TMUX" tmux kill-session -t "$CONTINUATION_SESSION" 2>/dev/null
        elif [[ -n "$INITIAL_TMUX_TMPDIR" ]]; then
            env -u TMUX -u TMUX_PANE TMUX_TMPDIR="$INITIAL_TMUX_TMPDIR" \
                tmux kill-session -t "$SESSION" 2>/dev/null
            env -u TMUX -u TMUX_PANE TMUX_TMPDIR="$INITIAL_TMUX_TMPDIR" \
                tmux kill-session -t "$CONTINUATION_SESSION" 2>/dev/null
        else
            env -u TMUX -u TMUX_PANE -u TMUX_TMPDIR tmux kill-session -t "$SESSION" 2>/dev/null
            env -u TMUX -u TMUX_PANE -u TMUX_TMPDIR \
                tmux kill-session -t "$CONTINUATION_SESSION" 2>/dev/null
        fi
    fi
    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill "$MOCK_PID" 2>/dev/null
        wait "$MOCK_PID" 2>/dev/null
    fi
    if [[ -n "$FAST_SERVER_PID" ]] && kill -0 "$FAST_SERVER_PID" 2>/dev/null; then
        kill "$FAST_SERVER_PID" 2>/dev/null
        wait "$FAST_SERVER_PID" 2>/dev/null
    fi
    if (( code != 0 )); then
        KEEP_E2E_WORKDIR=1
    fi
    trap - EXIT
    (exit "$code")
    e2e_cleanup
}
e2e_create_work_dir "init-recovery"
trap cleanup EXIT INT TERM

e2e_phase "Runtime build" "Building the current ExoMonad binary before the disposable run..."
nix develop --command cargo build -p exomonad
HOST_ARTIFACT_DIR="$WORK_DIR/host-artifacts"
mkdir -p "$HOST_ARTIFACT_DIR"
cp "$PROJECT_ROOT/target/debug/exomonad" "$HOST_ARTIFACT_DIR/exomonad"
chmod 0755 "$HOST_ARTIFACT_DIR/exomonad"
EXOMONAD_BIN="$HOST_ARTIFACT_DIR/exomonad"
EXOMONAD_BIN_SHA256="$(sha256sum "$EXOMONAD_BIN" | cut -d ' ' -f 1)"
export EXOMONAD_BIN
e2e_log "Disposable ExoMonad binary=$EXOMONAD_BIN sha256=$EXOMONAD_BIN_SHA256"

WASM_ARTIFACT_DIR="$WORK_DIR/wasm-artifacts"
e2e_phase "WASM build" "Building production guest WASM into isolated scratch output..."
build_guest_wasm devswarm
build_guest_wasm e2e-test
GUEST_WASM="$WASM_ARTIFACT_DIR/wasm-guest-devswarm.wasm"
E2E_WASM="$WASM_ARTIFACT_DIR/wasm-guest-e2e-test.wasm"
[[ -s "$GUEST_WASM" && -s "$E2E_WASM" ]] \
    || e2e_fail "isolated current-source guest WASM artifacts are missing"
GUEST_WASM_SHA256="$(sha256sum "$GUEST_WASM" | cut -d ' ' -f 1)"
E2E_WASM_SHA256="$(sha256sum "$E2E_WASM" | cut -d ' ' -f 1)"
e2e_log "Fresh devswarm WASM sha256=$GUEST_WASM_SHA256"
e2e_log "Fresh e2e-test WASM sha256=$E2E_WASM_SHA256"

# Role-configuration acceptance mode (#1433 R2-R4): reuse the Phase 0 build,
# fresh WASM, isolated homes and run-scoped tmux server, then run only the
# standalone-serve/identical-flags/override/repeat phase.
if [[ "${E2E_ROLE_CONFIG_ONLY:-0}" == "1" ]]; then
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1283-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Role-config tmux server isolated to $TMUX_TMPDIR"
    ROLE_CONFIG_HOME="$WORK_DIR/role-config-home"
    mkdir -p "$ROLE_CONFIG_HOME/.exo"
    bash "$SCRIPT_DIR/role-config-acceptance.sh" \
        "$EXOMONAD_BIN" "$WORK_DIR/role-config" "$ROLE_CONFIG_HOME" "$CODEX_HOME" \
        "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR"
    printf 'ROLECONFIG-ALL PASS\n'
    e2e_log "PASS: ROLECONFIG-ALL PASS"
    exit 0
fi

# Dispatch-collision acceptance (#1511): the exact production shape that failed
# on 36a32576 - both old dispatch-intended/spawn-requested rows under the v1
# configuration, the exact rejected prelaunch journal entry, the literal
# retained a8b9524b proof, an approved gate, then the reauthorized v2 retry.
# Reuses the same Phase 0 build, fresh WASM, isolated homes and a run-scoped
# tmux server; the retained source is read-only and byte-compared.
if [[ "${E2E_DISPATCH_COLLISION_ONLY:-0}" == "1" ]]; then
    DISPATCH_RETAINED="${E2E_DISPATCH_RETAINED:-/home/goya/beast-workspace/workspace/.exo/tl-loop/repair-backups/controlled-plan-20261119T022328Z}"
    [[ -d "$DISPATCH_RETAINED" ]] \
        || e2e_fail "the retained dispatch evidence directory is missing: $DISPATCH_RETAINED"
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1511-dispatch-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Dispatch-collision tmux server isolated to $TMUX_TMPDIR"
    DISPATCH_HOME="$WORK_DIR/dispatch-collision-home"
    mkdir -p "$DISPATCH_HOME/.exo"
    bash "$SCRIPT_DIR/dispatch-collision-acceptance.sh" \
        "$EXOMONAD_BIN" "$WORK_DIR/dispatch-collision" "$DISPATCH_HOME" "$CODEX_HOME" \
        "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR" "$DISPATCH_RETAINED"
    printf 'DISPATCH-ALL PASS\n'
    e2e_log "PASS: DISPATCH-ALL PASS"
    exit 0
fi

# Compiled interruption acceptance (#1544): each boundary gets its own fresh
# disposable fixture so one interruption cannot contaminate the next. The real
# compiled serve is paused after the durable boundary, the controller/init is
# stopped through the supported workspace shutdown, the host is killed, and the
# restart must reconcile exactly once.
if [[ "${E2E_DISPATCH_INTERRUPT_ONLY:-0}" == "1" ]]; then
    DISPATCH_RETAINED="${E2E_DISPATCH_RETAINED:-/home/goya/beast-workspace/workspace/.exo/tl-loop/repair-backups/controlled-plan-20261119T022328Z}"
    [[ -d "$DISPATCH_RETAINED" ]] \
        || e2e_fail "the retained dispatch evidence directory is missing: $DISPATCH_RETAINED"
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1511-dispatch-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Dispatch-interruption tmux server isolated to $TMUX_TMPDIR"
    # Keep the caller's requested root so each boundary writes its own retained
    # directory. Exporting the per-boundary path back over the root would nest
    # every later boundary inside the previous one.
    DISPATCH_RETAIN_ROOT="${E2E_DISPATCH_RETAIN_ARTIFACTS:-}"
    for boundary in authorization_persisted request_persisted launch_before_adoption adoption_before_response; do
        DISPATCH_HOME="$WORK_DIR/dispatch-interrupt-$boundary-home"
        mkdir -p "$DISPATCH_HOME/.exo"
        if [[ -n "$DISPATCH_RETAIN_ROOT" ]]; then
            export E2E_DISPATCH_RETAIN_ARTIFACTS="$DISPATCH_RETAIN_ROOT/$boundary"
        fi
        # The fixture's server socket is <work>/repo/.exo/server.sock, and a
        # Unix socket path must fit in sun_path (107 bytes before the NUL). The
        # boundary name is long enough to overflow that with a descriptive work
        # directory, so the disposable work root uses a short per-boundary name.
        E2E_DISPATCH_INTERRUPT_BOUNDARY="$boundary" \
            bash "$SCRIPT_DIR/dispatch-collision-acceptance.sh" \
            "$EXOMONAD_BIN" "$WORK_DIR/d-$boundary" "$DISPATCH_HOME" \
            "$CODEX_HOME" "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR" "$DISPATCH_RETAINED"
        printf 'DISPATCH-INTERRUPT-%s PASS\n' "$boundary"
        e2e_log "PASS: DISPATCH-INTERRUPT-$boundary"
    done
    printf 'DISPATCH-INTERRUPT-ALL PASS\n'
    e2e_log "PASS: DISPATCH-INTERRUPT-ALL PASS"
    exit 0
fi

# Stale-invocation recovery and fresh-plan cleanup acceptance (#1608/#1609
# compiled follow-up, tracked as #1610). A run-owned tmux directory starts with
# no server; the real compiled `exomonad init --recreate --confirm-recreate`
# decides from the real socket state and /proc identity. A second disposable
# repository carries the three stale cleanup classes, applies
# `exomonad cleanup inventory|apply`, then starts a fresh run from current main
# and proves the prior plan's slices are not replayed.
if [[ "${E2E_STALE_CLEANUP_ONLY:-0}" == "1" ]]; then
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1610-stale-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Stale-cleanup tmux server isolated to $TMUX_TMPDIR"
    STALE_HOME="$WORK_DIR/stale-cleanup-home"
    mkdir -p "$STALE_HOME/.exo"
    bash "$SCRIPT_DIR/stale-cleanup-acceptance.sh" \
        "$EXOMONAD_BIN" "$WORK_DIR/stale-cleanup" "$STALE_HOME" "$CODEX_HOME" \
        "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR"
    e2e_log "PASS: STALEINV-ALL PASS and FRESHCLEAN-ALL PASS"
    exit 0
fi

# Remote fresh-plan retirement acceptance (#1611): the production-shaped
# post-cleanup state, PRESERVE-REMOTE and separately authorized DELETE-REMOTE,
# legacy no-PID evidence, negatives, crash resume and concurrency.
if [[ "${E2E_REMOTE_RETIREMENT_ONLY:-0}" == "1" ]]; then
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1611-remote-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Remote-retirement tmux server isolated to $TMUX_TMPDIR"
    RR_HOME="$WORK_DIR/remote-retirement-home"
    mkdir -p "$RR_HOME/.exo"
    E2E_REMOTE_RETIREMENT_OLD_REFUSAL="${E2E_REMOTE_RETIREMENT_OLD_REFUSAL:-$SCRIPT_DIR/fixtures/remote-retirement-old-code-refusal.log}" \
    E2E_REMOTE_RETIREMENT_RETAIN="${E2E_REMOTE_RETIREMENT_RETAIN:-$WORK_DIR/remote-retirement-retained}" \
        bash "$SCRIPT_DIR/remote-retirement-acceptance.sh" \
        "$EXOMONAD_BIN" "$WORK_DIR/remote-retirement" "$RR_HOME" "$CODEX_HOME" \
        "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR"
    e2e_log "PASS: REMOTERETIRE-ALL PASS"
    exit 0
fi

# Literal stored-proof acceptance (#1433 reopened): the ACTUAL retained v1
# authorization (digest a8b9524b...), its historical policy and manifest
# (4be5ddad...), the rejected prelaunch action and the approved #814 gate are
# installed read-only, then the real init/serve path must reproduce the literal
# v1 digest and link exactly one v2 successor without changing history.
if [[ "${E2E_STORED_PROOF_LITERAL:-0}" == "1" ]]; then
    [[ "${E2E_STORED_PROOF_ONLY:-0}" == "1" ]] \
        || e2e_fail "E2E_STORED_PROOF_LITERAL=1 also requires E2E_STORED_PROOF_ONLY=1"
    STORED_PROOF_RETAINED="${E2E_STORED_PROOF_RETAINED:-/home/goya/beast-workspace/workspace/.exo/tl-loop/repair-backups/controlled-plan-20261119T022328Z}"
    [[ -d "$STORED_PROOF_RETAINED" ]] \
        || e2e_fail "the retained stored-proof backup directory is missing: $STORED_PROOF_RETAINED"
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1433-literal-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Literal stored-proof tmux server isolated to $TMUX_TMPDIR"
    STORED_HOME="$WORK_DIR/stored-proof-literal-home"
    mkdir -p "$STORED_HOME/.exo"
    bash "$SCRIPT_DIR/stored-proof-literal-acceptance.sh" \
        "$EXOMONAD_BIN" "$WORK_DIR/stored-proof-literal" "$STORED_HOME" "$CODEX_HOME" \
        "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR" "$STORED_PROOF_RETAINED"
    printf 'LITERAL-ALL PASS\n'
    e2e_log "PASS: LITERAL-ALL PASS"
    exit 0
fi

# Stored-proof acceptance (#1433 reopened): the retained v1 terminal-owner
# authorization, rejected prelaunch action and approved #814 gate reconciled to
# the current accepted v2 snapshot through the real init/serve path. Reuses the
# same Phase 0 build, fresh WASM, isolated homes and a run-scoped tmux server;
# it also re-runs the role-configuration acceptance so R1-R4 stay retained.
if [[ "${E2E_STORED_PROOF_ONLY:-0}" == "1" ]]; then
    AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1433-stored-tmux.XXXXXX")"
    unset TMUX TMUX_PANE
    export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
    e2e_log "Stored-proof tmux server isolated to $TMUX_TMPDIR"
    STORED_HOME="$WORK_DIR/stored-proof-home"
    mkdir -p "$STORED_HOME/.exo"
    bash "$SCRIPT_DIR/stored-proof-acceptance.sh" \
        "$EXOMONAD_BIN" "$WORK_DIR/stored-proof" "$STORED_HOME" "$CODEX_HOME" \
        "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR"
    e2e_log "PASS: STOREDPROOF-ALL PASS"
    exit 0
fi

if [[ "${E2E_AGGREGATE_ONLY:-0}" != "1" ]]; then
e2e_phase "Phase 1" "Creating scratch repository..."
REMOTE_DIR="$WORK_DIR/remote.git"
git init --bare "$REMOTE_DIR" -q
e2e_init_repo "Exomonad init-recovery E2E" "init-recovery-e2e@example.invalid"
git remote add origin "$REMOTE_DIR"
git push -u origin main -q
e2e_run_exomonad_new
chainlink init --no-hooks --db "$REPO_DIR/.chainlink/issues.db" \
    > "$WORK_DIR/chainlink-init.log" 2>&1 \
    || { cat "$WORK_DIR/chainlink-init.log"; e2e_fail "failed to initialize the scratch Chainlink database"; }
# Phases 2-6 run every server and controller against this repository's own
# database instead of inheriting the caller's CHAINLINK_DB.
export CHAINLINK_DB="$REPO_DIR/.chainlink/issues.db"
install_verified_wasm_and_roles
cp "$PROJECT_ROOT/.exo/harness_policy.toml" .exo/harness_policy.toml
cp "$PROJECT_ROOT/.exo/review-policy.toml" .exo/review-policy.toml
cp "$PROJECT_ROOT/.exo/harness_capability.toml" .exo/harness_capability.toml
allow_default_reviewer_harness
mkdir -p .exo/tl-loop
printf '{"run_id":"root","plan":{"leaves":[]}}\n' > .exo/tl-loop/plan.json
e2e_write_basic_config "$SESSION"
FIRST_SERVER_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
printf 'port = %s\n' "$FIRST_SERVER_PORT" >> .exo/config.toml
export FORGEJO_TOKEN="test-token-e2e"
tmux kill-session -t "$SESSION" 2>/dev/null || true

window_line() {
    # Prints "<window_id> <pane_pid> <pane_dead>" for the first window
    # matching the given name, or nothing if no such window exists.
    tmux list-windows -t "$SESSION" -F '#{window_name} #{window_id} #{pane_pid} #{pane_dead}' 2>/dev/null \
        | awk -v name="$1" '$1 == name { print $2, $3, $4; exit }'
}

window_count() {
    tmux list-windows -t "$SESSION" -F '#{window_name}' 2>/dev/null | grep -Fxc "$1" || true
}

run_init() {
    local label="$1"
    shift
    # exomonad init is expected to fail here: the seeded plan has no work,
    # so the TL controller exits during startup and the whole invocation
    # returns nonzero even though Server/Watcher recovery already
    # succeeded. That failure is intentional and tolerated everywhere this
    # helper is used — only tmux window state is asserted.
    "$EXOMONAD_BIN" init "$@" --session "$SESSION" > "$WORK_DIR/init-$label.log" 2>&1 || true
}

e2e_phase "Phase 2" "Running exomonad init to create Server, Watcher, and TL windows..."
# A fresh scratch project states fresh-run intent; --continue would require
# .exo/tl-loop/root/run.json from a previous run.
run_init "first" --start
for name in Server Watcher TL; do
    [[ "$(window_count "$name")" == "1" ]] || {
        cat "$WORK_DIR/init-first.log"
        e2e_fail "expected exactly one $name window after first init, got $(window_count "$name")"
    }
done
e2e_log "PASS: first init created exactly one Server, Watcher, and TL window"

e2e_phase "Phase 3" "Killing the Watcher process and verifying dead-window replacement..."
read -r watcher_id watcher_pid _ < <(window_line Watcher)
kill -9 "$watcher_pid"
for _ in $(seq 1 50); do
    read -r _ _ dead < <(window_line Watcher)
    [[ "$dead" == "1" ]] && break
    sleep 0.1
done
read -r _ _ dead < <(window_line Watcher)
[[ "$dead" == "1" ]] || e2e_fail "Watcher window did not persist dead after its process was killed (remain-on-exit regression)"
e2e_log "Watcher window $watcher_id confirmed dead and still present"

run_init "watcher-recovery"
[[ "$(window_count Watcher)" == "1" ]] || {
    cat "$WORK_DIR/init-watcher-recovery.log"
    e2e_fail "expected exactly one Watcher window after recovery, got $(window_count Watcher) (duplicate-window regression)"
}
read -r new_watcher_id _ new_dead < <(window_line Watcher)
[[ "$new_watcher_id" != "$watcher_id" ]] || e2e_fail "Watcher window was not replaced (still $watcher_id)"
[[ "$new_dead" == "0" ]] || e2e_fail "recovered Watcher window is not alive"
e2e_log "PASS: dead Watcher window $watcher_id was replaced by live window $new_watcher_id, no duplicate"

e2e_phase "Phase 4" "Killing the Server process and verifying single-window recovery..."
read -r server_id server_pid _ < <(window_line Server)
kill -9 "$server_pid"
sleep 1
run_init "server-recovery"
[[ "$(window_count Server)" == "1" ]] || {
    cat "$WORK_DIR/init-server-recovery.log"
    e2e_fail "expected exactly one Server window after recovery, got $(window_count Server) (duplicate-window regression)"
}
for _ in $(seq 1 50); do
    [[ -S "$REPO_DIR/.exo/server.sock" ]] && curl -fsS --unix-socket "$REPO_DIR/.exo/server.sock" http://localhost/health >/dev/null 2>&1 && break
    sleep 0.2
done
curl -fsS --unix-socket "$REPO_DIR/.exo/server.sock" http://localhost/health >/dev/null \
    || e2e_fail "recovered Server socket is not healthy"
e2e_log "PASS: Server recovered to exactly one window with a healthy socket"

e2e_phase "Phase 5" "Running two concurrent init invocations and verifying no duplicate windows..."
read -r pre_watcher_id pre_watcher_pid _ < <(window_line Watcher)
kill -9 "$pre_watcher_pid"
read -r pre_server_id pre_server_pid _ < <(window_line Server)
kill -9 "$pre_server_pid"
sleep 1
( run_init "race-a" ) &
race_a=$!
( run_init "race-b" ) &
race_b=$!
wait "$race_a"
wait "$race_b"
for name in Server Watcher TL; do
    [[ "$(window_count "$name")" == "1" ]] || {
        cat "$WORK_DIR/init-race-a.log" "$WORK_DIR/init-race-b.log"
        e2e_fail "expected exactly one $name window after concurrent init, got $(window_count "$name") (concurrent-init lock regression)"
    }
done
e2e_log "PASS: two concurrent exomonad init invocations converged on exactly one window per role"

e2e_phase "Phase 6" "Confirming TL dead-window replacement never accumulated duplicates..."
[[ "$(window_count TL)" == "1" ]] || e2e_fail "TL window duplicated across repeated crash-and-reinit cycles: $(window_count TL)"
e2e_log "PASS: exactly one TL window survived five exomonad init invocations across three crash scenarios"

tmux kill-session -t "$SESSION" 2>/dev/null || true

e2e_phase "Phase 7" "Seeding a reviewed checkpoint and confirming production merge continuation..."

CONT_DIR="$WORK_DIR/continuation"
CONT_REPO="$CONT_DIR/repo"
CONT_REMOTE="$CONT_DIR/remote/owner/repo.git"
CONT_HOME="$CONT_DIR/home"
mkdir -p "$CONT_DIR"
mkdir -p "$CONT_HOME/.exo"
python3 "$PROJECT_ROOT/scripts/build_tl_loop_archive.py" \
    --source "$PROJECT_ROOT/tl_loop" --output "$CONT_HOME/.exo/tl_loop.pyz"
python3 "$PROJECT_ROOT/scripts/check_tl_loop_archive.py" \
    "$CONT_HOME/.exo/tl_loop.pyz" --source "$PROJECT_ROOT/tl_loop"
CONTROLLER_ARCHIVE_SHA256="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' \
    "$CONT_HOME/.exo/tl_loop.pyz")"
BUILD_ID="$(python3 -c 'import json,sys,zipfile; print(json.loads(zipfile.ZipFile(sys.argv[1]).read("tl_loop/_build_fingerprint.json"))["git_commit"])' \
    "$CONT_HOME/.exo/tl_loop.pyz")"
e2e_log "Built isolated controller archive sha256=$CONTROLLER_ARCHIVE_SHA256 build=$BUILD_ID"
cat > "$CONT_DIR/git-ssh" <<'EOF'
#!/bin/sh
E2E_GIT_REMOTE_DIR="@REMOTE@"
case "$*" in
    *git-upload-pack*) exec git-upload-pack "${E2E_GIT_REMOTE_DIR:?}" ;;
    *git-receive-pack*) exec git-receive-pack "${E2E_GIT_REMOTE_DIR:?}" ;;
    *) exit 64 ;;
esac
EOF
sed -i "s|@REMOTE@|$CONT_REMOTE|" "$CONT_DIR/git-ssh"
chmod +x "$CONT_DIR/git-ssh"
export GIT_SSH_COMMAND="$CONT_DIR/git-ssh"
export E2E_GIT_REMOTE_DIR="$CONT_REMOTE"

# Bare remote lives at .../owner/repo.git: exomonad's owner/repo parser reads
# the last two path segments of the git remote URL, independent of what
# forgejo_url points at. origin uses file:// so `git fetch` genuinely works;
# forgejo_url (below) is queried over real HTTP for PR/review/CI state.
mkdir -p "$(dirname "$CONT_REMOTE")"
git init --bare -q "$CONT_REMOTE"
mkdir -p "$CONT_REPO"
git -C "$CONT_REPO" init -q -b main
git -C "$CONT_REPO" remote add origin "file://$CONT_REMOTE"
git -C "$CONT_REPO" config user.name "Exomonad init-recovery E2E"
git -C "$CONT_REPO" config user.email "init-recovery-e2e@example.invalid"
git -C "$CONT_REPO" commit --allow-empty -q -m init
git -C "$CONT_REPO" push -u origin main -q
git -C "$CONT_REPO" checkout -q -b main.leaf-a
echo "leaf change" > "$CONT_REPO/leaf.txt"
git -C "$CONT_REPO" add leaf.txt
git -C "$CONT_REPO" commit -q -m "leaf-a change"
git -C "$CONT_REPO" push -q origin main.leaf-a
git -C "$CONT_REPO" checkout -q main
LEAF_SHA="$(git -C "$CONT_REPO" rev-parse main.leaf-a)"

MOCK_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
MOCK_URL="http://127.0.0.1:$MOCK_PORT"
REMOTE_DIR="$CONT_REMOTE" MOCK_LOG="$CONT_DIR/mock.log" MOCK_ADVANCE_BASE_ON_MERGE=1 \
    python3 "$PROJECT_ROOT/tests/e2e/mock_github.py" --port "$MOCK_PORT" \
    > "$CONT_DIR/mock.stderr" 2>&1 &
MOCK_PID=$!
for _ in $(seq 1 50); do
    curl -fsS "$MOCK_URL/api/v1/admin/actions/runners" >/dev/null 2>&1 && break
    sleep 0.1
done
curl -fsS "$MOCK_URL/api/v1/admin/actions/runners" >/dev/null \
    || { cat "$CONT_DIR/mock.stderr"; e2e_fail "mock Forgejo API did not become ready"; }

cd "$CONT_REPO"
"$EXOMONAD_BIN" new > "$CONT_DIR/new.log" 2>&1 || { cat "$CONT_DIR/new.log"; e2e_fail "'exomonad new' failed for the continuation fixture"; }
chainlink init --no-hooks --db "$CONT_REPO/.chainlink/issues.db" \
    > "$CONT_DIR/chainlink-init.log" 2>&1 \
    || { cat "$CONT_DIR/chainlink-init.log"; e2e_fail "failed to initialize the continuation Chainlink database"; }
# The continuation controller reads and writes only this repository's database.
export CHAINLINK_DB="$CONT_REPO/.chainlink/issues.db"
# Keep Git operations local while exposing the canonical SSH remote as the
# repository identity consumed by the controller and merge host.
git remote set-url origin "git@forgejo-e2e:owner/repo.git"
git remote set-url --push origin "git@forgejo-e2e:owner/repo.git"
git config core.sshCommand "$CONT_DIR/git-ssh"
install_verified_wasm_and_roles
cp "$PROJECT_ROOT/.exo/harness_policy.toml" .exo/harness_policy.toml
cp "$PROJECT_ROOT/.exo/review-policy.toml" .exo/review-policy.toml
cp "$PROJECT_ROOT/.exo/harness_capability.toml" .exo/harness_capability.toml
allow_default_reviewer_harness
mkdir -p .exo/tl-loop
printf '{"run_id":"root","plan":{"leaves":[{"name":"leaf-a","task":"leaf-a change","chainlink_issue_id":null}]}}\n' > .exo/tl-loop/plan.json
cp .exo/tl-loop/plan.json .exo/tl-loop/plan.snapshot
python3 - <<'PY'
from hashlib import sha256
from pathlib import Path

snapshot = Path(".exo/tl-loop/plan.snapshot").read_bytes()
Path(".exo/tl-loop/plan.snapshot.sha256").write_text(sha256(snapshot).hexdigest() + "\n")
PY
CONT_SERVER_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
cat > .exo/config.toml <<EOF
shell_command = "bash"
tmux_session = "$CONTINUATION_SESSION"
yolo = true
poll_interval = 1
port = $CONT_SERVER_PORT
spawn_agent_type = "codex"
forgejo_url = "$MOCK_URL"
forgejo_token = "test-token-e2e"
forgejo_reviewer_token = "reviewer-token-e2e"
EOF

read -r PR_NUMBER HEAD_SHA < <(
    python3 "$SCRIPT_DIR/seed_publication.py" \
        --mock-url "$MOCK_URL" --repo "$CONT_REPO" \
        --head-branch "main.leaf-a" --head-sha "$LEAF_SHA" --slice-id "leaf-a" \
        --reviewer-token "reviewer-token-e2e"
)
[[ "$HEAD_SHA" == "$LEAF_SHA" ]] || e2e_fail "seed_publication.py returned an unexpected head SHA"
e2e_log "Filed and approved PR #$PR_NUMBER against the mock Forgejo (head=$HEAD_SHA)"

PYTHONPATH="$PROJECT_ROOT" python3 "$SCRIPT_DIR/seed_checkpoint.py" \
    --repo "$CONT_REPO" --mock-url "$MOCK_URL" --pr-number "$PR_NUMBER" \
    --head-sha "$HEAD_SHA" --branch "main.leaf-a" --slice-id "leaf-a"

BEFORE_STATUS="$(python3 -c "
import json
d = json.load(open('.exo/tl-loop/root/run.json'))
s = d['slices']['leaf-a']
print(s['reviewed_head'], s['verdict'], d['events']['last_consumed_offset'])
")"
read -r before_reviewed_head before_verdict before_offset <<< "$BEFORE_STATUS"
[[ "$before_reviewed_head" == "$HEAD_SHA" && "$before_verdict" == "GO" && "$before_offset" == "0" ]] \
    || e2e_fail "seeded checkpoint was not in the expected pre-recovery state: $BEFORE_STATUS"
e2e_log "Seeded reviewed checkpoint: pr_number=$PR_NUMBER reviewed_head=$HEAD_SHA verdict=GO (awaiting integration)"

tmux kill-session -t "$CONTINUATION_SESSION" 2>/dev/null || true
HOME="$CONT_HOME" "$EXOMONAD_BIN" init --continue --session "$CONTINUATION_SESSION" \
    > "$CONT_DIR/init.log" 2>&1 || true
rg -Fq "server_build=\"$BUILD_ID\" controller_build=\"$BUILD_ID\"" "$CONT_DIR/init.log" \
    || { cat "$CONT_DIR/init.log"; e2e_fail "continuation binary and controller compatibility fingerprints did not match"; }

AFTER_STATUS=""
for _ in $(seq 1 50); do
    AFTER_STATUS="$(python3 -c "
import json
d = json.load(open('.exo/tl-loop/root/run.json'))
s = d['slices']['leaf-a']
post = s.get('post_merge') or {}
phase = post.get('phase') if isinstance(post, dict) else None
journal = json.load(open('.exo/tl-loop/root/action-journal.json'))
merges = [entry for entry in journal if entry.get('operation') == 'merge_pr' and entry.get('target') == 'leaf-a' and entry.get('status') == 'confirmed']
print(s['reviewed_head'], s['verdict'], s['status'], phase, len(merges), d['events']['last_consumed_offset'])
" 2>/dev/null)" || AFTER_STATUS=""
    [[ "$AFTER_STATUS" == "$HEAD_SHA GO merged complete 1 "* ]] && break
    sleep 0.2
done
read -r after_reviewed_head after_verdict after_status after_post_merge after_merge_count after_offset <<< "$AFTER_STATUS"

if [[ "$after_reviewed_head" != "$HEAD_SHA" || "$after_verdict" != "GO" \
    || "$after_status" != "merged" || "$after_post_merge" != "complete" \
    || "$after_merge_count" != "1" ]]; then
    cat "$CONT_DIR/init.log"
    cat "$CONT_REPO/.exo/tl-loop/root/controller-output.log" 2>/dev/null || true
    e2e_fail "embedded controller did not merge and finish the reviewed leaf after restart: got '$AFTER_STATUS'"
fi
[[ "$after_offset" -gt 0 ]] || e2e_fail "embedded controller did not consume any ledger events during recovery"
[[ "$(rg -c 'pulls/1/merge' "$CONT_DIR/mock.log" || true)" == "1" ]] \
    || e2e_fail "production merge tool did not issue exactly one Forgejo merge request"
e2e_log "PASS: bundled controller resumed the reviewed checkpoint, used the production merge tool once, and completed post-merge bookkeeping (offset 0 -> $after_offset, head=$after_reviewed_head)"
fi

e2e_phase "Phase 8" "Recovering the aggregate, committing the scope handoff, and proving one post-tidy leaf spawn through actual init --continue..."

# Earlier phases use their own Git transport and may leave GIT_* selectors or
# config overrides in this shell. Phase 8 must start from its repository-local
# remotes and the transport created below.
while IFS= read -r variable; do
    unset "$variable"
done < <(env | sed -n 's/^\(GIT_[A-Za-z0-9_]*\)=.*/\1/p')

if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
    kill "$MOCK_PID" 2>/dev/null || true
    wait "$MOCK_PID" 2>/dev/null || true
    MOCK_PID=""
fi

AGG_DIR="$WORK_DIR/aggregate-recovery"
AGG_REPO="$AGG_DIR/repo"
AGG_REMOTE="$AGG_DIR/remote/owner/repo.git"
AGG_HOME="$AGG_DIR/home"
mkdir -p "$AGG_DIR" "$AGG_HOME/.exo" "$(dirname "$AGG_REMOTE")" "$AGG_REPO"
# The earlier phases use another repository's Git transport. A separate tmux
# server keeps its inherited GIT_* environment out of the aggregate controller.
AGGREGATE_TMUX_TMPDIR="$(mktemp -d "${E2E_TMUX_TMPDIR_ROOT:-${TMPDIR:-/tmp}}/exo1283-tmux.XXXXXX")"
unset TMUX TMUX_PANE
export TMUX_TMPDIR="$AGGREGATE_TMUX_TMPDIR"
e2e_log "Phase 8 tmux server isolated to $TMUX_TMPDIR"
python3 "$PROJECT_ROOT/scripts/build_tl_loop_archive.py" \
    --source "$PROJECT_ROOT/tl_loop" --output "$AGG_HOME/.exo/tl_loop.pyz"
python3 "$PROJECT_ROOT/scripts/check_tl_loop_archive.py" \
    "$AGG_HOME/.exo/tl_loop.pyz" --source "$PROJECT_ROOT/tl_loop"
AGGREGATE_ARCHIVE_SHA256="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' \
    "$AGG_HOME/.exo/tl_loop.pyz")"
AGGREGATE_BUILD_ID="$(python3 -c 'import json,sys,zipfile; print(json.loads(zipfile.ZipFile(sys.argv[1]).read("tl_loop/_build_fingerprint.json"))["git_commit"])' \
    "$AGG_HOME/.exo/tl_loop.pyz")"
e2e_log "Built aggregate recovery archive sha256=$AGGREGATE_ARCHIVE_SHA256 build=$AGGREGATE_BUILD_ID"

git init --bare -q "$AGG_REMOTE"
git -C "$AGG_REPO" init -q -b main
git -C "$AGG_REPO" remote add origin "file://$AGG_REMOTE"
git -C "$AGG_REPO" config user.name "Exomonad aggregate recovery E2E"
git -C "$AGG_REPO" config user.email "aggregate-recovery-e2e@example.invalid"
mkdir -p "$AGG_REPO/.exo"
mkdir -p "$AGG_REPO/.chainlink"
mkdir -p "$AGG_REPO/.forgejo/workflows"
cp "$PROJECT_ROOT/CHANGELOG.md" "$AGG_REPO/CHANGELOG.md"
cp "$PROJECT_ROOT/.forgejo/workflows/ci.yml" "$AGG_REPO/.forgejo/workflows/ci.yml"
cp "$PROJECT_ROOT/.exo/harness_policy.toml" "$AGG_REPO/.exo/harness_policy.toml"
printf 'tracked runtime baseline\n' > "$AGG_REPO/.exo/tracked-runtime-policy.toml"
printf 'deleted before handoff baseline\n' > "$AGG_REPO/preserved-deleted.txt"
cat > "$AGG_REPO/.gitignore" <<'EOF'
.exo/*
!.exo/config.toml
!.exo/roles/
!.exo/lib/
!.exo/rules/
.exo/roles/
.codex/
.claude/settings.local.json
.opencode/
opencode.json
.chainlink/issues.db
.exo/e2e-runtime-ignored-untracked/
EOF
chainlink init --no-hooks --db "$AGG_REPO/.chainlink/issues.db" \
    > "$AGG_DIR/chainlink-init.log" 2>&1 \
    || { cat "$AGG_DIR/chainlink-init.log"; e2e_fail "failed to initialize disposable Chainlink database"; }
python3 - "$AGG_DIR/chainlink-issues.json" <<'PY'
import json
import sys
from pathlib import Path

rows = []
for issue_id in range(1, 815):
    is_target = issue_id == 814
    rows.append({
        "id": issue_id,
        "title": "Disposable Kani recovery issue 814" if is_target else f"Disposable closed issue {issue_id}",
        "description": "Isolated actual-init regression fixture.",
        "status": "open" if is_target else "closed",
        "priority": "high" if is_target else "low",
        "parent_id": None,
        "labels": [],
        "comments": [],
        "created_at": "2026-10-23T00:00:00Z",
        "updated_at": "2026-10-23T00:00:00Z",
        "closed_at": None if is_target else "2026-10-23T00:00:00Z",
    })
Path(sys.argv[1]).write_text(
    json.dumps({"version": 1, "exported_at": "2026-10-23T00:00:00Z", "issues": rows}),
    encoding="utf-8",
)
PY
chainlink import "$AGG_DIR/chainlink-issues.json" --db "$AGG_REPO/.chainlink/issues.db" \
    > "$AGG_DIR/chainlink-import.log" 2>&1 \
    || { cat "$AGG_DIR/chainlink-import.log"; e2e_fail "failed to seed disposable issue #814"; }
chainlink show 814 --db "$AGG_REPO/.chainlink/issues.db" \
    > "$AGG_DIR/chainlink-issue-814.log" \
    || e2e_fail "disposable issue #814 is not readable"
rg -Fq 'Status: open' "$AGG_DIR/chainlink-issue-814.log" \
    || e2e_fail "disposable issue #814 must remain open for routed recovery"
# The disposable issue database is authoritative for every init/serve process
# in this phase, including controller status checks.
export CHAINLINK_DB="$AGG_REPO/.chainlink/issues.db"
REFERENCE_GITLINKS="$AGG_DIR/reference-gitlinks.json"
python3 "$SCRIPT_DIR/reference-gitlinks.py" seed \
    --repo "$AGG_REPO" --projects "$AGG_DIR/reference-projects" \
    --output "$REFERENCE_GITLINKS"
git -C "$AGG_REPO" commit --allow-empty -q -m "aggregate recovery base"
printf 'tracked staged baseline\n' > "$AGG_REPO/preserved-staged.txt"
printf 'tracked unstaged baseline\n' > "$AGG_REPO/preserved-unstaged.txt"
git -C "$AGG_REPO" add .gitignore .forgejo/workflows/ci.yml CHANGELOG.md preserved-deleted.txt preserved-staged.txt preserved-unstaged.txt
git -C "$AGG_REPO" add -f .exo/harness_policy.toml .exo/tracked-runtime-policy.toml
git -C "$AGG_REPO" commit -q -m "add local edit preservation baselines"
git -C "$AGG_REPO" push -u origin main -q
python3 "$SCRIPT_DIR/reference-gitlinks.py" verify \
    --repo "$AGG_REPO" --baseline "$REFERENCE_GITLINKS"
e2e_log "Seeded and verified two unchanged, uninitialized reference gitlinks without fetching either project"

AGG_MOCK_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
AGG_MOCK_URL="http://127.0.0.1:$AGG_MOCK_PORT"
AGG_MERGED_PR_MARKER_DIR="$AGG_DIR/merged-pr-markers"
mkdir -p "$AGG_MERGED_PR_MARKER_DIR"
REMOTE_DIR="$AGG_REMOTE" MOCK_LOG="$AGG_DIR/mock.log" MOCK_ADVANCE_BASE_ON_MERGE=1 \
    MOCK_MERGED_PR_MARKER_DIR="$AGG_MERGED_PR_MARKER_DIR" \
    python3 "$PROJECT_ROOT/tests/e2e/mock_github.py" --port "$AGG_MOCK_PORT" \
    > "$AGG_DIR/mock.stderr" 2>&1 &
MOCK_PID=$!
for _ in $(seq 1 50); do
    curl -fsS "$AGG_MOCK_URL/api/v1/admin/actions/runners" >/dev/null 2>&1 && break
    sleep 0.1
done
curl -fsS "$AGG_MOCK_URL/api/v1/admin/actions/runners" >/dev/null \
    || { cat "$AGG_DIR/mock.stderr"; e2e_fail "aggregate recovery mock Forgejo API did not become ready"; }

cd "$AGG_REPO"
HOME="$AGG_HOME" "$EXOMONAD_BIN" new > "$AGG_DIR/new.log" 2>&1 \
    || { cat "$AGG_DIR/new.log"; e2e_fail "'exomonad new' failed for aggregate recovery fixture"; }
install_verified_wasm_and_roles
cp "$PROJECT_ROOT/.exo/harness_policy.toml" .exo/harness_policy.toml
cp "$PROJECT_ROOT/.exo/review-policy.toml" .exo/review-policy.toml
cp "$PROJECT_ROOT/.exo/harness_capability.toml" .exo/harness_capability.toml
python3 - .exo/harness_policy.toml <<'PY'
import sys
from pathlib import Path

policy_path = Path(sys.argv[1])
policy = policy_path.read_text(encoding="utf-8")
replacements = (
    (
        'allow = ["codex/gpt-5.6-luna", "claude/sonnet"]',
        'allow = ["codex/gpt-6-luna", "claude/sonnet"]',
    ),
    (
        'cost_rank = { "codex/gpt-5.6-luna" = 1, "claude/sonnet" = 2 }',
        'cost_rank = { "codex/gpt-6-luna" = 1, "claude/sonnet" = 2 }',
    ),
    (
        'per_harness_budget = { "codex/gpt-5.6-luna" = 80000, "claude/sonnet" = 40000 }',
        'per_harness_budget = { "codex/gpt-6-luna" = 80000, "claude/sonnet" = 40000 }',
    ),
    (
        '[roles.reviewer]\nallow = ["codex/gpt-5.6-luna"]\ncost_rank = { "codex/gpt-5.6-luna" = 1 }',
        '[roles.reviewer]\nallow = ["codex/gpt-6.1-sol"]\ncost_rank = { "codex/gpt-6.1-sol" = 1 }',
    ),
)
for before, after in replacements:
    if policy.count(before) != 1:
        raise SystemExit(f"expected exactly one harness policy entry: {before}")
    policy = policy.replace(before, after)
policy_path.write_text(policy, encoding="utf-8")
PY
python3 - .exo/harness_capability.toml <<'PY'
import sys
from pathlib import Path

capability_path = Path(sys.argv[1])
capabilities = capability_path.read_text(encoding="utf-8")
required_entries = (
    '"codex/gpt-6-luna" = "hard"',
    '"codex/gpt-6.1-sol" = "standard"',
)
for entry in required_entries:
    if entry not in capabilities:
        capabilities = capabilities.rstrip() + "\n" + entry + "\n"
capability_path.write_text(capabilities, encoding="utf-8")
PY
cat > "$AGG_DIR/git-ssh" <<'EOF'
#!/bin/sh
E2E_GIT_REMOTE_DIR="@REMOTE@"
case "$*" in
    *git-upload-pack*) exec git-upload-pack "${E2E_GIT_REMOTE_DIR:?}" ;;
    *git-receive-pack*) exec git-receive-pack "${E2E_GIT_REMOTE_DIR:?}" ;;
    *) exit 64 ;;
esac
EOF
sed -i "s|@REMOTE@|$AGG_REMOTE|" "$AGG_DIR/git-ssh"
chmod +x "$AGG_DIR/git-ssh"
git remote set-url origin "git@forgejo-e2e:owner/repo.git"
git remote set-url --push origin "git@forgejo-e2e:owner/repo.git"
git config core.sshCommand "$AGG_DIR/git-ssh"
export GIT_SSH_COMMAND="$AGG_DIR/git-ssh"
export E2E_GIT_REMOTE_DIR="$AGG_REMOTE"
[[ "$(git -C "$AGG_REPO" remote get-url origin)" == "git@forgejo-e2e:owner/repo.git" ]] \
    || e2e_fail "Phase 8 origin URL does not resolve to its isolated aggregate repository"
[[ "$(git -C "$AGG_REPO" config --get core.sshCommand)" == "$AGG_DIR/git-ssh" ]] \
    || e2e_fail "Phase 8 Git transport does not target its isolated remote"

SEED_AGGREGATE_ARGS=()
if [[ "${E2E_BLOCKER_ONLY:-0}" == "1" || "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    SEED_AGGREGATE_ARGS+=(--active-kani-blocker)
fi
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    SEED_AGGREGATE_ARGS+=(--terminal-provider-failure)
fi
PYTHONPATH="$PROJECT_ROOT" python3 "$SCRIPT_DIR/seed_aggregate_checkpoint.py" \
    --repo "$AGG_REPO" --mock-url "$AGG_MOCK_URL" --output "$AGG_DIR/seed.json" \
    "${SEED_AGGREGATE_ARGS[@]}" \
    > "$AGG_DIR/seed.log" \
    || { cat "$AGG_DIR/seed.log"; cat "$AGG_DIR/mock.stderr"; e2e_fail "failed to seed completed-aggregate/later-child recovery state"; }
python3 - "$AGG_REPO" "$AGG_DIR/seed.json" <<'PY' \
    || e2e_fail "Phase 8 did not seed the failed-root/completed-aggregate/failed-child shape"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
seed = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text(encoding="utf-8"))
architecture = root["slices"]["architecture"]
kani = root["slices"]["kani"]
candidate = root["integration"]["candidates"]["architecture"]
root_identity = json.loads((repo / ".exo/agents/root/identity.json").read_text(encoding="utf-8"))
architecture_child_path = root_dir / "architecture/run.json"
kani_child_path = root_dir / "kani/run.json"
assert architecture_child_path.is_file(), "completed architecture child checkpoint is missing"
assert kani_child_path.is_file(), "failed Kani child checkpoint is missing"
architecture_child = json.loads(architecture_child_path.read_text(encoding="utf-8"))
kani_child = json.loads(kani_child_path.read_text(encoding="utf-8"))
exit_path = kani_child_path.parent / "controller-exit.json"
assert not exit_path.exists(), "legacy fixture must retain the missing normal-return diagnostic"
failed_leaf = kani_child["slices"]["issue-814-substitution-model-kani"]
journal_path = kani_child_path.parent / "action-journal.json"
child_journal = (
    json.loads(journal_path.read_text(encoding="utf-8"))
    if journal_path.is_file()
    else []
)
rejected_spawns = [
    entry for entry in child_journal
    if entry.get("operation") == "spawn_leaf"
    and entry.get("target") == "issue-814-substitution-model-kani"
    and entry.get("status") == "rejected"
]
assert root["current_order"] == 2
assert architecture["status"] == "merged"
assert architecture["post_merge"]["phase"] == "complete"
assert candidate["lifecycle"] == "MERGED"
assert architecture_child["parent_agent_id"] == root_identity["agent_name"] == "root"
assert architecture_child["run_id"] == "architecture"
assert root["slices"]["architecture"]["dispatch_agent_id"] == "architecture"
assert root["slices"]["architecture"]["dispatch_agent_id"] != architecture_child["parent_agent_id"]
assert kani["dispatch_last_boundary"] == "sub_tl_started"
assert kani["dispatch_intent_id"] and kani["dispatch_authoritative_event_seq"] == 1
assert kani_child["run_id"] == "kani"
assert kani_child["parent_run_id"] == "root"
assert kani_child["parent_agent_id"] == root_identity["agent_name"] == "root"
assert kani["dispatch_agent_id"] == "kani"
assert kani["dispatch_agent_id"] != kani_child["parent_agent_id"]
if seed.get("terminal_provider_failure"):
    assert root["fsm"]["phase"] == "tl_running"
    assert kani["status"] == "spawned"
    assert kani_child["fsm"]["phase"] == "tl_running"
    assert failed_leaf["status"] == "pending"
    assert failed_leaf.get("dispatch_invocation_id") is None
    assert not rejected_spawns
    assert not kani_child["gates"]
else:
    assert journal_path.is_file(), "pre-execution refusal must retain its action journal"
    assert root["fsm"]["phase"] == "tl_failed"
    assert kani["status"] == "failed"
    assert kani_child["fsm"]["phase"] == "tl_failed"
    if seed["active_kani_blocker"]:
        assert failed_leaf["status"] == "blocked"
        assert failed_leaf["park_cause"] == "human_decision_required"
    else:
        assert failed_leaf["status"] == "dispatch_failed"
        assert failed_leaf["park_cause"] == "dispatch_failed"
    assert failed_leaf["requested_harness"] == "opencode/opencode-go/deepseek-v4.1-flash"
    assert failed_leaf["dispatch_last_boundary"] == "spawn_request_failed"
    assert failed_leaf.get("dispatch_invocation_id") is None
    assert len(rejected_spawns) == 1
    assert rejected_spawns[0]["arguments"]["intent_id"] == failed_leaf["dispatch_intent_id"]
    assert rejected_spawns[0]["result"]["error"] == failed_leaf["dispatch_error"]
    assert any(gate["name"] == "tl-dispatch-failed-issue-814-substitution-model-kani" for gate in kani_child["gates"])
    assert any(gate["name"] == "tl-ordered-child-recovery-kani" for gate in root["gates"])
assert Path(kani["worktree"]).is_dir(), "dormant Kani worktree must be retained"
identity = json.loads((repo / ".exo/agents/kani/identity.json").read_text(encoding="utf-8"))
invocation = json.loads((repo / ".exo/agents/kani/invocation.json").read_text(encoding="utf-8"))
assert identity["agent_name"] == "kani"
assert identity["birth_branch"] == kani["branch"]
assert identity["working_dir"] == kani["worktree"]
assert invocation["invocation_id"] == seed["dormant_controller_invocation_id"]
assert invocation["trigger"] == "spawn" and invocation["status"] == "killed"
assert invocation["generation"] == 1 and invocation["ended_at"] is not None
assert invocation["branch"] == kani["branch"] and invocation["worktree"] == kani["worktree"]
assert invocation.get("pr_number") is None and invocation.get("head_sha") is None
PY
KANI_WORKTREE="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["slices"]["kani"]["worktree"])' \
    "$AGG_REPO/.exo/tl-loop/root/run.json")"
python3 "$SCRIPT_DIR/reference-gitlinks.py" verify \
    --repo "$KANI_WORKTREE" --baseline "$REFERENCE_GITLINKS"
e2e_log "Kani worktree contains the same untouched, uninitialized reference gitlinks before recovery"
AGGREGATE_PR="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["aggregate_pr"])' "$AGG_DIR/seed.json")"
AGGREGATE_BASE_SHA="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["base_sha"])' "$AGG_DIR/seed.json")"
AGGREGATE_REMOTE_HEAD="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["aggregate_remote_head"])' "$AGG_DIR/seed.json")"
LEAF_PR="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["leaf_pr"])' "$AGG_DIR/seed.json")"
LEAF_RECEIPT_SHA256="$(python3 -c 'import hashlib,json,sys; d=json.load(open(sys.argv[1])); r=json.load(open(d["child"])); e=r["slices"]["issue-811"]["post_merge"]["evidence"]; print(hashlib.sha256(json.dumps(e,sort_keys=True,separators=(",", ":")).encode()).hexdigest())' "$AGG_DIR/seed.json")"
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    REJECTED_KANI_SPAWN_SHA256=""
else
    REJECTED_KANI_SPAWN_SHA256="$(python3 - "$AGG_REPO/.exo/tl-loop/root/kani/action-journal.json" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

journal = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
rejected = [
    entry for entry in journal
    if entry.get("operation") == "spawn_leaf"
    and entry.get("target") == "issue-814-substitution-model-kani"
    and entry.get("status") == "rejected"
]
assert len(rejected) == 1
print(hashlib.sha256(json.dumps(rejected[0], sort_keys=True, separators=(",", ":")).encode()).hexdigest())
PY
)"
fi
ARCHITECTURE_INVOCATION_SHA256="$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' \
    "$AGG_REPO/.exo/agents/architecture/invocation.json")"
KANI_IDENTITY_BASELINE="$AGG_DIR/kani-identity-before.json"
cp "$AGG_REPO/.exo/agents/kani/identity.json" "$KANI_IDENTITY_BASELINE"
[[ "$(git -C "$AGG_REPO" rev-parse main)" == "$AGGREGATE_REMOTE_HEAD" ]] \
    || e2e_fail "fixture did not retain the already-confirmed local parent synchronization"
[[ "$(git -C "$AGG_REPO" rev-parse origin/main)" == "$AGGREGATE_REMOTE_HEAD" ]] \
    || e2e_fail "fixture remote parent branch does not point at the confirmed aggregate merge"
AGGREGATE_MERGE_REQUESTS_BEFORE="$(rg -c "pulls/$AGGREGATE_PR/merge" "$AGG_DIR/mock.log" || true)"
[[ "$AGGREGATE_MERGE_REQUESTS_BEFORE" == "1" ]] \
    || e2e_fail "fixture did not record exactly one authoritative remote aggregate merge"
PULL_PUBLICATIONS_BEFORE="$(count_pull_publications "$AGG_DIR/mock.log")"
[[ "$PULL_PUBLICATIONS_BEFORE" == "2" ]] \
    || e2e_fail "fixture expected only its leaf and aggregate PR publications, found $PULL_PUBLICATIONS_BEFORE"
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    e2e_log "Seeded merged aggregate PR #$AGGREGATE_PR, completed architecture evidence, and a pending Kani leaf for a real accepted-launch terminal-failure setup (parent HEAD=$AGGREGATE_REMOTE_HEAD)"
else
    e2e_log "Seeded merged aggregate PR #$AGGREGATE_PR, completed architecture evidence, and a dormant no-PR Kani controller after the #814 dirty-preflight rejection (parent HEAD=$AGGREGATE_REMOTE_HEAD)"
fi

# The post-checkout hook runs only when the new handoff-proof source worktree
# is provisioned. It creates a dirty file in the outer root after the tidy
# commit has completed, while leaving the nested subTL source clean. A real
# leaf spawn can therefore succeed only if the production guard inspects the
# authenticated caller worktree rather than the global project root.
HANDOFF_WORKTREE="$AGG_REPO/.exo/worktrees/handoff-proof"
ROOT_ONLY_DIRTY_FILE="$AGG_REPO/post-tidy-root-only-dirty.txt"
ROOT_DIRTY_MARKER="$AGG_DIR/root-dirty-injected"
HANDOFF_HEAD_FILE="$AGG_DIR/handoff-source-head"
AGENT_EVENT_LOG="$AGG_DIR/agent-events.jsonl"
FAKE_CODEX_BIN="$AGG_DIR/fake-bin"
mkdir -p "$FAKE_CODEX_BIN"
install -m 0755 "$SCRIPT_DIR/fake-codex.sh" "$FAKE_CODEX_BIN/codex"
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" != "1" ]]; then
    install -m 0755 "$SCRIPT_DIR/fake-codex.sh" "$FAKE_CODEX_BIN/opencode"
fi
export PATH="$FAKE_CODEX_BIN:$PATH"
export E2E_AGENT_LOG="$AGENT_EVENT_LOG"
export E2E_SOURCE_WORKTREE="$HANDOFF_WORKTREE"
export E2E_ROOT_ONLY_DIRTY_FILE="$ROOT_ONLY_DIRTY_FILE"
export E2E_HANDOFF_HEAD_FILE="$HANDOFF_HEAD_FILE"
export E2E_MOCK_URL="$AGG_MOCK_URL"
export E2E_MCP_SOCKET="$AGG_REPO/.exo/server.sock"
export E2E_MOCK_LOG="$AGG_DIR/mock.log"
python3 - "$AGG_REPO/.git/hooks/post-checkout" "$HANDOFF_WORKTREE" "$ROOT_ONLY_DIRTY_FILE" \
    "$ROOT_DIRTY_MARKER" "$HANDOFF_HEAD_FILE" <<'PY'
import shlex
import sys
from pathlib import Path

hook_path, source_worktree, root_dirty_file, marker, head_file = sys.argv[1:]
hook = Path(hook_path)
hook.parent.mkdir(parents=True, exist_ok=True)
hook.write_text(
    "#!/bin/sh\n"
    "set -eu\n"
    "source=$(git rev-parse --show-toplevel)\n"
    f"if [ \"$source\" = {shlex.quote(source_worktree)} ] && [ ! -e {shlex.quote(marker)} ]; then\n"
    f"  printf '%s\\n' post-handoff-root-only > {shlex.quote(root_dirty_file)}\n"
    f"  git rev-parse HEAD > {shlex.quote(head_file)}\n"
    f"  : > {shlex.quote(marker)}\n"
    "fi\n",
    encoding="utf-8",
)
hook.chmod(0o755)
PY

LEGACY_LOCK_CONTENTS="legacy index lock evidence requiring explicit operator authorization"
printf '%s' "$LEGACY_LOCK_CONTENTS" > "$AGG_REPO/.git/index.lock"
[[ -s "$AGG_REPO/.git/index.lock" ]] \
    || e2e_fail "failed to create the nonempty legacy native index lock"
e2e_log "Created an unowned legacy lock without synthesizing a managed ownership proof"
AGGREGATE_SERVER_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
cat > .exo/config.toml <<EOF
shell_command = "bash"
tmux_session = "$AGGREGATE_SESSION"
yolo = true
poll_interval = 1
port = $AGGREGATE_SERVER_PORT
spawn_agent_type = "codex"
forgejo_url = "$AGG_MOCK_URL"
forgejo_token = "test-token-e2e"
forgejo_reviewer_token = "reviewer-token-e2e"
worker_effort_level = "xhigh"

[reviewer]
agent_type = "codex"
model = "gpt-6.1-sol"
effort_level = "medium"
EOF

mkdir -p "$AGG_HOME/.codex"
cat > "$AGG_HOME/.codex/config.toml" <<'EOF'
model = "gpt-6-luna"
EOF
export CODEX_HOME="$AGG_HOME/.codex"
export EXOMONAD_CODEX_MODEL="gpt-6-luna"

LOCAL_EDIT_STATE_BEFORE="$(capture_local_edit_state)"
printf '%s\n' "$LOCAL_EDIT_STATE_BEFORE" > "$AGG_DIR/local-edits-before.json"
AGGREGATE_DIRTY_BEFORE="$LOCAL_EDIT_STATE_BEFORE"
e2e_log "Seeded staged, unstaged, deleted, tracked-ignored, nonignored-untracked, and ignored-untracked content for commit-all"
LOCAL_INDEX_AND_FILES_BEFORE="$(capture_index_and_worktree_bytes)"

tmux kill-session -t "$AGGREGATE_SESSION" 2>/dev/null || true
# Keep the test transport scoped to the session after the isolated server is
# created. This prevents Git selectors from being copied into its global env.
unset GIT_SSH_COMMAND E2E_GIT_REMOTE_DIR
BOOTSTRAP_WINDOW="$(tmux new-session -d -P -F '#{window_id}' -s "$AGGREGATE_SESSION" -n TL "exec sleep 300")"
tmux set-window-option -t "$BOOTSTRAP_WINDOW" remain-on-exit on
read -r BOOTSTRAP_PANE BOOTSTRAP_PANE_PID <<< "$(tmux display-message -p -t "$BOOTSTRAP_WINDOW" '#{pane_id} #{pane_pid}')"
BOOTSTRAP_SERVER_PID="$(tmux display-message -p -t "$AGGREGATE_SESSION" '#{pid}')"
python3 - "$AGG_REPO" "$AGGREGATE_SESSION" "$BOOTSTRAP_WINDOW" "$BOOTSTRAP_PANE" \
    "$BOOTSTRAP_PANE_PID" "$BOOTSTRAP_SERVER_PID" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
session, window, pane = sys.argv[2:5]
pane_pid, server_pid = (int(value) for value in sys.argv[5:7])

def start_ticks(pid: int) -> int:
    stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    fields = stat[stat.rfind(")") + 2 :].split()
    return int(fields[19])

root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text(encoding="utf-8"))
epoch = f"e2e-prior-root-{server_pid}-{pane_pid}"
target = {
    "schema_version": 1,
    "controller_epoch": epoch,
    "run_id": root["run_id"],
    "tmux_session": session,
    "window_id": window,
    "pane_id": pane,
    "pane_pid": pane_pid,
    "pane_start_ticks": start_ticks(pane_pid),
    "tmux_server_pid": server_pid,
    "tmux_server_start_ticks": start_ticks(server_pid),
}
root_dir = repo / ".exo/tl-loop/root"
(root_dir / "controller-target.json").write_text(json.dumps(target) + "\n", encoding="utf-8")
(repo / ".exo/tl-loop/root.controller-epoch").write_text(epoch + "\n", encoding="utf-8")
print(f"Seeded exact prior-controller fixture from observed tmux target {window}:{pane}")
PY
if tmux show-environment -g | cut -d= -f1 | grep -q '^GIT_'; then
    e2e_fail "isolated Phase 8 tmux server inherited a Git environment override"
fi
tmux set-environment -t "$AGGREGATE_SESSION" GIT_SSH_COMMAND "$AGG_DIR/git-ssh"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_GIT_REMOTE_DIR "$AGG_REMOTE"
tmux set-environment -t "$AGGREGATE_SESSION" PATH "$PATH"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_AGENT_LOG "$AGENT_EVENT_LOG"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_SOURCE_WORKTREE "$HANDOFF_WORKTREE"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_ROOT_ONLY_DIRTY_FILE "$ROOT_ONLY_DIRTY_FILE"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_HANDOFF_HEAD_FILE "$HANDOFF_HEAD_FILE"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_MOCK_URL "$AGG_MOCK_URL"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_MCP_SOCKET "$AGG_REPO/.exo/server.sock"
tmux set-environment -t "$AGGREGATE_SESSION" E2E_AGG_REPO "$AGG_REPO"
# The accepted Kani declaration keeps its historical OpenCode route. The
# replacement invocation must use the operator's current Codex configuration.
tmux set-environment -t "$AGGREGATE_SESSION" CODEX_HOME "$CODEX_HOME"
tmux set-environment -t "$AGGREGATE_SESSION" HOME "$AGG_HOME"
[[ "$(tmux show-environment -t "$AGGREGATE_SESSION" GIT_SSH_COMMAND)" == \
    "GIT_SSH_COMMAND=$AGG_DIR/git-ssh" ]] \
    || e2e_fail "aggregate tmux session did not retain its isolated Git transport"
tmux send-keys -t "$BOOTSTRAP_PANE" C-c
for _ in $(seq 1 30); do
    [[ "$(tmux display-message -p -t "$BOOTSTRAP_PANE" '#{pane_dead}')" == "1" ]] && break
    sleep 0.1
done
[[ "$(tmux display-message -p -t "$BOOTSTRAP_PANE" '#{pane_dead}')" == "1" ]] \
    || e2e_fail "aggregate fixture did not stop the exact recorded prior controller pane"
DEAD_TL_WINDOW="$BOOTSTRAP_WINDOW"

CONTROLLER_EPOCH_PATH="$AGG_REPO/.exo/tl-loop/root.controller-epoch"
PRE_RECOVERY_CONTROLLER_EPOCH="$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)"
PRE_REFUSAL_RUN_SHA256="$(sha256sum "$AGG_REPO/.exo/tl-loop/root/run.json" | cut -d ' ' -f 1)"
PRE_REFUSAL_JOURNAL_SHA256="$(sha256sum "$AGG_REPO/.exo/tl-loop/root/action-journal.json" | cut -d ' ' -f 1)"
PRE_REFUSAL_LEDGER_SHA256="$(capture_ledger_segments_fingerprint "$AGG_REPO")"
PRE_REFUSAL_KANI_INVOCATION_SHA256="$(sha256sum "$AGG_REPO/.exo/agents/kani/invocation.json" | cut -d ' ' -f 1)"
AGG_INIT_STATUS=0
HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
    "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
    > "$AGG_DIR/init.log" 2>&1 || AGG_INIT_STATUS=$?
rg -Fq "server_build=\"$AGGREGATE_BUILD_ID\" controller_build=\"$AGGREGATE_BUILD_ID\"" "$AGG_DIR/init.log" \
    || { cat "$AGG_DIR/init.log"; e2e_fail "aggregate continuation binary/archive fingerprints did not match"; }
[[ "$AGG_INIT_STATUS" -ne 0 ]] \
    || e2e_fail "init succeeded despite an unattributed legacy lock"
rg -Fq 'exomonad git-lock inspect --project-root' "$AGG_DIR/init.log" \
    || { cat "$AGG_DIR/init.log"; e2e_fail "init omitted the supported legacy inspect command"; }
rg -Fq 'exomonad git-lock apply --project-root' "$AGG_DIR/init.log" \
    || { cat "$AGG_DIR/init.log"; e2e_fail "init omitted the supported legacy apply command"; }
rg -Fq -- '--writers-stopped' "$AGG_DIR/init.log" \
    || { cat "$AGG_DIR/init.log"; e2e_fail "init omitted explicit stopped-writer authorization"; }
[[ "$(cat "$AGG_REPO/.git/index.lock")" == "$LEGACY_LOCK_CONTENTS" ]] \
    || e2e_fail "initial init refusal changed the legacy lock bytes"
[[ "$(capture_index_and_worktree_bytes)" == "$LOCAL_INDEX_AND_FILES_BEFORE" ]] \
    || e2e_fail "initial init refusal changed the index or unrelated local files"
[[ "$(sha256sum "$AGG_REPO/.exo/tl-loop/root/run.json" | cut -d ' ' -f 1)" == "$PRE_REFUSAL_RUN_SHA256" ]] \
    || e2e_fail "initial init refusal changed the accepted root checkpoint"
[[ "$(sha256sum "$AGG_REPO/.exo/tl-loop/root/action-journal.json" | cut -d ' ' -f 1)" == "$PRE_REFUSAL_JOURNAL_SHA256" ]] \
    || e2e_fail "initial init refusal changed the durable action journal"
[[ "$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)" == "$PRE_RECOVERY_CONTROLLER_EPOCH" ]] \
    || e2e_fail "initial init refusal advanced the controller epoch"
[[ "$(capture_ledger_segments_fingerprint "$AGG_REPO")" == "$PRE_REFUSAL_LEDGER_SHA256" ]] \
    || e2e_fail "initial init refusal changed immutable ledger history"
[[ "$(sha256sum "$AGG_REPO/.exo/agents/kani/invocation.json" | cut -d ' ' -f 1)" == "$PRE_REFUSAL_KANI_INVOCATION_SHA256" ]] \
    || e2e_fail "initial init refusal changed the dormant Kani invocation"
CURRENT_TL_ID="$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_name} #{window_id} #{pane_dead}' | awk '$1 == "TL" { print $2, $3; exit }')"
[[ "$CURRENT_TL_ID" == "$DEAD_TL_WINDOW 1" ]] \
    || e2e_fail "legacy-lock refusal restarted or replaced the exited TL pane"
[[ "$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_name}' | grep -Fxc Server || true)" == "0" ]] \
    || e2e_fail "legacy-lock refusal started a Server before Git readiness"
[[ "$(tmux list-windows -t "$AGGREGATE_SESSION" -F '#{window_name}' | grep -Fxc Watcher || true)" == "0" ]] \
    || e2e_fail "legacy-lock refusal started a Watcher before Git readiness"
HOME="$AGG_HOME" "$EXOMONAD_BIN" git-lock inspect --project-root "$AGG_REPO" \
    > "$AGG_DIR/legacy-inspect.log" 2>&1 \
    || { cat "$AGG_DIR/legacy-inspect.log"; e2e_fail "actual binary legacy inspection failed"; }
LEGACY_FINGERPRINT="$(python3 -c 'import pathlib,re,sys; m=re.search(r"\"recovery_fingerprint\"\s*:\s*\"([0-9a-f]{64})\"", pathlib.Path(sys.argv[1]).read_text()); print(m.group(1) if m else "")' "$AGG_DIR/legacy-inspect.log")"
[[ "$LEGACY_FINGERPRINT" =~ ^[0-9a-f]{64}$ ]] \
    || { cat "$AGG_DIR/legacy-inspect.log"; e2e_fail "legacy inspection did not return a valid fingerprint"; }
python3 - "$AGG_DIR/legacy-inspect.log" <<'PY' \
    || e2e_fail "legacy inspection did not report a clear, unowned managed scope"
import json
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8")
report, _ = json.JSONDecoder().raw_decode(text)
assert report["matching_managed_proof"] is False
assert report["managed_activity"]["status"] == "clear"
assert report["lock"]["size"] > 0
PY
[[ "$(cat "$AGG_REPO/.git/index.lock")" == "$LEGACY_LOCK_CONTENTS" ]] \
    || e2e_fail "read-only legacy inspection changed lock bytes"
[[ "$(capture_index_and_worktree_bytes)" == "$LOCAL_INDEX_AND_FILES_BEFORE" ]] \
    || e2e_fail "read-only legacy inspection changed the index or local files"
[[ "$(capture_ledger_segments_fingerprint "$AGG_REPO")" == "$PRE_REFUSAL_LEDGER_SHA256" ]] \
    || e2e_fail "read-only legacy inspection wrote recovery history"
HOME="$AGG_HOME" "$EXOMONAD_BIN" git-lock apply --project-root "$AGG_REPO" \
    --expected-fingerprint "$LEGACY_FINGERPRINT" --writers-stopped \
    > "$AGG_DIR/legacy-apply.log" 2>&1 \
    || { cat "$AGG_DIR/legacy-apply.log"; e2e_fail "authorized actual-binary legacy recovery failed"; }
rg -Fq 'Legacy Git lock recovered:' "$AGG_DIR/legacy-apply.log" \
    || { cat "$AGG_DIR/legacy-apply.log"; e2e_fail "legacy apply omitted its durable receipt"; }
assert_legacy_recovery_receipt "$AGG_REPO" "$LEGACY_LOCK_CONTENTS" "$LEGACY_FINGERPRINT"
[[ "$(capture_local_edit_state)" == "$LOCAL_EDIT_STATE_BEFORE" ]] \
    || e2e_fail "legacy recovery changed staged, unstaged, or untracked edits"
[[ "$(git -C "$AGG_REPO" rev-parse main)" == "$AGGREGATE_REMOTE_HEAD" ]] \
    || e2e_fail "init refusal or legacy inspection changed the already-synchronized parent branch"
[[ "$(git -C "$AGG_REPO" rev-parse origin/main)" == "$AGGREGATE_REMOTE_HEAD" ]] \
    || e2e_fail "legacy recovery changed the remote merge observation"
e2e_log "Actual init refused the legacy lock; compiled inspect/apply recovered approved fingerprint $LEGACY_FINGERPRINT"

# The blocker-only acceptance keeps #814 active before first replay. The normal
# aggregate run leaves the failure proof available for its ordered retry path.
# Keep server and init on the same accepted workspace route configuration.
# Per-command overrides here changed server provenance without changing init.
PHASE8_SERVER_COMMAND="EXOMONAD_TMUX_SESSION=$AGGREGATE_SESSION $EXOMONAD_BIN serve"
tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_SERVER_COMMAND"
tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
for _ in $(seq 1 100); do
    if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
    then
        break
    fi
    sleep 0.1
done
if [[ ! -S "$AGG_REPO/.exo/server.sock" ]]; then
    tmux capture-pane -p -t "$AGGREGATE_SESSION:Server" \
        > "$AGG_DIR/server-pane-no-socket.log" 2>&1 || true
    cat "$AGG_DIR/server-pane-no-socket.log"
    e2e_fail "disposable Phase 8 server did not create its MCP socket"
fi
KANI_BLOCKER_EVENT_ID=""
KANI_BLOCKER_RUN_SEQ=""
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    TERMINAL_SEED_ARGS=()
    if [[ "${E2E_HISTORICAL_PARENT_STALL:-0}" == "1" ]]; then
        TERMINAL_SEED_ARGS+=(--historical-parent-stall)
    fi
    python3 "$SCRIPT_DIR/configured-owner-resume.py" seed-terminal \
        --repo "$AGG_REPO" --output "$AGG_DIR/preexisting-opencode-owner.json" \
        "${TERMINAL_SEED_ARGS[@]}" \
        > "$AGG_DIR/preexisting-opencode-owner-seed.json" \
        || { cat "$AGG_DIR/preexisting-opencode-owner-seed.json"; e2e_fail "failed to seed historical accepted OpenCode records and terminal provider failure"; }
    PYTHONPATH="$PROJECT_ROOT" python3 -m tl_loop gate \
        --project-root "$AGG_REPO" --run-id kani --parent-run-id root \
        --name "tl-terminal-owner-recovery-issue-814-substitution-model-kani" --reject \
        > "$AGG_DIR/reject-terminal-recovery-gate.log" 2>&1 \
        || { cat "$AGG_DIR/reject-terminal-recovery-gate.log"; e2e_fail "could not record the disposable operator rejection before route recovery"; }
    # The fixture writes a historical owner after the server's startup scan.
    # Restart only the disposable server so its in-memory resolver loads that
    # persisted identity before the production controller attempts recovery.
    tmux send-keys -t "$AGGREGATE_SESSION:Server" C-c
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "Phase 8 server did not release its socket before loading the seeded owner"
    tmux kill-window -t "$AGGREGATE_SESSION:Server" 2>/dev/null || true
    tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_SERVER_COMMAND"
    tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
    for _ in $(seq 1 100); do
        if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
        then
            break
        fi
        sleep 0.1
    done
    [[ -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "Phase 8 server did not reload the seeded historical owner"
    [[ ! -e "$FAKE_CODEX_BIN/opencode" ]] \
        || e2e_fail "terminal-provider acceptance must not install an OpenCode executable"
    REJECTED_KANI_SPAWN_SHA256="$(python3 - "$AGG_DIR/preexisting-opencode-owner.json" <<'PY2'
import hashlib
import json
import sys
from pathlib import Path

record = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
print(hashlib.sha256(json.dumps(record["accepted_spawn_journal"], sort_keys=True, separators=(",", ":")).encode()).hexdigest())
PY2
)"
elif [[ "${E2E_BLOCKER_ONLY:-0}" == "1" ]]; then
    read -r KANI_BLOCKER_EVENT_ID KANI_BLOCKER_RUN_SEQ < <(emit_active_kani_blocker)
    e2e_log "Emitted active event-shaped blocker $KANI_BLOCKER_EVENT_ID at ledger sequence $KANI_BLOCKER_RUN_SEQ before controller continuation"
fi

if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" && "${E2E_BLOCKER_ONLY:-0}" != "1" ]]; then
    # Keep an unrelated selected pane alive while the disposable Server exits.
    # The workspace shutdown targets only the recorded root controller pane;
    # this pane keeps the tmux session available for the server-only restart
    # and ensures selected-pane routing cannot stand in for controller identity.
    tmux new-window -d -t "$AGGREGATE_SESSION" -n RecoveryKeeper "exec sleep 600"
    tmux select-window -t "$AGGREGATE_SESSION:RecoveryKeeper"
    RECOVERY_KEEPER_PANE="$(tmux display-message -p -t "$AGGREGATE_SESSION:RecoveryKeeper" '#{pane_id}')"
    [[ -n "$RECOVERY_KEEPER_PANE" ]] \
        || e2e_fail "could not establish the unrelated selected recovery pane"
    (
        cd "$AGG_REPO"
        HOME="$AGG_HOME" "$EXOMONAD_BIN" shutdown --workspace
    ) > "$AGG_DIR/prior-workspace-shutdown.log" 2>&1 \
        || { cat "$AGG_DIR/prior-workspace-shutdown.log"; e2e_fail "explicit disposable workspace shutdown did not complete"; }
    python3 - "$AGG_REPO" <<'PY' \
        || e2e_fail "explicit workspace shutdown did not retain completion for the exact old controller"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
target = json.loads((repo / ".exo/tl-loop/root/controller-target.json").read_text())
shutdown = json.loads((repo / ".exo/controller-lifecycle/workspace-shutdown.json").read_text())
assert shutdown["phase"] == "complete"
assert shutdown["target"]["controller_epoch"] == target["controller_epoch"]
assert shutdown["target"]["window_id"] == target["window_id"]
assert shutdown["target"]["pane_id"] == target["pane_id"]
PY
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "explicit workspace shutdown did not retire the disposable Server socket"
    assert_one_live_window RecoveryKeeper
    [[ "$(tmux display-message -p -t "$AGGREGATE_SESSION" '#{window_name}')" == "RecoveryKeeper" ]] \
        || e2e_fail "workspace shutdown changed the selected unrelated pane"
    tmux kill-window -t "$AGGREGATE_SESSION:Server" 2>/dev/null || true
    tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_SERVER_COMMAND"
    tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
    for _ in $(seq 1 100); do
        if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
        then
            break
        fi
        sleep 0.1
    done
    [[ -S "$AGG_REPO/.exo/server.sock" ]] \
        || { tmux capture-pane -p -t "$AGGREGATE_SESSION:Server" > "$AGG_DIR/server-pane-no-socket.log" 2>&1 || true; cat "$AGG_DIR/server-pane-no-socket.log"; e2e_fail "Server did not restart after the completed workspace shutdown"; }
    assert_one_live_window RecoveryKeeper
    [[ "$(tmux display-message -p -t "$AGGREGATE_SESSION" '#{window_name}')" == "RecoveryKeeper" ]] \
        || e2e_fail "server restart changed the selected unrelated pane"
    e2e_log "Completed explicit workspace shutdown and server-only restart before init continuation"
fi

AGG_INIT_STATUS=0
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" && "${E2E_BLOCKER_ONLY:-0}" != "1" ]]; then
    run_init_with_interrupted_handoff
else
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init.log" 2>&1 || AGG_INIT_STATUS=$?
fi
if [[ "${E2E_BLOCKER_ONLY:-0}" == "1" ]]; then
    assert_blocked_human_gate_hold "$AGG_INIT_STATUS" "$AGG_DIR/init.log" \
        "$AGG_REPO/.exo/tl-loop/root/controller-output.log"
else
    assert_init_status "$AGG_INIT_STATUS" "$AGG_DIR/init.log" "aggregate init --continue after legacy recovery"
fi
[[ "$(rg -F -c 'Recovered a proven orphan native Git lock' "$AGG_DIR/init.log" || printf '0')" == "0" ]] \
    || { cat "$AGG_DIR/init.log"; e2e_fail "legacy lock was misreported as a managed orphan"; }
[[ "$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)" != "$PRE_RECOVERY_CONTROLLER_EPOCH" ]] \
    || e2e_fail "post-recovery init did not start the fresh controller to reconcile the root run"
if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
    read -r COMPOSED_OLD_WINDOW COMPOSED_OLD_PANE COMPOSED_OLD_PANE_PID COMPOSED_OLD_PANE_TICKS \
        COMPOSED_OLD_EPOCH COMPOSED_OLD_SERVER_PID COMPOSED_OLD_SERVER_TICKS \
        < <(composed_target_fields "$AGG_REPO/.exo/tl-loop/root/controller-target.json")
    [[ -n "$COMPOSED_OLD_WINDOW" && -n "$COMPOSED_OLD_PANE" && -n "$COMPOSED_OLD_EPOCH" ]] \
        || e2e_fail "composed run could not record the accepted controller target before restart"
    e2e_log "Recorded accepted controller target $COMPOSED_OLD_WINDOW/$COMPOSED_OLD_PANE pane=$COMPOSED_OLD_PANE_PID/$COMPOSED_OLD_PANE_TICKS epoch=$COMPOSED_OLD_EPOCH"
fi
assert_one_live_window Server
if [[ -n "$KANI_BLOCKER_EVENT_ID" && -n "$KANI_BLOCKER_RUN_SEQ" ]]; then
    assert_active_kani_blocker_replayed "$KANI_BLOCKER_EVENT_ID" "$KANI_BLOCKER_RUN_SEQ"
fi
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    TERMINAL_GATE_RECORDED=""
    for _ in $(seq 1 400); do
        TERMINAL_GATE_RECORDED="$(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path

run_path = Path(sys.argv[1]) / ".exo/tl-loop/root/kani/run.json"
try:
    run = json.loads(run_path.read_text())
except (OSError, json.JSONDecodeError):
    raise SystemExit(0)
leaf = run.get("slices", {}).get("issue-814-substitution-model-kani", {})
evidence = (leaf.get("recovery") or {}).get("evidence") or {}
gate_name = "tl-terminal-owner-recovery-issue-814-substitution-model-kani"
gate = next((row for row in run.get("gates", []) if row.get("name") == gate_name), {})
if gate.get("status") == "rejected" and isinstance(
    evidence.get("terminal_owner_recovery_gate_rejection"), dict
):
    print("recorded")
PY
        2>/dev/null)" || TERMINAL_GATE_RECORDED=""
        [[ "$TERMINAL_GATE_RECORDED" == "recorded" ]] && break
        sleep 0.1
    done
    [[ "$TERMINAL_GATE_RECORDED" == "recorded" ]] \
        || { cat "$AGG_REPO/.exo/tl-loop/root/controller-output.log" 2>/dev/null || true; e2e_fail "controller did not durably preserve the rejected terminal recovery gate"; }
    python3 - "$AGG_REPO" "$AGG_DIR/preexisting-opencode-owner.json" <<'PY' \
        || e2e_fail "controller issued a resume before explicit fixture approval"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
baseline = json.loads(Path(sys.argv[2]).read_text())
journal = json.loads((repo / ".exo/tl-loop/root/kani/action-journal.json").read_text())
assert not [row for row in journal if row.get("operation") == "resume_blocked_leaf"], journal
owner = Path(baseline["owner_dir"])
assert json.loads((owner / "invocation.json").read_text()) == baseline["prior_invocation"]
PY
    PYTHONPATH="$PROJECT_ROOT" python3 -m tl_loop gate \
        --project-root "$AGG_REPO" --run-id kani --parent-run-id root \
        --name "tl-terminal-owner-recovery-issue-814-substitution-model-kani" --approve \
        > "$AGG_DIR/approve-terminal-recovery-gate.log" 2>&1 \
        || { cat "$AGG_DIR/approve-terminal-recovery-gate.log"; e2e_fail "could not explicitly approve the disposable terminal-owner route recovery"; }
    python3 - "$AGG_REPO" "$AGG_DIR/terminal-recovery-approval.json" \
        "tl-terminal-owner-recovery-issue-814-substitution-model-kani" <<'PY' \
        || e2e_fail "explicit terminal-recovery gate decision could not be retained"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
output = Path(sys.argv[2])
gate_name = sys.argv[3]
run = json.loads((repo / ".exo/tl-loop/root/kani/run.json").read_text())
gate = next((row for row in run.get("gates", []) if row.get("name") == gate_name), None)
leaf = run.get("slices", {}).get("issue-814-substitution-model-kani", {})
recovery_evidence = (leaf.get("recovery") or {}).get("evidence") or {}
rejection = recovery_evidence.get("terminal_owner_recovery_gate_rejection")
assert gate and gate.get("status") == "approved", "terminal gate is not explicitly approved"
assert isinstance(rejection, dict) and rejection.get("status") == "rejected"
assert rejection.get("gate_name") == gate_name
approved_at = run.get("state_version")
rejected_at = rejection.get("state_version")
assert type(approved_at) is int and type(rejected_at) is int and approved_at > rejected_at
output.write_text(json.dumps({
    "gate_name": gate_name,
    "gate_status": gate["status"],
    "rejection": rejection,
    "authorization": {
        "gate_name": gate_name,
        "status": "approved",
        "rejected_state_version": rejected_at,
        "approved_state_version": approved_at,
    },
}, sort_keys=True, indent=2) + "\n")
PY
    APPROVED_CONTROLLER_TARGET="$(python3 - "$AGG_REPO" "$CONTROLLER_EPOCH_PATH" "$AGGREGATE_SESSION" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
epoch_path = Path(sys.argv[2])
session = sys.argv[3]
owner = json.loads((repo / ".exo/tl-loop/root/controller-target.json").read_text())
epoch = epoch_path.read_text().strip()
assert owner.get("tmux_session") == session, "controller owner belongs to another tmux session"
assert owner.get("controller_epoch") == epoch, "controller owner is not the current epoch"
print(owner["window_id"], owner["pane_id"], epoch)
PY
)" || e2e_fail "could not resolve the exact approved controller target"
    read -r APPROVED_CONTROLLER_WINDOW APPROVED_CONTROLLER_PANE APPROVED_CONTROLLER_EPOCH \
        <<< "$APPROVED_CONTROLLER_TARGET"
    APPROVED_CONTROLLER_PANE_ROWS="$(tmux list-panes -s -t "$AGGREGATE_SESSION" \
        -F '#{window_id} #{pane_id} #{pane_dead}' \
        | awk -v window="$APPROVED_CONTROLLER_WINDOW" -v pane="$APPROVED_CONTROLLER_PANE" \
            '$1 == window && $2 == pane { print $0 }')"
    [[ "$(printf '%s\n' "$APPROVED_CONTROLLER_PANE_ROWS" | awk 'NF { count += 1 } END { print count + 0 }')" == "1" ]] \
        || e2e_fail "approved controller pane is absent or ambiguous"
    python3 - "$AGG_REPO" "$AGG_DIR/preexisting-opencode-owner.json" <<'PY' \
        || e2e_fail "explicit approval unexpectedly launched a successor before fresh startup replay"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
baseline = json.loads(Path(sys.argv[2]).read_text())
journal = json.loads((repo / ".exo/tl-loop/root/kani/action-journal.json").read_text())
assert not [row for row in journal if row.get("operation") == "resume_blocked_leaf"], journal
owner = Path(baseline["owner_dir"])
assert json.loads((owner / "invocation.json").read_text()) == baseline["prior_invocation"]
PY
    APPROVED_SHUTDOWN_STATUS=0
    (
        cd "$AGG_REPO"
        HOME="$AGG_HOME" "$EXOMONAD_BIN" shutdown --workspace
    ) > "$AGG_DIR/shutdown-after-terminal-approval.log" 2>&1 \
        || APPROVED_SHUTDOWN_STATUS=$?
    [[ "$APPROVED_SHUTDOWN_STATUS" == "0" ]] \
        || { cat "$AGG_DIR/shutdown-after-terminal-approval.log"; e2e_fail "supported workspace shutdown did not stop the approved recovery controller"; }
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "approved terminal-recovery workspace shutdown did not stop the Server"
    APPROVED_CONTROLLER_PANE_AFTER_SHUTDOWN="$(tmux list-panes -s -t "$AGGREGATE_SESSION" \
        -F '#{window_id} #{pane_id} #{pane_dead}' \
        | awk -v window="$APPROVED_CONTROLLER_WINDOW" -v pane="$APPROVED_CONTROLLER_PANE" \
            '$1 == window && $2 == pane { print $3 }')"
    [[ "$APPROVED_CONTROLLER_PANE_AFTER_SHUTDOWN" != "0" ]] \
        || e2e_fail "workspace shutdown left the exact approved controller pane live"
    assert_one_live_window RecoveryKeeper
    tmux kill-window -t "$AGGREGATE_SESSION:Server" 2>/dev/null || true
    python3 "$SCRIPT_DIR/configured-owner-resume.py" seed-wrong-route-successor \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/preexisting-opencode-owner.json" \
        > "$AGG_DIR/legacy-wrong-route-successor-seed.json" \
        || { cat "$AGG_DIR/legacy-wrong-route-successor-seed.json"; e2e_fail "could not seed the exact f446-to-f285 legacy route mismatch after explicit gate approval"; }
    e2e_log "Seeded immutable Luna/xhigh generation-1 intent and terminal Sol/xhigh generation-2 successor; generation 1 remains in the Kani checkpoint"
    if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
        e2e_log "PASS: COMPOSED-1 legacy spawn shape and stopped Sol successor"
    fi
    if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
        restart_entire_aggregate_tmux_server
    else
        tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_SERVER_COMMAND"
        tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
        for _ in $(seq 1 100); do
            if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
            then
                break
            fi
            sleep 0.1
        done
        [[ -S "$AGG_REPO/.exo/server.sock" ]] \
            || { tmux capture-pane -p -t "$AGGREGATE_SESSION:Server" > "$AGG_DIR/server-after-terminal-approval-restart.log" 2>&1 || true; cat "$AGG_DIR/server-after-terminal-approval-restart.log"; e2e_fail "Server did not restart after the approved recovery controller shutdown"; }
    fi
    if [[ "${E2E_REPEATED_ROUTE_TRANSITIONS:-0}" == "1" ]]; then
        run_repeated_route_transitions
    fi
    APPROVED_RESTART_STATUS=0
    if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
        run_composed_failed_startup_and_retry
        APPROVED_RESTART_STATUS="$COMPOSED_RETRY_STATUS"
    else
        HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" FORGEJO_REVIEWER_TOKEN="reviewer-token-e2e" \
            "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
            > "$AGG_DIR/init-after-terminal-approval.log" 2>&1 || APPROVED_RESTART_STATUS=$?
    fi
    assert_init_status "$APPROVED_RESTART_STATUS" "$AGG_DIR/init-after-terminal-approval.log" \
        "fresh init --continue after explicit terminal-recovery approval"
    [[ "$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)" != "$APPROVED_CONTROLLER_EPOCH" ]] \
        || { cat "$AGG_DIR/init-after-terminal-approval.log"; e2e_fail "approved recovery did not start a fresh controller invocation"; }
    rg -Fq "server_build=\"$AGGREGATE_BUILD_ID\" controller_build=\"$AGGREGATE_BUILD_ID\"" \
        "$AGG_DIR/init-after-terminal-approval.log" \
        || { cat "$AGG_DIR/init-after-terminal-approval.log"; e2e_fail "approved recovery used an unexpected runtime artifact"; }
    assert_one_live_window Server
    e2e_log "Disposable terminal-owner recovery proceeded only after recorded rejection, explicit fresh approval, supported workspace shutdown, and a new controller startup"
    if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
        assert_composed_luna_worker
        assert_composed_shutdown_continue
    fi
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-controller \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/preexisting-opencode-owner.json" \
        --gate-approval "$AGG_DIR/terminal-recovery-approval.json" \
        --output "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume.stdout"; e2e_fail "controller did not recover the accepted terminal OpenCode owner through Codex and reviewer flow"; }
    python3 "$SCRIPT_DIR/reference-gitlinks.py" verify \
        --repo "$KANI_WORKTREE" --baseline "$REFERENCE_GITLINKS"
elif [[ "${E2E_BLOCKER_ONLY:-0}" == "1" ]]; then
    # Seed the historical owner only after both child and parent projections
    # have durably consumed the blocker. A live owner must not affect routing
    # or acknowledgment of the event that predates it.
    tmux send-keys -t "$AGGREGATE_SESSION:Server" C-c
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "Codex server did not release its socket before historical owner setup"
    tmux kill-window -t "$AGGREGATE_SESSION:Server" 2>/dev/null || true
    python3 - "$AGG_REPO/.exo/config.toml" <<'PY'
import sys
from pathlib import Path

path = Path(sys.argv[1])
text = path.read_text(encoding="utf-8")
assert text.count('worker_effort_level = "xhigh"') == 1
path.write_text(text.replace('worker_effort_level = "xhigh"', 'worker_effort_level = "high"'), encoding="utf-8")
PY
    PHASE8_OPENCODE_SERVER_COMMAND="EXOMONAD_TMUX_SESSION=$AGGREGATE_SESSION EXOMONAD_ROOT_AGENT_TYPE=codex EXOMONAD_SPAWN_AGENT_TYPE=opencode EXOMONAD_WORKER_MODEL=opencode-go/deepseek-v4.1-flash EXOMONAD_WORKER_EFFORT_LEVEL=high EXOMONAD_REVIEWER_AGENT_TYPE=codex EXOMONAD_CODEX_MODEL=gpt-6-luna $EXOMONAD_BIN serve"
    tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_OPENCODE_SERVER_COMMAND"
    tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
    for _ in $(seq 1 100); do
        if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
        then
            break
        fi
        sleep 0.1
    done
    [[ -S "$AGG_REPO/.exo/server.sock" ]] || e2e_fail "historical OpenCode server did not create its MCP socket"
    python3 "$SCRIPT_DIR/configured-owner-resume.py" seed \
        --repo "$AGG_REPO" --output "$AGG_DIR/preexisting-opencode-owner.json" \
        > "$AGG_DIR/preexisting-opencode-owner-seed.json" \
        || { cat "$AGG_DIR/preexisting-opencode-owner-seed.json"; e2e_fail "failed to create a real historical OpenCode #814 owner"; }
    tmux send-keys -t "$AGGREGATE_SESSION:Server" C-c
    for _ in $(seq 1 100); do
        [[ ! -S "$AGG_REPO/.exo/server.sock" ]] && break
        sleep 0.1
    done
    [[ ! -S "$AGG_REPO/.exo/server.sock" ]] \
        || e2e_fail "historical OpenCode server did not release its socket before route migration"
    tmux kill-window -t "$AGGREGATE_SESSION:Server" 2>/dev/null || true
    python3 - "$AGG_REPO/.exo/config.toml" <<'PY'
import sys
from pathlib import Path

path = Path(sys.argv[1])
text = path.read_text(encoding="utf-8")
assert text.count('worker_effort_level = "high"') == 1
path.write_text(text.replace('worker_effort_level = "high"', 'worker_effort_level = "xhigh"'), encoding="utf-8")
PY
    tmux new-window -d -t "$AGGREGATE_SESSION" -n Server -c "$AGG_REPO" "$PHASE8_SERVER_COMMAND"
    tmux set-window-option -t "$AGGREGATE_SESSION:Server" remain-on-exit on
    for _ in $(seq 1 100); do
        if python3 - "$AGG_REPO/.exo/server.sock" <<'PY' >/dev/null 2>&1
import socket
import sys

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.settimeout(0.2)
client.connect(sys.argv[1])
client.close()
PY
        then
            break
        fi
        sleep 0.1
    done
    [[ -S "$AGG_REPO/.exo/server.sock" ]] || e2e_fail "configured Codex server did not restart after owner setup"
    PYTHONPATH="$PROJECT_ROOT" python3 -m tl_loop gate --project-root "$AGG_REPO" --run-id root \
        --name "tl-ordered-child-recovery-kani" --approve \
        > "$AGG_DIR/approve-kani-ordered-recovery.log" 2>&1 \
        || { cat "$AGG_DIR/approve-kani-ordered-recovery.log"; e2e_fail "could not approve the retained ordered Kani recovery gate"; }
    PYTHONPATH="$PROJECT_ROOT" python3 -m tl_loop gate --project-root "$AGG_REPO" --run-id kani --parent-run-id root \
        --name "tl-dispatch-failed-issue-814-substitution-model-kani" --approve \
        > "$AGG_DIR/approve-kani-dispatch-recovery.log" 2>&1 \
        || { cat "$AGG_DIR/approve-kani-dispatch-recovery.log"; e2e_fail "could not approve the retained Kani dispatch recovery gate"; }
    BLOCKER_INIT_STATUS=0
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init-blocker-controller-recovery.log" 2>&1 || BLOCKER_INIT_STATUS=$?
    assert_init_status "$BLOCKER_INIT_STATUS" "$AGG_DIR/init-blocker-controller-recovery.log" \
        "controller recovery of active #814 human gate"
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-controller \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/preexisting-opencode-owner.json" \
        --gate-approval "$AGG_DIR/terminal-recovery-approval.json" \
        --output "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume.stdout"; e2e_fail "controller did not checkpoint the resumed Codex owner and publication"; }
    ROOT_EPOCH_AFTER_BLOCKER="$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)"
    BLOCKER_EFFECTS_BEFORE="$AGG_DIR/blocker-effects-before-repeat.json"
    # Agent actions can complete asynchronously between init invocations; the
    # owner verifier checks exact worker/reviewer counts instead of log bytes.
    python3 - "$AGG_REPO" "$AGG_DIR/mock.log" "$BLOCKER_EFFECTS_BEFORE" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

repo, mock_log, output = map(Path, sys.argv[1:])
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
kani = json.loads((root_dir / "kani/run.json").read_text())
leaf = kani["slices"]["issue-814-substitution-model-kani"]
def digest(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None
def remote_mutations(path: Path) -> dict[str, int]:
    counts = {"publications": 0, "merges": 0}
    if not path.is_file():
        return counts
    for line in path.read_text(encoding="utf-8").splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        request_path = str(row.get("path", "")).split("?", 1)[0]
        if row.get("method") == "POST" and request_path.endswith("/api/v1/repos/owner/repo/pulls"):
            counts["publications"] += 1
        if row.get("method") == "POST" and "/api/v1/repos/owner/repo/pulls/" in request_path and request_path.endswith("/merge"):
            counts["merges"] += 1
    return counts
def journal_effect_fingerprint(path: Path) -> str | None:
    if not path.is_file():
        return None
    entries = json.loads(path.read_text(encoding="utf-8"))
    stable_effects = [
        entry for entry in entries
        if not (
            entry.get("operation") == "emit_controller_event"
            and isinstance(entry.get("arguments"), dict)
            and entry["arguments"].get("event_type") in {
                "tl.phase_changed",
                "tl.recovery_boundary",
            }
        )
    ]
    encoded = json.dumps(stable_effects, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest()

ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
dispatch_events = [
    row for row in ledger
    if row.get("type") in {
        "tl.dispatch_intended",
        "tl.spawn_requested",
        "tl.spawn_request_accepted",
        "tl.dispatch_confirmed",
    }
    and isinstance(row.get("data"), dict)
    and row["data"].get("slice_id") == "issue-814-substitution-model-kani"
]
output.write_text(json.dumps({
    "root_journal_effects": journal_effect_fingerprint(root_dir / "action-journal.json"),
    "kani_invocation": digest(repo / ".exo/agents/kani/invocation.json"),
    "kani_identity": digest(repo / ".exo/agents/kani/identity.json"),
    "leaf_attempts": leaf["attempts"],
    "leaf_status": leaf["status"],
    "leaf_recovery_phase": leaf.get("recovery", {}).get("phase"),
    "leaf_pr_number": leaf.get("pr_number"),
    "leaf_head_sha": leaf.get("head_sha"),
    "leaf_dispatch_agent_id": leaf.get("dispatch_agent_id"),
    "leaf_dispatch_invocation_id": leaf.get("dispatch_invocation_id"),
    "leaf_dispatch_intent_id": leaf.get("dispatch_intent_id"),
    "leaf_dispatch_generation": leaf.get("dispatch_generation"),
    "kani_dispatch_intent_id": root["slices"]["kani"].get("dispatch_intent_id"),
    "kani_dispatch_invocation_id": root["slices"]["kani"].get("dispatch_invocation_id"),
    "dispatch_event_ids": [row.get("event_id") for row in dispatch_events],
    "remote_mutations": remote_mutations(mock_log),
}, sort_keys=True) + "\n", encoding="utf-8")
PY
    REPEAT_BLOCKER_STATUS=0
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init-blocker-repeat.log" 2>&1 || REPEAT_BLOCKER_STATUS=$?
    assert_init_status "$REPEAT_BLOCKER_STATUS" "$AGG_DIR/init-blocker-repeat.log" \
        "repeat init --continue with active #814 human gate"
    assert_kani_blocker_acknowledged_once "$KANI_BLOCKER_EVENT_ID" "$KANI_BLOCKER_RUN_SEQ"
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-repeat \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume-repeat.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume-repeat.stdout"; e2e_fail "repeat init duplicated the same-checkpoint Codex owner, PR or review"; }
    [[ "$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)" == "$ROOT_EPOCH_AFTER_BLOCKER" ]] \
        || e2e_fail "repeat init replaced the controller that still owns the recovered Kani stage"
    assert_one_live_window TL
    python3 - "$AGG_REPO" "$AGG_DIR/mock.log" "$BLOCKER_EFFECTS_BEFORE" <<'PY' \
        || e2e_fail "repeat blocker continuation duplicated work or rewrote historical effects"
import hashlib
import json
import sys
from pathlib import Path

repo, mock_log, before_path = map(Path, sys.argv[1:])
before = json.loads(before_path.read_text(encoding="utf-8"))
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
kani = json.loads((root_dir / "kani/run.json").read_text())
leaf = kani["slices"]["issue-814-substitution-model-kani"]
publication = leaf.get("publication") or {}
handoff = leaf.get("handoff") or {}
def digest(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None
def remote_mutations(path: Path) -> dict[str, int]:
    counts = {"publications": 0, "merges": 0}
    if not path.is_file():
        return counts
    for line in path.read_text(encoding="utf-8").splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        request_path = str(row.get("path", "")).split("?", 1)[0]
        if row.get("method") == "POST" and request_path.endswith("/api/v1/repos/owner/repo/pulls"):
            counts["publications"] += 1
        if row.get("method") == "POST" and "/api/v1/repos/owner/repo/pulls/" in request_path and request_path.endswith("/merge"):
            counts["merges"] += 1
    return counts
def journal_effect_fingerprint(path: Path) -> str | None:
    if not path.is_file():
        return None
    entries = json.loads(path.read_text(encoding="utf-8"))
    stable_effects = [
        entry for entry in entries
        if not (
            entry.get("operation") == "emit_controller_event"
            and isinstance(entry.get("arguments"), dict)
            and entry["arguments"].get("event_type") in {
                "tl.phase_changed",
                "tl.recovery_boundary",
            }
        )
    ]
    encoded = json.dumps(stable_effects, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest()

ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text(encoding="utf-8").splitlines()
]
dispatch_events = [
    row for row in ledger
    if row.get("type") in {
        "tl.dispatch_intended",
        "tl.spawn_requested",
        "tl.spawn_request_accepted",
        "tl.dispatch_confirmed",
    }
    and isinstance(row.get("data"), dict)
    and row["data"].get("slice_id") == "issue-814-substitution-model-kani"
]
after = {
    "root_journal_effects": journal_effect_fingerprint(root_dir / "action-journal.json"),
    "kani_invocation": digest(repo / ".exo/agents/kani/invocation.json"),
    "kani_identity": digest(repo / ".exo/agents/kani/identity.json"),
    "leaf_attempts": leaf["attempts"],
    "leaf_status": leaf["status"],
    "leaf_recovery_phase": leaf.get("recovery", {}).get("phase"),
    "leaf_pr_number": leaf.get("pr_number"),
    "leaf_head_sha": leaf.get("head_sha"),
    "leaf_dispatch_agent_id": leaf.get("dispatch_agent_id"),
    "leaf_dispatch_invocation_id": leaf.get("dispatch_invocation_id"),
    "leaf_dispatch_intent_id": leaf.get("dispatch_intent_id"),
    "leaf_dispatch_generation": leaf.get("dispatch_generation"),
    "kani_dispatch_intent_id": root["slices"]["kani"].get("dispatch_intent_id"),
    "kani_dispatch_invocation_id": root["slices"]["kani"].get("dispatch_invocation_id"),
    "dispatch_event_ids": [row.get("event_id") for row in dispatch_events],
    "remote_mutations": remote_mutations(mock_log),
}
assert after == before, f"repeat continuation changed durable or external leaf effects: {before!r} -> {after!r}"
assert leaf["status"] != "blocked" and leaf.get("recovery") is None
assert leaf.get("dispatch_agent_id") and leaf.get("dispatch_invocation_id")
assert publication.get("pr_number") == leaf.get("pr_number")
assert publication.get("head_sha") and publication.get("invocation_id") == leaf.get("dispatch_invocation_id")
assert handoff.get("pr_number") == leaf.get("pr_number")
assert handoff.get("head_sha") == publication.get("head_sha")
assert handoff.get("invocation_id") == leaf.get("dispatch_invocation_id")
PY
    python3 - "$AGG_REPO" <<'PY' || e2e_fail "repeat blocker init released a later stage or duplicate worker"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
kani = json.loads((repo / ".exo/tl-loop/root/kani/run.json").read_text())
leaf = kani["slices"]["issue-814-substitution-model-kani"]
publication = leaf.get("publication") or {}
handoff = leaf.get("handoff") or {}
assert root["slices"]["kani"].get("dispatch_invocation_id")
assert root["current_order"] == 2
assert root["slices"]["handoff-proof"]["status"] == "pending"
assert leaf["status"] != "blocked" and leaf.get("recovery") is None
assert leaf.get("dispatch_agent_id") and leaf.get("dispatch_invocation_id")
assert publication.get("pr_number") == leaf.get("pr_number")
assert publication.get("head_sha") and publication.get("invocation_id") == leaf.get("dispatch_invocation_id")
assert handoff.get("pr_number") == leaf.get("pr_number")
assert handoff.get("head_sha") == publication.get("head_sha")
assert handoff.get("invocation_id") == leaf.get("dispatch_invocation_id")
PY
    ROOT_EPOCH_AFTER_FIRST_REPEAT="$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)"
    SECOND_REPEAT_STATUS=0
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init-blocker-second-repeat.log" 2>&1 || SECOND_REPEAT_STATUS=$?
    assert_init_status "$SECOND_REPEAT_STATUS" "$AGG_DIR/init-blocker-second-repeat.log" \
        "second repeat init --continue with active #814 human gate"
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-repeat \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume-second-repeat.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume-second-repeat.stdout"; e2e_fail "second repeat init duplicated owner, PR, review, or guidance effects"; }
    [[ "$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)" == "$ROOT_EPOCH_AFTER_FIRST_REPEAT" ]] \
        || e2e_fail "second repeat init replaced the controller that still owns the recovered Kani stage"
    assert_one_live_window TL
    echo "active blocker init-recovery E2E: passed"
    exit 0
fi
PULL_PUBLICATIONS_AFTER_START="$(count_pull_publications "$AGG_DIR/mock.log")"
(( PULL_PUBLICATIONS_AFTER_START <= PULL_PUBLICATIONS_BEFORE + 2 )) \
    || e2e_fail "first continuation published more than the recovered #814 and post-tidy leaf PRs"

if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    TERMINAL_RECOVERY_STATE=""
    for _ in $(seq 1 1200); do
        TERMINAL_RECOVERY_STATE="$(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path

root_dir = Path(sys.argv[1]) / ".exo/tl-loop/root"
try:
    root = json.loads((root_dir / "run.json").read_text())
    kani = json.loads((root_dir / "kani/run.json").read_text())
except (OSError, json.JSONDecodeError):
    print("waiting checkpoint-unavailable")
    raise SystemExit(0)
leaf = kani.get("slices", {}).get("issue-814-substitution-model-kani", {})
phase = root.get("fsm", {}).get("phase")
post = leaf.get("post_merge") or {}
architecture_post = root.get("slices", {}).get("architecture", {}).get("post_merge") or {}
ready = (
    phase == "tl_done"
    and root.get("slices", {}).get("architecture", {}).get("status") == "merged"
    and architecture_post.get("phase") == "complete"
    and root.get("slices", {}).get("kani", {}).get("status") == "merged"
    and leaf.get("status") == "merged"
    and post.get("phase") == "complete"
    and not any(
        node.get("name") == "handoff-proof"
        for node in (root.get("plan_manifest") or {}).get("nodes", [])
    )
    and "handoff-proof" not in root.get("slices", {})
)
print("ready" if ready else "waiting", phase, root.get("current_order"), leaf.get("status"), post.get("phase"))
PY
        2>/dev/null)" || TERMINAL_RECOVERY_STATE=""
        [[ "$TERMINAL_RECOVERY_STATE" == "ready "* ]] && break
        sleep 0.25
    done
    [[ "$TERMINAL_RECOVERY_STATE" == "ready "* ]] \
        || { cat "$AGG_REPO/.exo/tl-loop/root/controller-output.log" 2>/dev/null || true; e2e_fail "terminal-owner recovery did not complete the accepted Kani assignment: '$TERMINAL_RECOVERY_STATE'"; }
    wait_for_aggregate_tl_terminal "terminal-owner recovery"
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-controller \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/preexisting-opencode-owner.json" \
        --gate-approval "$AGG_DIR/terminal-recovery-approval.json" \
        --output "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume-terminal.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume-terminal.stdout"; e2e_fail "terminal recovery did not retain its final worker, reviewer and publication state"; }
    TERMINAL_CONTROLLER_EPOCH="$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)"
    TERMINAL_PANES_BEFORE="$(aggregate_tl_panes)"
    TERMINAL_EFFECTS_BEFORE="$AGG_DIR/terminal-effects-before-repeat.json"
    python3 - "$AGG_REPO" "$AGG_DIR/mock.log" "$TERMINAL_EFFECTS_BEFORE" "$LEAF_RECEIPT_SHA256" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

repo, mock_log, output = map(Path, sys.argv[1:4])
expected_architecture_receipt = sys.argv[4]
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
kani = json.loads((root_dir / "kani/run.json").read_text())
leaf = kani["slices"]["issue-814-substitution-model-kani"]
architecture = json.loads((root_dir / "architecture/run.json").read_text())
architecture_evidence = architecture["slices"]["issue-811"]["post_merge"]["evidence"]
assert hashlib.sha256(json.dumps(architecture_evidence, sort_keys=True, separators=(",", ":")).encode()).hexdigest() == expected_architecture_receipt
def digest(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None
def journal_digest(path: Path) -> str:
    rows = json.loads(path.read_text())
    stable = [row for row in rows if not (
        row.get("operation") == "emit_controller_event"
        and row.get("arguments", {}).get("event_type") in {"tl.phase_changed", "tl.recovery_boundary"}
    )]
    return hashlib.sha256(json.dumps(stable, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
remote = {"publications": 0, "merges": 0}
for line in mock_log.read_text().splitlines():
    try:
        row = json.loads(line)
    except json.JSONDecodeError:
        continue
    path = str(row.get("path", "")).split("?", 1)[0]
    if row.get("method") == "POST" and path.endswith("/api/v1/repos/owner/repo/pulls"):
        remote["publications"] += 1
    if row.get("method") == "POST" and "/api/v1/repos/owner/repo/pulls/" in path and path.endswith("/merge"):
        remote["merges"] += 1
ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text().splitlines()
]
dispatch = [
    row for row in ledger
    if row.get("type") in {"tl.dispatch_intended", "tl.spawn_requested", "tl.spawn_request_accepted", "tl.dispatch_confirmed"}
    and row.get("data", {}).get("slice_id") == "issue-814-substitution-model-kani"
]
output.write_text(json.dumps({
    "root_checkpoint": digest(root_dir / "run.json"),
    "child_checkpoint": digest(root_dir / "kani/run.json"),
    "child_journal": journal_digest(root_dir / "kani/action-journal.json"),
    "owner_invocation": digest(repo / ".exo/agents/issue-814-substitution-model-kani-opencode/invocation.json"),
    "dispatch_event_ids": [row.get("event_id") for row in dispatch],
    "dispatch_event_count": len(dispatch),
    "remote_mutations": remote,
    "leaf_pr": leaf.get("pr_number"),
    "leaf_head": (leaf.get("publication") or {}).get("head_sha"),
    "architecture_receipt": expected_architecture_receipt,
}, sort_keys=True, indent=2) + "\n")
PY
    REPEAT_TERMINAL_STATUS=0
    HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" \
        "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
        > "$AGG_DIR/init-terminal-repeat.log" 2>&1 || REPEAT_TERMINAL_STATUS=$?
    assert_init_status "$REPEAT_TERMINAL_STATUS" "$AGG_DIR/init-terminal-repeat.log" \
        "repeat init --continue after terminal-owner recovery"
    rg -Fq "server_build=\"$AGGREGATE_BUILD_ID\" controller_build=\"$AGGREGATE_BUILD_ID\"" "$AGG_DIR/init-terminal-repeat.log" \
        || { cat "$AGG_DIR/init-terminal-repeat.log"; e2e_fail "terminal repeat init used an unexpected runtime artifact"; }
    [[ "$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)" == "$TERMINAL_CONTROLLER_EPOCH" ]] \
        || e2e_fail "repeat init restarted the completed terminal-owner controller"
    TERMINAL_PANES_AFTER="$(aggregate_tl_panes)"
    TERMINAL_PANE_COUNT_AFTER="$(printf '%s\n' "$TERMINAL_PANES_AFTER" | awk 'NF { count += 1 } END { print count + 0 }')"
    [[ "$TERMINAL_PANE_COUNT_AFTER" -le 1 ]] \
        || e2e_fail "terminal-owner repeat init created duplicate TL panes"
    if [[ -n "$TERMINAL_PANES_AFTER" ]]; then
        read -r terminal_window_after terminal_pane_after terminal_dead_after <<< "$TERMINAL_PANES_AFTER"
        [[ "$terminal_dead_after" == "1" ]] \
            || e2e_fail "terminal-owner repeat init restarted the completed TL"
        if [[ -n "$TERMINAL_PANES_BEFORE" ]]; then
            read -r terminal_window_before terminal_pane_before terminal_dead_before <<< "$TERMINAL_PANES_BEFORE"
            [[ "$terminal_dead_before" == "1" && "$terminal_window_after" == "$terminal_window_before" \
                && "$terminal_pane_after" == "$terminal_pane_before" ]] \
                || e2e_fail "terminal-owner repeat init replaced the retained completed TL pane"
        else
            e2e_fail "terminal-owner repeat init created an unexpected TL pane"
        fi
    fi
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-repeat \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume-repeat.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume-repeat.stdout"; e2e_fail "terminal-owner repeat duplicated or rewrote the successor flow"; }
    python3 "$SCRIPT_DIR/reference-gitlinks.py" verify \
        --repo "$KANI_WORKTREE" --baseline "$REFERENCE_GITLINKS"
    python3 - "$AGG_REPO" "$AGG_DIR/terminal-effects-before-repeat.json" <<'PY' \
        || e2e_fail "terminal-owner repeat changed accepted checkpoints or dispatch evidence"
import hashlib
import json
import sys
from pathlib import Path

repo, before_path = map(Path, sys.argv[1:])
before = json.loads(before_path.read_text())
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
kani = json.loads((root_dir / "kani/run.json").read_text())
leaf = kani["slices"]["issue-814-substitution-model-kani"]
def digest(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None
ledger = [
    json.loads(line)
    for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl"))
    for line in segment.read_text().splitlines()
]
dispatch = [
    row for row in ledger
    if row.get("type") in {"tl.dispatch_intended", "tl.spawn_requested", "tl.spawn_request_accepted", "tl.dispatch_confirmed"}
    and row.get("data", {}).get("slice_id") == "issue-814-substitution-model-kani"
]
after = {
    "root_checkpoint": digest(root_dir / "run.json"),
    "child_checkpoint": digest(root_dir / "kani/run.json"),
    "child_journal": None,
    "owner_invocation": digest(repo / ".exo/agents/issue-814-substitution-model-kani-opencode/invocation.json"),
    "dispatch_event_ids": [row.get("event_id") for row in dispatch],
    "dispatch_event_count": len(dispatch),
    "remote_mutations": {"publications": 0, "merges": 0},
    "leaf_pr": leaf.get("pr_number"),
    "leaf_head": (leaf.get("publication") or {}).get("head_sha"),
    "architecture_receipt": before["architecture_receipt"],
}
rows = json.loads((root_dir / "kani/action-journal.json").read_text())
stable = [row for row in rows if not (
    row.get("operation") == "emit_controller_event"
    and row.get("arguments", {}).get("event_type") in {"tl.phase_changed", "tl.recovery_boundary"}
)]
after["child_journal"] = hashlib.sha256(json.dumps(stable, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
remote = {"publications": 0, "merges": 0}
for line in (repo.parent / "mock.log").read_text().splitlines():
    try:
        row = json.loads(line)
    except json.JSONDecodeError:
        continue
    path = str(row.get("path", "")).split("?", 1)[0]
    if row.get("method") == "POST" and path.endswith("/api/v1/repos/owner/repo/pulls"):
        remote["publications"] += 1
    if row.get("method") == "POST" and "/api/v1/repos/owner/repo/pulls/" in path and path.endswith("/merge"):
        remote["merges"] += 1
after["remote_mutations"] = remote
assert after == before, f"repeat init changed durable or external recovery evidence: {before!r} -> {after!r}"
assert root.get("fsm", {}).get("phase") == "tl_done"
assert root.get("slices", {}).get("kani", {}).get("status") == "merged"
assert leaf.get("status") == "merged" and (leaf.get("post_merge") or {}).get("phase") == "complete"
assert "handoff-proof" not in root.get("slices", {})
assert before["dispatch_event_count"] == 4
PY
    assert_one_live_window Server
    assert_one_live_window Watcher
    if [[ "${E2E_COMPOSED_RESTART:-0}" == "1" ]]; then
        python3 - "$AGG_REPO" "$AGENT_EVENT_LOG" "$COMPOSED_CONTROLLER_INVOCATION_ID" \
            "$COMPOSED_CONTROLLER_GENERATION" "$COMPOSED_CONTROLLER_RESTARTS" <<'PY' \
            || e2e_fail "composed repeat init did not retain exactly one successor, worker, PR, review and controller restart"
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
agent_log = Path(sys.argv[2])
expected_invocation, expected_generation, expected_restarts = (
    sys.argv[3],
    int(sys.argv[4]),
    int(sys.argv[5]),
)
root_dir = repo / ".exo/tl-loop/root"
kani = json.loads((root_dir / "kani/run.json").read_text(encoding="utf-8"))
leaf = kani["slices"]["issue-814-substitution-model-kani"]
journal = json.loads((root_dir / "kani/action-journal.json").read_text(encoding="utf-8"))
resumes = [
    row for row in journal
    if row.get("operation") == "resume_blocked_leaf"
    and row.get("target") == "issue-814-substitution-model-kani"
    and row.get("status") == "confirmed"
]
assert len(resumes) == 2, f"expected one retained Sol and one Luna successor, found {len(resumes)}"
events = [json.loads(line) for line in agent_log.read_text(encoding="utf-8").splitlines()]
assert sum(row.get("event") == "recovery_worker_started" for row in events) == 1
assert sum(row.get("event") == "recovery_worker_filed_pr" for row in events) == 1
approvals = [
    row for row in events
    if row.get("event") == "reviewer_approved"
    and row.get("pr_number") == leaf["pr_number"]
]
assert len(approvals) == 1
controller = json.loads((repo / ".exo/agents/kani/invocation.json").read_text(encoding="utf-8"))
controller_events = [
    json.loads(line)
    for line in (repo / ".exo/events/kani.jsonl").read_text(encoding="utf-8").splitlines()
]
restarts = [
    row for row in controller_events
    if row.get("type") == "agent.invocation.started"
    and row.get("data", {}).get("trigger") == "controller_restart"
]
assert controller["invocation_id"] == expected_invocation
assert controller["generation"] == expected_generation
assert len(restarts) == expected_restarts, (
    f"repeat init changed the controller restart history: {len(restarts)} != {expected_restarts}"
)
assert leaf["status"] == "merged"
PY
        e2e_log "PASS: COMPOSED-6 reviewer and bookkeeping complete; repeat init adds no duplicate effect"
        e2e_log "PASS: COMPOSED-ALL PASS"
    fi
    e2e_log "PASS: accepted terminal OpenCode owner recovered through the production controller to one Codex successor, exact PR/head, configured reviewer, complete bookkeeping and idempotent repeat init"
    exit 0
fi

POST_TIDY_STATE=""
KANI_BLOCKER_EVENT_ID=""
KANI_BLOCKER_RUN_SEQ=""
POST_TIDY_WAIT_SECONDS="${E2E_POST_TIDY_WAIT_SECONDS:-300}"
[[ "$POST_TIDY_WAIT_SECONDS" =~ ^[1-9][0-9]{0,2}$ ]] \
    || e2e_fail "E2E_POST_TIDY_WAIT_SECONDS must be an integer from 1 to 900"
(( POST_TIDY_WAIT_SECONDS <= 900 )) \
    || e2e_fail "E2E_POST_TIDY_WAIT_SECONDS must be an integer from 1 to 900"
POST_TIDY_POLL_COUNT=$((POST_TIDY_WAIT_SECONDS * 4))
e2e_log "Waiting up to ${POST_TIDY_WAIT_SECONDS}s for root advancement and the post-tidy leaf handoff"
for _ in $(seq 1 "$POST_TIDY_POLL_COUNT"); do
    POST_TIDY_STATE="$(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
root_dir = repo / ".exo/tl-loop/root"
try:
    root = json.loads((root_dir / "run.json").read_text())
except (OSError, json.JSONDecodeError):
    print("waiting root_state=unavailable")
    raise SystemExit(0)
handoff_path = root_dir / "handoff-proof/run.json"
try:
    child = json.loads(handoff_path.read_text())
except (OSError, json.JSONDecodeError):
    child = None
architecture = root["slices"].get("architecture", {})
kani = root["slices"].get("kani", {})
handoff = root["slices"].get("handoff-proof", {})
post = architecture.get("post_merge") or {}
leaf = child["slices"].get("post-tidy-leaf", {}) if child is not None else {}
try:
    kani_controller = json.loads(
        (repo / ".exo/agents/kani/invocation.json").read_text()
    )
except (OSError, json.JSONDecodeError):
    kani_controller = {}
phase = root.get("phase") or root.get("fsm", {}).get("phase", "unknown")
ready = (
    child is not None
    and phase in {"tl_running", "tl_waiting", "tl_done"}
    and root.get("current_order") == 3
    and architecture.get("status") == "merged"
    and post.get("phase") == "complete"
    and kani.get("status") == "merged"
    and handoff.get("status") in {"spawned", "in_review", "merged"}
    and bool(handoff.get("dispatch_intent_id"))
    and leaf.get("status") in {"in_review", "merged"}
    and bool(leaf.get("pr_number"))
    and leaf.get("agent_type") == "codex"
    and leaf.get("model") == "gpt-6-luna"
    and leaf.get("resolved_harness") == "codex/gpt-6-luna"
    and bool(leaf.get("reviewed_head"))
    and kani_controller.get("trigger") == "controller_restart"
    and kani_controller.get("invocation_id") == kani.get("dispatch_invocation_id")
)
print(
    "ready" if ready else "waiting",
    phase,
    root.get("current_order", -1),
    architecture.get("status", "missing"),
    post.get("phase", "none"),
    kani.get("status", "missing"),
    handoff.get("status", "missing"),
    handoff.get("dispatch_intent_id") or "none",
    "present" if child is not None else "missing",
    leaf.get("status", "missing"),
    leaf.get("pr_number") or "none",
    leaf.get("agent_type") or "none",
    leaf.get("model") or "none",
    leaf.get("reviewed_head") or "none",
)
PY
    2>/dev/null)" || POST_TIDY_STATE=""
    [[ "$POST_TIDY_STATE" == ready\ * ]] && break
    sleep 0.25
done
read -r post_tidy_marker final_phase final_order architecture_status architecture_post kani_status handoff_status handoff_intent \
    handoff_child leaf_status leaf_pr leaf_agent_type leaf_model leaf_head <<< "$POST_TIDY_STATE"
if [[ "$post_tidy_marker" != "ready" || ( "$final_phase" != "tl_running" && "$final_phase" != "tl_waiting" && "$final_phase" != "tl_done" ) \
    || "$final_order" != "3" \
    || "$architecture_status" != "merged" || "$architecture_post" != "complete" \
    || "$kani_status" != "merged" \
    || ( "$handoff_status" != "spawned" && "$handoff_status" != "in_review" && "$handoff_status" != "merged" ) \
    || "$handoff_intent" == "none" || ( "$leaf_status" != "in_review" && "$leaf_status" != "merged" ) \
    || "$leaf_pr" == "none" || "$leaf_agent_type" != "codex" \
    || "$leaf_model" != "gpt-6-luna" || "$leaf_head" == "none" ]]; then
    cat "$AGG_DIR/init.log"
    cat "$AGG_REPO/.exo/tl-loop/root/controller-output.log" 2>/dev/null || true
    e2e_fail "continuation did not reach the post-tidy leaf review handoff: '$POST_TIDY_STATE'"
fi
[[ "$(count_pull_publications "$AGG_DIR/mock.log")" == "$((PULL_PUBLICATIONS_BEFORE + 2))" ]] \
    || e2e_fail "expected one recovered #814 publication and one post-tidy leaf publication"
KANI_LEAF_PR="$(python3 - "$AGG_REPO" "$REJECTED_KANI_SPAWN_SHA256" "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" "$AGG_DIR/preexisting-opencode-owner.json" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
expected_rejected_spawn = sys.argv[2]
terminal_provider_failure = sys.argv[3] == "1"
baseline_path = Path(sys.argv[4])
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
child = json.loads((root_dir / "kani/run.json").read_text())
leaf = child["slices"]["issue-814-substitution-model-kani"]
assert root["slices"]["kani"]["status"] == "merged"
assert leaf["status"] == "merged", "recovered #814 leaf did not complete integration"
assert leaf["attempts"] == 2, "recovery did not create exactly one new dispatch attempt"
assert leaf["pr_number"] is not None
assert leaf["agent_type"] == "codex"
assert leaf["model"] == "gpt-6-luna"
assert leaf["resolved_harness"] == "codex/gpt-6-luna", (
    "recovered #814 leaf resolved harness: " + repr(leaf.get("resolved_harness"))
)
assert leaf["requested_harness"] == "opencode/opencode-go/deepseek-v4.1-flash"
owner_id = leaf["dispatch_agent_id"]
owner_events = [
    json.loads(line)
    for line in (repo / ".exo/events" / f"{owner_id}.jsonl").read_text().splitlines()
]
owner_invocations = [
    event["data"]
    for event in owner_events
    if event.get("type") == "agent.invocation.started"
    and event.get("data", {}).get("invocation_id") == leaf["dispatch_invocation_id"]
]
assert len(owner_invocations) == 1, "configured worker invocation is not retained in lifecycle history"
owner_invocation = owner_invocations[0]
assert owner_invocation["runtime_agent_id"] == owner_id
assert owner_invocation["slice_id"] == leaf["id"]
assert owner_invocation["branch"] == leaf["branch"]
assert owner_invocation["runtime"] == "codex" and owner_invocation["provider"] == "codex"
owner_worktree = Path(owner_invocation["worktree"])
assert owner_worktree.is_absolute()
assert (repo / ".exo/worktrees") in owner_worktree.parents
assert not any(gate["name"] == "tl-dispatch-failed-issue-814-substitution-model-kani" for gate in child["gates"])
assert not any(gate["name"] == "tl-ordered-child-recovery-kani" for gate in root["gates"])
journal = json.loads((root_dir / "kani/action-journal.json").read_text())
spawns = [
    entry for entry in journal
    if entry.get("operation") == "spawn_leaf"
    and entry.get("target") == "issue-814-substitution-model-kani"
]
if terminal_provider_failure:
    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    assert baseline["historical_dispatch_kind"] == "accepted_terminal_provider_failure"
    assert sum(entry.get("status") == "rejected" for entry in spawns) == 0
    assert sum(entry.get("status") == "confirmed" for entry in spawns) == 1
    accepted = next(entry for entry in spawns if entry.get("status") == "confirmed")
    accepted_digest = hashlib.sha256(
        json.dumps(accepted, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()
    assert accepted_digest == expected_rejected_spawn
    assert accepted == baseline["accepted_spawn_journal"], "accepted OpenCode launch journal changed"
    assert accepted["arguments"]["intent_id"] == baseline["accepted_spawn_journal"]["arguments"]["intent_id"]
    assert accepted["result"]["result"]["invocation_id"] == baseline["prior_invocation"]["invocation_id"]
    resume_actions = [
        entry for entry in journal
        if entry.get("operation") == "resume_blocked_leaf"
        and entry.get("target") == "issue-814-substitution-model-kani"
        and entry.get("status") == "confirmed"
    ]
    historical = baseline.get("historical_wrong_route_successor")
    expected_resume_count = 2 if isinstance(historical, dict) else 1
    assert len(resume_actions) == expected_resume_count
    if isinstance(historical, dict):
        assert resume_actions[0] == historical["action"], "historical Sol result changed"
        assert resume_actions[0]["arguments"]["desired_model"] == "gpt-6-luna"
        historical_response = resume_actions[0]["result"]["result"]
        assert resume_actions[0]["result"]["success"] is True
        assert historical_response["success"] is True
        assert not set(historical_response["agent"]) & {
            "id", "agent_id", "issue", "intent_id", "model", "effort",
            "generation", "prior_invocation_id", "role_route",
        }, historical_response["agent"]
        assert not set(historical_response["invocation"]) & {
            "model", "effort", "generation", "prior_invocation_id", "role_route",
        }, historical_response["invocation"]
        assert historical["invocation"]["runtime"] == "codex"
        assert historical["invocation"]["model"] == "gpt-6.1-sol"
        assert historical["invocation"]["effort"] == "xhigh"
        assert historical["invocation"]["generation"] == 2
        current_resume = resume_actions[1]
        assert current_resume["arguments"]["expected_invocation_id"] == historical["invocation"]["invocation_id"]
        assert current_resume["arguments"]["prior_generation"] == 2
        assert current_resume["arguments"]["prior_model"] == "gpt-6.1-sol"
        assert current_resume["arguments"]["desired_model"] == "gpt-6-luna"
        assert current_resume["result"]["result"]["invocation"]["role_route"]["model"] == "gpt-6-luna"
        assert owner_invocation["generation"] == 3
    else:
        current_resume = resume_actions[0]
    assert current_resume["arguments"]["route_reconciliation_source"] == "proven_terminal_provider_failure"
    assert current_resume["arguments"]["dispatch_intent_id"] == leaf["dispatch_intent_id"]
    assert accepted["arguments"]["intent_id"] != leaf["dispatch_intent_id"]
else:
    assert sum(entry.get("status") == "rejected" for entry in spawns) == 1
    assert sum(entry.get("status") == "confirmed" for entry in spawns) == 1
    rejected = next(entry for entry in spawns if entry.get("status") == "rejected")
    accepted = next(entry for entry in spawns if entry.get("status") == "confirmed")
    assert hashlib.sha256(
        json.dumps(rejected, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest() == expected_rejected_spawn, "original rejected spawn evidence changed"
    assert rejected["arguments"]["intent_id"] != accepted["arguments"]["intent_id"]
    assert accepted["arguments"]["intent_id"] == leaf["dispatch_intent_id"]
assert leaf["dispatch_invocation_id"]
events = [
    json.loads(line)
    for line in (repo.parent / "agent-events.jsonl").read_text().splitlines()
]
worker_starts = [event for event in events if event.get("event") == "recovery_worker_started"]
worker_prs = [event for event in events if event.get("event") == "recovery_worker_filed_pr"]
assert len(worker_starts) == 1, "the proven rejected attempt did not launch exactly one worker"
assert len(worker_prs) == 1, "the recovered worker did not publish exactly once"
worker = worker_starts[0]
assert worker["source_clean"] is True
assert worker["model"].split("#", 1)[0] == "gpt-6-luna"
assert worker["effort"] == "xhigh"
assert worker["source_branch"].startswith("main.kani."), worker["source_branch"]
reviewers = [
    event for event in events
    if event.get("event") == "reviewer_approved"
    and event.get("pr_number") == leaf["pr_number"]
]
assert len(reviewers) == 1
assert reviewers[0]["model"] == "gpt-6.1-sol" and reviewers[0]["effort"] == "medium"
# Kani was already provisioned before this continuation, so this leaf retry
# does not create a new parent-to-subTL handoff. Its source must instead match
# the authoritative aggregate synchronization receipt retained by the parent.
aggregate_sync_head = root["slices"]["architecture"]["post_merge"]["evidence"]["parent_commit_sha"]
assert worker["source_head"] == aggregate_sync_head, (
    "Kani retry did not use the synchronized aggregate commit"
)
print(leaf["pr_number"])
PY
)"
POST_TIDY_LEAF_PR="$leaf_pr"
assert_configured_retry_dispatch_events "$AGG_REPO" "$CONFIGURED_ROUTE_SOURCE"
read -r KANI_CONTROLLER_INVOCATION_ID KANI_CONTROLLER_GENERATION < <(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
agent_dir = repo / ".exo/agents/kani"
invocation = json.loads((agent_dir / "invocation.json").read_text(encoding="utf-8"))
identity = json.loads((agent_dir / "identity.json").read_text(encoding="utf-8"))
root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text(encoding="utf-8"))
old_id = json.loads((repo / ".exo/tl-loop/root/run.json").read_text(encoding="utf-8"))[
    "slices"
]["kani"]["dispatch_invocation_id"]
assert invocation["trigger"] == "controller_restart"
assert invocation["generation"] == 2
assert invocation["prior_invocation_id"] == "seed-kani-dormant-controller-invocation"
assert invocation["authorization_source"] == "controller"
assert invocation["runtime_agent_id"] == "kani"
assert invocation["branch"] == "main.kani" and invocation["worktree"] == identity["working_dir"]
assert invocation.get("pr_number") is None and invocation.get("head_sha") is None
assert invocation["routing"]["window_id"] != "@999999"
# The restart invocation and the root slice checkpoint are separate atomic
# writes. Wait on the durable convergence boundary instead of reading between
# the two writes.
import time

deadline = time.monotonic() + 30
while time.monotonic() < deadline:
    old_id = json.loads(
        (repo / ".exo/tl-loop/root/run.json").read_text(encoding="utf-8")
    )["slices"]["kani"]["dispatch_invocation_id"]
    if old_id == invocation["invocation_id"]:
        break
    time.sleep(0.25)
assert old_id == invocation["invocation_id"], (
    "restarted controller checkpoint: " + repr(old_id)
)
assert json.loads(
    (repo / ".exo/tl-loop/root/run.json").read_text(encoding="utf-8")
)["slices"]["kani"]["dispatch_invocation_id"] == invocation["invocation_id"]
assert identity["working_dir"] == str(repo / ".exo/worktrees/kani")
assert Path(identity["working_dir"]).is_dir()
events = [
    json.loads(line)
    for line in (repo / ".exo/events/kani.jsonl").read_text(encoding="utf-8").splitlines()
]
restarts = [
    event for event in events
    if event.get("type") == "agent.invocation.started"
    and event.get("data", {}).get("trigger") == "controller_restart"
]
assert len(restarts) == 1
print(invocation["invocation_id"], invocation["generation"])
PY
)
python3 - "$AGG_REPO/.exo/agents/kani/identity.json" "$KANI_IDENTITY_BASELINE" <<'PY' \
    || e2e_fail "controller restart changed the accepted Kani identity"
import json
import sys
from pathlib import Path

current = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
accepted = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))
assert current == accepted, "accepted Kani identity coordinates changed"
PY

curl -fsS "$AGG_MOCK_URL/api/v1/repos/owner/repo/pulls/$POST_TIDY_LEAF_PR" \
    > "$AGG_DIR/post-tidy-leaf-pr.json"
for _ in $(seq 1 120); do
    curl -fsS "$AGG_MOCK_URL/api/v1/repos/owner/repo/pulls/$POST_TIDY_LEAF_PR/reviews" \
        > "$AGG_DIR/post-tidy-leaf-reviews.json" 2>/dev/null || true
    REVIEW_COUNT="$(python3 - "$AGG_DIR/post-tidy-leaf-reviews.json" <<'PY'
import json
import sys
from pathlib import Path

try:
    reviews = json.loads(Path(sys.argv[1]).read_text())
except (OSError, json.JSONDecodeError):
    reviews = []
print(len(reviews) if isinstance(reviews, list) else 0)
PY
)"
    if [[ "$REVIEW_COUNT" == "1" ]] && python3 - "$AGENT_EVENT_LOG" "$POST_TIDY_LEAF_PR" <<'PY'
import json
import sys
from pathlib import Path

events = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
pr_number = int(sys.argv[2])
raise SystemExit(not any(
    event.get("event") == "reviewer_approved"
    and event.get("pr_number") == pr_number
    for event in events
))
PY
    then
        break
    fi
    sleep 0.25
done
curl -fsS "$AGG_MOCK_URL/api/v1/repos/owner/repo/pulls/$POST_TIDY_LEAF_PR/reviews" \
    > "$AGG_DIR/post-tidy-leaf-reviews.json"
python3 - "$AGG_DIR/post-tidy-leaf-pr.json" "$leaf_head" <<'PY'
import json
import sys
from pathlib import Path

pr = json.loads(Path(sys.argv[1]).read_text())
assert pr["base"]["ref"] == "main.handoff-proof", "leaf PR targeted the wrong parent branch"
assert pr["head"]["ref"].startswith("main.handoff-proof."), "leaf PR branch is outside its subTL"
assert isinstance(pr["merged"], bool), "mock PR omitted its merge state"
assert pr["head"]["sha"] == sys.argv[2], "published PR head differs from the worker commit"
PY
LEAF_MERGE_REQUEST_COUNT="$(rg -c "pulls/$POST_TIDY_LEAF_PR/merge" "$AGG_DIR/mock.log" || true)"
[[ "$LEAF_MERGE_REQUEST_COUNT" -le 1 ]] || e2e_fail "leaf PR was merged more than once"
python3 - "$AGG_DIR/post-tidy-leaf-reviews.json" "$leaf_head" <<'PY'
import json
import sys
from pathlib import Path

reviews = json.loads(Path(sys.argv[1]).read_text())
assert len(reviews) == 1, f"expected exactly one authenticated reviewer result, found {len(reviews)}"
assert reviews[0]["state"] == "APPROVED"
assert reviews[0]["commit_id"] in {None, sys.argv[2]}, "review record contradicts the exact worker head"
PY

[[ -f "$ROOT_DIRTY_MARKER" && -f "$ROOT_ONLY_DIRTY_FILE" ]] \
    || e2e_fail "post-checkout guard fixture did not dirty only the outer root after tidy"
python3 - "$AGG_REPO" "$HANDOFF_WORKTREE" "$HANDOFF_HEAD_FILE" "$AGENT_EVENT_LOG" "$POST_TIDY_LEAF_PR" <<'PY'
import json
import subprocess
import sys
from pathlib import Path

repo = Path(sys.argv[1])
source_worktree = Path(sys.argv[2])
handoff_head = Path(sys.argv[3]).read_text().strip()
events = [json.loads(line) for line in Path(sys.argv[4]).read_text().splitlines()]
leaf_pr_number = int(sys.argv[5])
worker_starts = [entry for entry in events if entry["event"] == "worker_started"]
worker_prs = [entry for entry in events if entry["event"] == "worker_filed_pr"]
reviews = [entry for entry in events if entry["event"] == "reviewer_approved"]
assert len(worker_starts) == 1, f"expected one post-tidy worker process, found {len(worker_starts)}"
assert len(worker_prs) == 1, f"expected one post-tidy worker file_pr call, found {len(worker_prs)}"
handoff_workers = [entry for entry in worker_starts if entry.get("source_worktree") == str(source_worktree)]
worker = handoff_workers[0]
handoff_reviews = [entry for entry in reviews if entry.get("pr_number") == leaf_pr_number]
assert len(handoff_reviews) == 1, f"expected one routed post-tidy reviewer approval, found {len(handoff_reviews)}"
review = handoff_reviews[0]
assert worker["role"] in {"dev", "worker"} and worker["model"] == "gpt-6-luna"
assert worker["effort"] == "xhigh"
assert worker["source_worktree"] == str(source_worktree)
assert worker["source_branch"] == "main.handoff-proof"
assert worker["source_head"] == handoff_head
assert worker["source_clean"] is True and worker["outer_root_dirty"] is True
assert review["role"] == "reviewer" and review["model"] == "gpt-6.1-sol"
assert review["effort"] == "medium"
assert review["pr_number"] == leaf_pr_number
pr = json.loads((Path(sys.argv[4]).parent / "post-tidy-leaf-pr.json").read_text())
assert review["head_sha"] == pr["head"]["sha"], "review was not bound to the actual PR head"

child = json.loads((repo / ".exo/tl-loop/root/handoff-proof/run.json").read_text())
leaf = child["slices"]["post-tidy-leaf"]
assert leaf["status"] in {"in_review", "merged"}
assert leaf["agent_type"] == "codex" and leaf["model"] == "gpt-6-luna"
leaf_agent = leaf["dispatch_agent_id"]
leaf_identity = json.loads((repo / ".exo/agents" / leaf_agent / "identity.json").read_text())
assert leaf_identity["agent_type"] == "codex"
leaf_worktree = Path(leaf_identity["working_dir"])
leaf_head = subprocess.run(
    ["git", "-C", str(leaf_worktree), "rev-parse", "HEAD"],
    check=True,
    capture_output=True,
    text=True,
).stdout.strip()
leaf_parent = subprocess.run(
    ["git", "-C", str(leaf_worktree), "rev-parse", "HEAD^"],
    check=True,
    capture_output=True,
    text=True,
).stdout.strip()
assert leaf_parent == handoff_head, "worker commit was not based on the committed handoff revision"
assert subprocess.run(
    ["git", "-C", str(source_worktree), "merge-base", "--is-ancestor", handoff_head, "HEAD"],
    check=False,
).returncode == 0, "subTL source no longer contains the committed parent handoff"
journal = json.loads((repo / ".exo/tl-loop/root/handoff-proof/action-journal.json").read_text())
for operation in ("spawn_leaf", "spawn_reviewer"):
    matching = [
        entry for entry in journal
        if entry.get("operation") == operation and entry.get("target") == "post-tidy-leaf"
    ]
    assert len(matching) == 1, f"expected one {operation} action, found {len(matching)}"
assert not any(
    entry.get("operation") == "merge_pr" and entry.get("target") == "post-tidy-leaf"
    for entry in journal
), "spawn acceptance must not bypass ordinary leaf integration"
assert sum(
    entry.get("operation") == "merge_pr" and entry.get("target") == "post-tidy-leaf"
    for entry in journal
) <= 1
assert review["agent_id"] == f"review-pr-{leaf_pr_number}-codex"
print(json.dumps({
    "leaf_agent": leaf_agent,
    "reviewer_agent": review["agent_id"],
    "leaf_pr": leaf_pr_number,
    "source_head": handoff_head,
    "worker_commit": leaf_head,
}))
PY

# The dirty root file is a test-only adversarial probe. It proved the nested
# spawn succeeded while the global root was dirty; remove only this known file
# before repeat continuation checks that the original commit-all handoff remains stable.
rm -- "$ROOT_ONLY_DIRTY_FILE"

python3 - "$AGG_REPO" "$AGGREGATE_PR" "$LEAF_PR" "$LEAF_RECEIPT_SHA256" "$AGGREGATE_REMOTE_HEAD" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
aggregate_pr = int(sys.argv[2])
leaf_pr = int(sys.argv[3])
expected_receipt = sys.argv[4]
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
child = json.loads((root_dir / "architecture/run.json").read_text())
leaf_evidence = child["slices"]["issue-811"]["post_merge"]["evidence"]
receipt_hash = hashlib.sha256(
    json.dumps(leaf_evidence, sort_keys=True, separators=(",", ":")).encode()
).hexdigest()
assert receipt_hash == expected_receipt, "completed issue #811 receipt changed during recovery"
assert child["fsm"]["phase"] == "tl_pr_filed", "architecture handoff phase was changed"
assert leaf_evidence["pr_number"] == str(leaf_pr)
assert leaf_evidence["issue_id"] == "811"
assert leaf_evidence["issue_close_outcome"] == "closed"
assert not any(
    identity.get("slice_id") == "issue-811"
    for identity_path in (repo / ".exo/agents").glob("*/identity.json")
    for identity in [json.loads(identity_path.read_text())]
), "completed issue #811 was dispatched as a new worker"
assert not any(gate["name"] == "tl-ordered-child-recovery-ambiguous" for gate in root["gates"])
candidate = root["integration"]["candidates"]["architecture"]
assert candidate["lifecycle"] == "MERGED"
assert candidate["aggregate_pr_number"] == aggregate_pr
assert candidate["active_aggregate_approval_id"]
assert len(candidate["aggregate_approval_receipts"]) == 1
architecture = root["slices"]["architecture"]
post_merge = architecture["post_merge"]
assert post_merge["phase"] == "complete"
assert post_merge["evidence"]["changelog_decision"] == "captured"
assert post_merge["evidence"]["changelog_outcome"] == "captured"
assert post_merge["evidence"]["parent_commit_sha"] == sys.argv[5]
lane = root["integration"]["lanes"][f'{root["repository_identity"]["remote_url"]}:main']
assert lane["phase"] == "idle" and lane["child_id"] is None
assert lane["last_lane_epoch"] == 2
journal = json.loads((root_dir / "action-journal.json").read_text())
handoff_node = next(
    node for node in root["plan_manifest"]["nodes"]
    if node.get("kind") == "sub_tl" and node.get("name") == "handoff-proof"
)
aggregate_merges = [
    entry
    for entry in journal
    if entry.get("operation") == "merge_pr" and entry.get("target") == "architecture"
]
assert sum(entry.get("status") == "rejected" for entry in aggregate_merges) == 1
assert sum(entry.get("status") == "confirmed" for entry in aggregate_merges) == 1
approved_merge = next(
    entry
    for entry in aggregate_merges
    if entry.get("status") == "confirmed"
)
assert (
    approved_merge["result"]["result"].get("aggregate_approval_receipt_id")
    == candidate["active_aggregate_approval_id"]
), "the durable merge result is not bound to the retained parent approval"
sync_entries = [
    entry
    for entry in journal
    if entry.get("operation") == "post_merge_parent_sync" and entry.get("target") == "architecture"
]
prior_refusals = [
    entry
    for entry in sync_entries
    if isinstance(entry.get("result"), dict)
    and isinstance(entry["result"].get("result"), dict)
    and entry["result"]["result"].get("sync_outcome") == "pre_mutation_refusal"
]
confirmed_syncs = [
    entry
    for entry in sync_entries
    if isinstance(entry.get("result"), dict)
    and isinstance(entry["result"].get("result"), dict)
    and entry["result"]["result"].get("sync_outcome") == "confirmed"
]
assert len(prior_refusals) == 1, "the immutable prior sync refusal was not retained"
assert len(confirmed_syncs) == 1, "parent synchronization was not confirmed exactly once"
assert confirmed_syncs[0]["arguments"].get("sync_attempt") == 2
assert confirmed_syncs[0]["result"]["result"].get("remote_head_sha") == sys.argv[5]
kani_dispatches = [
    entry
    for entry in journal
    if entry.get("operation") == "emit_controller_event"
    and entry.get("target") == "kani"
    and isinstance(entry.get("arguments"), dict)
    and entry["arguments"].get("event_type") == "tl.dispatch_confirmed"
    and isinstance(entry["arguments"].get("payload"), dict)
    and entry["arguments"]["payload"].get("boundary") == "sub_tl_started"
]
assert len(kani_dispatches) == 1, f"expected one Kani stage dispatch, found {len(kani_dispatches)}"
handoffs = [
    entry for entry in journal
    if entry.get("operation") == "prepare_scope_handoff"
    and isinstance(entry.get("arguments"), dict)
    and entry["arguments"].get("child_scope_id") == handoff_node["node_id"]
]
assert handoffs, "expected an audited commit-all handoff"
assert all(entry.get("status") == "confirmed" for entry in handoffs)
handoff_results = [entry.get("result", {}).get("result", {}) for entry in handoffs]
committed_handoffs = [result for result in handoff_results if result.get("outcome") == "committed"]
assert len(committed_handoffs) == 1, (
    f"expected one committed handoff and only no-op replays, got {handoff_results!r}"
)
handoff_result = committed_handoffs[0]
assert handoff_result.get("ready") is True
assert handoff_result.get("head_after") != sys.argv[5]
for replay in handoff_results:
    assert replay.get("ready") is True
    assert replay.get("head_after") == handoff_result.get("head_after")
    assert replay.get("outcome") in {"committed", "no_changes"}
    if replay.get("outcome") == "no_changes":
        assert replay.get("head_before") == replay.get("head_after")
        assert replay.get("commit_sha") == ""
        assert replay.get("committed_paths") == []
handoff_dispatches = [
    entry for entry in journal
    if entry.get("operation") == "emit_controller_event"
    and entry.get("target") == "handoff-proof"
    and isinstance(entry.get("arguments"), dict)
    and entry["arguments"].get("event_type") == "tl.dispatch_confirmed"
    and isinstance(entry["arguments"].get("payload"), dict)
    and entry["arguments"]["payload"].get("boundary") == "sub_tl_started"
]
assert len(handoff_dispatches) == 1, (
    f"expected one post-handoff subTL dispatch, found {len(handoff_dispatches)}"
)
assert journal.index(handoffs[0]) < journal.index(handoff_dispatches[0]), (
    "subTL dispatch was journaled before its commit-all handoff"
)
assert not any(
    entry.get("operation") == "spawn_reviewer" and entry.get("target") == "architecture"
    for entry in journal
), "aggregate recovery started a root reviewer"
PY

HANDOFF_COMMIT_REPORT="$(assert_scope_handoff_commit)"
printf '%s\n' "$HANDOFF_COMMIT_REPORT" > "$AGG_DIR/scope-handoff-commit.json"
HANDOFF_COMMIT_SHA="$(git -C "$AGG_REPO" rev-parse HEAD)"
python3 "$SCRIPT_DIR/reference-gitlinks.py" verify \
    --repo "$AGG_REPO" --baseline "$REFERENCE_GITLINKS"
[[ "$(git -C "$AGG_REPO" rev-parse main)" == "$HANDOFF_COMMIT_SHA" ]] \
    || e2e_fail "parent branch does not point at its audited handoff commit"
[[ "$(git -C "$AGG_REPO" rev-parse refs/remotes/origin/main)" == "$AGGREGATE_REMOTE_HEAD" ]] \
    || e2e_fail "handoff commit unexpectedly pushed or changed the authoritative remote merge head"
HANDOFF_WORKTREE="$AGG_REPO/.exo/worktrees/handoff-proof"
[[ -d "$HANDOFF_WORKTREE" ]] \
    || e2e_fail "post-handoff child worktree was not provisioned"
git -C "$HANDOFF_WORKTREE" merge-base --is-ancestor "$HANDOFF_COMMIT_SHA" HEAD \
    || e2e_fail "post-handoff child no longer contains the committed parent revision"
[[ "$(git -C "$HANDOFF_WORKTREE" branch --show-current)" == "main.handoff-proof" ]] \
    || e2e_fail "post-handoff child was provisioned on an unexpected branch"
python3 - "$AGG_REPO" "$HANDOFF_COMMIT_SHA" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
identity = json.loads((repo / ".exo/agents/handoff-proof/identity.json").read_text())
invocation = json.loads((repo / ".exo/agents/handoff-proof/invocation.json").read_text())
assert identity["slice_id"] == "handoff-proof"
assert identity["parent_branch"] == "main"
assert identity["birth_branch"] == "main.handoff-proof"
assert identity["working_dir"] == str(repo / ".exo/worktrees/handoff-proof")
assert invocation["slice_id"] == "handoff-proof"
assert invocation["branch"] == "main.handoff-proof"
assert invocation["worktree"] == identity["working_dir"]
child = json.loads((repo / ".exo/tl-loop/root/handoff-proof/run.json").read_text())
assert child["run_id"] == "handoff-proof"
assert child["parent_run_id"] == "root"
root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
journal = json.loads((repo / ".exo/tl-loop/root/action-journal.json").read_text())
handoff_node = next(
    node for node in root["plan_manifest"]["nodes"]
    if node.get("kind") == "sub_tl" and node.get("name") == "handoff-proof"
)
handoff_entries = [
    entry for entry in journal
    if entry.get("operation") == "prepare_scope_handoff"
    and isinstance(entry.get("arguments"), dict)
    and entry["arguments"].get("child_scope_id") == handoff_node["node_id"]
]
assert handoff_entries
committed = [
    entry for entry in handoff_entries
    if entry.get("result", {}).get("result", {}).get("outcome") == "committed"
]
assert len(committed) == 1
assert committed[0]["result"]["result"]["head_after"] == sys.argv[2]
assert all(
    entry.get("status") == "confirmed"
    and entry.get("result", {}).get("result", {}).get("head_after") == sys.argv[2]
    and entry.get("result", {}).get("result", {}).get("outcome") in {"committed", "no_changes"}
    for entry in handoff_entries
)
print(json.dumps({"child_run": child["run_id"], "handoff_commit": sys.argv[2]}))
PY
assert_legacy_recovery_receipt "$AGG_REPO" "$LEGACY_LOCK_CONTENTS" "$LEGACY_FINGERPRINT"

[[ "$(rg -c "pulls/$AGGREGATE_PR/merge" "$AGG_DIR/mock.log" || true)" == "$AGGREGATE_MERGE_REQUESTS_BEFORE" ]] \
    || e2e_fail "continuation repeated the aggregate merge instead of resuming local synchronization"
[[ "$(count_pull_publications "$AGG_DIR/mock.log")" == "$((PULL_PUBLICATIONS_BEFORE + 2))" ]] \
    || e2e_fail "continuation published a replacement aggregate PR or duplicated the leaf publication"
[[ "$(rg -c "pulls/$KANI_LEAF_PR/merge" "$AGG_DIR/mock.log" || true)" == "1" ]] \
    || e2e_fail "recovered #814 leaf PR was not merged exactly once"
[[ "$(rg -c "pulls/$LEAF_PR/merge" "$AGG_DIR/mock.log" || true)" == "1" ]] \
    || e2e_fail "completed leaf PR was merged again during aggregate recovery"
[[ "$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' \
    "$AGG_REPO/.exo/agents/architecture/invocation.json")" == "$ARCHITECTURE_INVOCATION_SHA256" ]] \
    || e2e_fail "completed architecture producer invocation changed during aggregate recovery"
RECOVERED_CONTROLLER_EPOCH="$(cat "$CONTROLLER_EPOCH_PATH" 2>/dev/null || true)"
[[ -n "$RECOVERED_CONTROLLER_EPOCH" ]] \
    || e2e_fail "completed aggregate continuation did not retain its controller epoch"
[[ "$RECOVERED_CONTROLLER_EPOCH" != "$PRE_RECOVERY_CONTROLLER_EPOCH" ]] \
    || e2e_fail "init --continue did not launch a fresh controller for the recovered root run"
AGENT_EVENT_SHA256_BEFORE_REPEAT="$(sha256sum "$AGENT_EVENT_LOG" | cut -d ' ' -f 1)"
POST_TIDY_DISPATCH_STATE="$(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
child = json.loads((repo / ".exo/tl-loop/root/handoff-proof/run.json").read_text())
leaf = child["slices"]["post-tidy-leaf"]
print(" ".join(str(value or "none") for value in (
    root["slices"]["handoff-proof"]["dispatch_intent_id"],
    leaf["attempts"],
    leaf["dispatch_intent_id"],
    leaf["dispatch_invocation_id"],
    leaf["pr_number"],
    leaf["reviewed_head"],
)))
PY
)"

REPEAT_INIT_STATUS=0
HOME="$AGG_HOME" FORGEJO_TOKEN="test-token-e2e" \
    "$EXOMONAD_BIN" init --continue --session "$AGGREGATE_SESSION" \
    > "$AGG_DIR/init-repeat.log" 2>&1 || REPEAT_INIT_STATUS=$?
assert_init_status "$REPEAT_INIT_STATUS" "$AGG_DIR/init-repeat.log" "repeated aggregate init --continue"
assert_configured_retry_dispatch_events "$AGG_REPO" "$CONFIGURED_ROUTE_SOURCE"
if [[ "${E2E_TERMINAL_PROVIDER_FAILURE:-0}" == "1" ]]; then
    python3 "$SCRIPT_DIR/configured-owner-resume.py" verify-repeat \
        --repo "$AGG_REPO" --baseline "$AGG_DIR/configured-owner-resume.json" \
        > "$AGG_DIR/configured-owner-resume-repeat.stdout" \
        || { cat "$AGG_DIR/configured-owner-resume-repeat.stdout"; e2e_fail "repeat init duplicated terminal-owner successor, PR or reviewer effects"; }
fi
rg -Fq "server_build=\"$AGGREGATE_BUILD_ID\" controller_build=\"$AGGREGATE_BUILD_ID\"" "$AGG_DIR/init-repeat.log" \
    || { cat "$AGG_DIR/init-repeat.log"; e2e_fail "repeat init did not attach using the verified binary/archive"; }
assert_one_live_window Server
assert_one_live_window Watcher
[[ "$(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path
record = json.loads((Path(sys.argv[1]) / ".exo/agents/kani/invocation.json").read_text())
print(record["invocation_id"], record["generation"])
PY
)" == "$KANI_CONTROLLER_INVOCATION_ID $KANI_CONTROLLER_GENERATION" ]] \
    || e2e_fail "repeat init created another Kani controller invocation"
python3 - "$AGG_REPO/.exo/events/kani.jsonl" <<'PY' \
    || e2e_fail "repeat init duplicated the Kani controller restart lifecycle event"
import json
import sys
from pathlib import Path

events = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
restarts = [
    event for event in events
    if event.get("type") == "agent.invocation.started"
    and event.get("data", {}).get("trigger") == "controller_restart"
]
assert len(restarts) == 1, f"expected one restart lifecycle event, found {len(restarts)}"
PY
TL_PANE_COUNT="$(aggregate_tl_panes | awk 'NF { count += 1 } END { print count + 0 }')"
[[ "$TL_PANE_COUNT" -le 1 ]] || e2e_fail "repeat init created duplicate TL panes ($TL_PANE_COUNT found)"
REPEAT_POST_TIDY_DISPATCH_STATE="$(python3 - "$AGG_REPO" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
root = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
child = json.loads((repo / ".exo/tl-loop/root/handoff-proof/run.json").read_text())
leaf = child["slices"]["post-tidy-leaf"]
print(" ".join(str(value or "none") for value in (
    root["slices"]["handoff-proof"]["dispatch_intent_id"],
    leaf["attempts"],
    leaf["dispatch_intent_id"],
    leaf["dispatch_invocation_id"],
    leaf["pr_number"],
    leaf["reviewed_head"],
)))
PY
)"
[[ "$REPEAT_POST_TIDY_DISPATCH_STATE" == "$POST_TIDY_DISPATCH_STATE" ]] \
    || e2e_fail "repeat init changed the post-tidy leaf's dispatch or PR identity"
[[ "$(rg -c "pulls/$AGGREGATE_PR/merge" "$AGG_DIR/mock.log" || true)" == "$AGGREGATE_MERGE_REQUESTS_BEFORE" ]] \
    || e2e_fail "repeated continuation duplicated the aggregate merge"
[[ "$(count_pull_publications "$AGG_DIR/mock.log")" == "$((PULL_PUBLICATIONS_BEFORE + 2))" ]] \
    || e2e_fail "repeat init published a replacement aggregate PR or duplicated the leaf publication"
[[ "$(rg -c "pulls/$KANI_LEAF_PR/merge" "$AGG_DIR/mock.log" || true)" == "1" ]] \
    || e2e_fail "repeat init duplicated the recovered #814 merge"
[[ "$(rg -F -c 'Recovered a proven orphan native Git lock' "$AGG_DIR/init-repeat.log" || printf '0')" == "0" ]] \
    || e2e_fail "repeated init reported an already-completed lock recovery again"
[[ "$(git -C "$AGG_REPO" rev-parse HEAD)" == "$HANDOFF_COMMIT_SHA" ]] \
    || e2e_fail "repeat continuation created or selected another handoff commit"
[[ "$(git -C "$AGG_REPO" log --format=%H --grep='^Prepare parent worktree for ordered subTL handoff$' | wc -l | tr -d ' ')" == "1" ]] \
    || e2e_fail "repeat continuation duplicated the audited handoff commit"
[[ "$(git -C "$AGG_REPO" status --porcelain --untracked-files=all)" == "" ]] \
    || e2e_fail "repeat continuation changed committed parent worktree content"
[[ "$(assert_scope_handoff_commit)" == "$HANDOFF_COMMIT_REPORT" ]] \
    || e2e_fail "repeat continuation changed the handoff commit or excluded ignored runtime content"
[[ "$(sha256sum "$AGENT_EVENT_LOG" | cut -d ' ' -f 1)" == "$AGENT_EVENT_SHA256_BEFORE_REPEAT" ]] \
    || e2e_fail "repeat continuation started another worker or reviewer process"
[[ "$(git -C "$AGG_REPO" log --format=%s --all --grep='^feat: add post-tidy leaf fixture$' | wc -l | tr -d ' ')" == "1" ]] \
    || e2e_fail "repeat continuation duplicated the post-tidy leaf commit"
python3 - "$AGG_REPO" "$handoff_intent" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
root_dir = repo / ".exo/tl-loop/root"
root = json.loads((root_dir / "run.json").read_text())
journal = json.loads((root_dir / "action-journal.json").read_text())
proof = root["slices"]["handoff-proof"]
child = json.loads((root_dir / "handoff-proof/run.json").read_text())
leaf = child["slices"]["post-tidy-leaf"]
assert proof["dispatch_intent_id"] == sys.argv[2]
handoff_scope_id = next(
    node["node_id"] for node in root["plan_manifest"]["nodes"]
    if node.get("kind") == "sub_tl" and node.get("name") == "handoff-proof"
)
handoff_actions = [
    entry for entry in journal
    if entry.get("operation") == "prepare_scope_handoff"
    and entry.get("arguments", {}).get("child_scope_id") == handoff_scope_id
]
assert sum(
    entry.get("operation") == "prepare_scope_handoff"
    and entry.get("result", {}).get("result", {}).get("outcome") == "committed"
    for entry in handoff_actions
) == 1
assert all(
    entry.get("status") == "confirmed"
    and entry.get("result", {}).get("result", {}).get("outcome") in {"committed", "no_changes"}
    for entry in handoff_actions
)
assert sum(
    entry.get("operation") == "emit_controller_event"
    and entry.get("target") == "handoff-proof"
    and isinstance(entry.get("arguments"), dict)
    and entry["arguments"].get("event_type") == "tl.dispatch_confirmed"
    and isinstance(entry["arguments"].get("payload"), dict)
    and entry["arguments"]["payload"].get("boundary") == "sub_tl_started"
    for entry in journal
) == 1
child_journal = json.loads((root_dir / "handoff-proof/action-journal.json").read_text())
for operation in ("spawn_leaf", "spawn_reviewer"):
    assert sum(
        entry.get("operation") == operation and entry.get("target") == "post-tidy-leaf"
        for entry in child_journal
    ) == 1, f"repeat init duplicated {operation}"
assert leaf["status"] in {"in_review", "merged"} and leaf["pr_number"] is not None
PY
assert_legacy_recovery_receipt "$AGG_REPO" "$LEGACY_LOCK_CONTENTS" "$LEGACY_FINGERPRINT"
e2e_phase "Configured resume" "Proving a pre-existing OpenCode #814 owner resumes through the production blocked-leaf tool..."
if ! python3 "$PROJECT_ROOT/tests/e2e/task-blocked-human-gate/run.py" \
    > "$AGG_DIR/configured-resume-blocked-leaf.json" \
    2> "$AGG_DIR/configured-resume-blocked-leaf.stderr"; then
    cat "$AGG_DIR/configured-resume-blocked-leaf.stderr" >&2
    cat "$AGG_DIR/configured-resume-blocked-leaf.json" >&2
    e2e_fail "real pre-existing OpenCode owner did not resume through resume_blocked_leaf"
fi
python3 - "$AGG_DIR/configured-resume-blocked-leaf.json" <<'PY'
import json
import sys
from pathlib import Path

runs = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))["runs"]
assert len(runs) == 3, f"expected three isolated resume runs, got {len(runs)}"
for run in runs:
    observed = run["observed"]
    assert observed["same_owner"] and observed["same_branch"] and observed["same_worktree"]
    assert observed["resumed_harness"] == "codex"
    assert observed["resumed_model"] == "gpt-6-luna"
    assert observed["resumed_effort"] == "xhigh"
    assert observed["reviewer_harness"] == "codex"
    assert observed["reviewer_model"] == "gpt-6.1-sol"
    assert observed["reviewer_effort"] == "medium"
    assert observed["repeat_resume_adopted"]
    assert observed["pr_published_after_resume"]
    assert run["negative_controls"]["stale_resume_rejected"]
print("pre-existing OpenCode owner resumed once as Codex; exact owner and reviewer routes verified")
PY
e2e_log "PASS: actual init --continue recovered the merged aggregate, commit-all tidied the parent before a real worker/reviewer route, preserved ignored runtime data and completed receipts, and repeat init added no duplicate commit or dispatch (handoff=$HANDOFF_COMMIT_SHA, leaf_pr=$POST_TIDY_LEAF_PR, archive=$AGGREGATE_ARCHIVE_SHA256, host=$EXOMONAD_BIN_SHA256, devswarm=$GUEST_WASM_SHA256, e2e-test=$E2E_WASM_SHA256, build=$AGGREGATE_BUILD_ID)"

e2e_phase "Phase 9" "Starting fresh immediately runnable work and checking the committed startup handoff boundary..."
bash "$SCRIPT_DIR/fast-start-acceptance.sh" \
    "$EXOMONAD_BIN" "$AGG_DIR/fast-start" "$AGG_HOME" "$CODEX_HOME" \
    "$PROJECT_ROOT" "$WASM_ARTIFACT_DIR" "$AGG_REPO" "$AGG_MOCK_URL"

echo ""
echo "============================================"
if [[ "${E2E_AGGREGATE_ONLY:-0}" == "1" ]]; then
    echo "  aggregate init-recovery E2E: passed"
else
    echo "  init-recovery E2E: all phases passed"
fi
echo "============================================"
