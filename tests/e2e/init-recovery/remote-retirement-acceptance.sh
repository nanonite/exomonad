#!/usr/bin/env bash
# Compiled actual-init acceptance for #1611.
#
# Reproduces the live post-cleanup state: a remote-only leaf, an already
# cleaned leaf whose closed PR records a drifted head, a merged architecture PR
# whose remote is retained, and a legacy controller invocation with no process
# identity while no tmux server exists. It proves the old build cannot reach a
# fresh start, PRESERVE-REMOTE cleanup reaches exactly one fresh plan, the
# separately authorized DELETE-REMOTE mode deletes only verified refs, and that
# every unsafe observation still refuses.
#
# Selected by E2E_REMOTE_RETIREMENT_ONLY=1 in run.sh. Every fixture owns a
# disposable repository, bare remote and run-scoped tmux directory.
set -uo pipefail

export NO_COLOR=1

EXOMONAD_BIN="${1:?binary path required}"
WORK="${2:?fixture directory required}"
RR_HOME="${3:?isolated home required}"
CODEX_HOME="${4:?Codex home required}"
SOURCE_ROOT="${5:?source workspace required}"
WASM_DIR="${6:?fresh WASM directory required}"
mkdir -p "$WORK" "$RR_HOME" "$CODEX_HOME"
EXOMONAD_BIN="$(cd "$(dirname "$EXOMONAD_BIN")" && pwd)/$(basename "$EXOMONAD_BIN")"
RR_HOME="$(cd "$RR_HOME" && pwd)"
CODEX_HOME="$(cd "$CODEX_HOME" && pwd)"
SOURCE_ROOT="$(cd "$SOURCE_ROOT" && pwd)"
WASM_DIR="$(cd "$WASM_DIR" && pwd)"
HELPER="$SOURCE_ROOT/tests/e2e/init-recovery/remote_retirement_fixture.py"
MOCK_SERVER="$SOURCE_ROOT/tests/e2e/init-recovery/remote-retirement-forgejo.py"
TMUX_SOCKET_DIR="${TMUX_TMPDIR:?run-scoped TMUX_TMPDIR required by the harness}"
STEPS="${E2E_REMOTE_RETIREMENT_STEP:-all}"
RETAIN="${E2E_REMOTE_RETIREMENT_RETAIN:-}"
OLD_BIN="${E2E_REMOTE_RETIREMENT_OLD_BIN:-/home/goya/tmp-pt/loop-1611/wk/old-1611-target/debug/exomonad}"
OLD_REFUSAL_LOG="${E2E_REMOTE_RETIREMENT_OLD_REFUSAL:-}"

MOCK_PID=""
LOCK_HELPER_PID=""
DEFAULT_SOCKET_BEFORE=""
STARTED_STEP=""

fail() {
    printf 'ERROR: %s\n' "$*" >&2
    if [[ -n "$STARTED_STEP" ]]; then
        printf 'ERROR: failed during acceptance step %s\n' "$STARTED_STEP" >&2
    fi
    exit 1
}
say() { printf '  %s\n' "$*"; }
step() { STARTED_STEP="$1"; printf '>>> [%s] %s\n' "$1" "$2"; }
pass() { printf '%s PASS\n' "$1"; }

want_step() {
    local needle="$1"
    [[ "$STEPS" == "all" ]] && return 0
    local item
    IFS=',' read -r -a __items <<<"$STEPS"
    for item in "${__items[@]}"; do
        [[ "$item" == "$needle" ]] && return 0
    done
    return 1
}

tmux_iso() {
    env -u TMUX -u TMUX_PANE TMUX_TMPDIR="$TMUX_SOCKET_DIR" tmux "$@"
}

default_socket_state() {
    local path="/tmp/tmux-$(id -u)/default"
    if [[ -e "$path" ]]; then stat -c '%i %Y %s' "$path"; else printf 'absent\n'; fi
}

assert_no_server() {
    if tmux_iso list-sessions >/dev/null 2>&1; then
        fail "a tmux server is still running in the run-owned TMUX_TMPDIR ($TMUX_SOCKET_DIR)"
    fi
    case "$TMUX_SOCKET_DIR" in
        /tmp/tmux-*) fail "TMUX_TMPDIR must be run-owned, not $TMUX_SOCKET_DIR" ;;
    esac
}

kill_owned_server() {
    tmux_iso kill-server 2>/dev/null
    local attempt
    for attempt in $(seq 1 100); do
        tmux_iso list-sessions >/dev/null 2>&1 || return 0
        sleep 0.1
    done
    fail "the run-owned tmux server did not exit after kill-server"
}

cleanup() {
    local status=$?
    set +e
    if [[ -n "$LOCK_HELPER_PID" ]] && kill -0 "$LOCK_HELPER_PID" 2>/dev/null; then
        kill "$LOCK_HELPER_PID" 2>/dev/null
        wait "$LOCK_HELPER_PID" 2>/dev/null
    fi
    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill "$MOCK_PID" 2>/dev/null
        wait "$MOCK_PID" 2>/dev/null
    fi
    tmux_iso kill-server 2>/dev/null
    if tmux_iso list-sessions >/dev/null 2>&1; then
        printf 'ERROR: remote-retirement tmux server survived teardown\n' >&2
        status=1
    fi
    if [[ -n "$DEFAULT_SOCKET_BEFORE" && "$(default_socket_state)" != "$DEFAULT_SOCKET_BEFORE" ]]; then
        printf 'ERROR: the default tmux server changed during the run\n' >&2
        status=1
    fi
    if (( status != 0 )); then
        printf 'ERROR: remote-retirement acceptance failed; fixture kept at %s\n' "$WORK" >&2
    else
        rm -rf -- "$WORK"
    fi
    exit "$status"
}
trap cleanup EXIT INT TERM

mkdir -p "$WORK" "$RR_HOME/.exo" "$CODEX_HOME"
DEFAULT_SOCKET_BEFORE="$(default_socket_state)"
say "default tmux socket state: $DEFAULT_SOCKET_BEFORE"
say "run-owned tmux directory: $TMUX_SOCKET_DIR"

python3 "$SOURCE_ROOT/scripts/build_tl_loop_archive.py" \
    --source "$SOURCE_ROOT/tl_loop" --output "$RR_HOME/.exo/tl_loop.pyz" >/dev/null \
    || fail "could not build the isolated TL controller archive"
python3 "$SOURCE_ROOT/scripts/check_tl_loop_archive.py" \
    "$RR_HOME/.exo/tl_loop.pyz" --source "$SOURCE_ROOT/tl_loop" >/dev/null \
    || fail "the isolated TL controller archive failed its source check"

export HOME="$RR_HOME"
export EXOMONAD_CODEX_MODEL="${EXOMONAD_CODEX_MODEL:-e2e-unused-model}"
unset TMUX TMUX_PANE EXOMONAD_TMUX_SOCKET

new_session_name() { printf 'e2e-rr-%s' "$1"; }

# setup_repo <name> [with-forgejo]
setup_repo() {
    local name="$1"
    local with_forgejo="${2:-yes}"
    local root="$WORK/$name"
    local repo="$root/repo"
    local remote="$root/remote.git"
    mkdir -p "$root" "$repo"
    (
        cd "$repo"
        git init -q -b main
        git config user.name "Exomonad remote-retirement acceptance"
        git config user.email "remote-retirement-e2e@example.invalid"
        printf 'remote-retirement acceptance base\n' > README.md
        git add -A
        git commit -q -m "remote-retirement acceptance base"
        git init -q --bare "$remote"
        cat > "$root/git-ssh" <<'EOSSH'
#!/bin/sh
REMOTE="@REMOTE@"
case "$*" in
    *git-upload-pack*) exec git-upload-pack "${REMOTE:?}" ;;
    *git-receive-pack*) exec git-receive-pack "${REMOTE:?}" ;;
    *) exit 64 ;;
esac
EOSSH
        sed -i "s|@REMOTE@|$remote|" "$root/git-ssh"
        chmod 0755 "$root/git-ssh"
        git remote add origin "git@forgejo-e2e:owner/repo.git"
        git config core.sshCommand "$root/git-ssh"
        GIT_SSH_COMMAND="$root/git-ssh" git push -q -u origin main
        HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" "$EXOMONAD_BIN" new > "$root/new.log" 2>&1 \
            || { cat "$root/new.log"; fail "exomonad new failed for $name"; }
        mkdir -p .exo/wasm
        local wasm
        for wasm in "$WASM_DIR"/wasm-guest-*.wasm; do
            [[ -s "$wasm" ]] || fail "fresh WASM artifact is missing: $wasm"
            ln -sf "$wasm" ".exo/wasm/$(basename "$wasm")"
        done
        cp "$SOURCE_ROOT/.exo/harness_policy.toml" .exo/harness_policy.toml
        cp "$SOURCE_ROOT/.exo/review-policy.toml" .exo/review-policy.toml
        cp "$SOURCE_ROOT/.exo/harness_capability.toml" .exo/harness_capability.toml
        if [[ -d "$SOURCE_ROOT/.exo/roles" ]]; then
            rm -rf .exo/roles
            cp -r "$SOURCE_ROOT/.exo/roles" .exo/roles
        fi
        mkdir -p .exo/tl-loop
        local port
        port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
        local session
        session="$(new_session_name "$name")"
        cat > .exo/config.toml <<EOF
default_role = "devswarm"
wasm_name = "devswarm"
shell_command = "bash"
tmux_session = "$session"
yolo = true
poll_interval = 1
port = $port
spawn_agent_type = "codex"
worker_effort_level = "xhigh"
EOF
        if [[ "$with_forgejo" == "yes" ]]; then
            local mock_port
            mock_port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
            printf 'forgejo_url = "http://127.0.0.1:%s"\nforgejo_token = "remote-retirement-token"\n' "$mock_port" >> .exo/config.toml
            printf '%s\n' "$mock_port" > "$root/mock-port"
        fi
        cat >> .exo/config.toml <<'EOF'

[reviewer]
agent_type = "codex"
model = "gpt-5.6-luna"
effort_level = "medium"
EOF
        export CHAINLINK_DB="$repo/.chainlink/issues.db"
        chainlink init --no-hooks --db "$CHAINLINK_DB" > "$root/chainlink-init.log" 2>&1 \
            || { cat "$root/chainlink-init.log"; fail "chainlink init failed for $name"; }
        rm -f .git/index.lock
    ) || fail "fixture construction failed for $name"
    printf '%s\n' "$repo"
}

start_mock() {
    local repo="$1"
    local root
    root="$(dirname "$repo")"
    [[ -f "$root/mock-port" ]] || fail "fixture has no mock Forgejo port"
    local port
    port="$(cat "$root/mock-port")"
    python3 "$MOCK_SERVER" --repo "$repo" --port "$port" > "$root/mock.log" 2>&1 &
    MOCK_PID=$!
    local attempt
    for attempt in $(seq 1 100); do
        if python3 - "$port" <<'PY'
import socket
import sys
handle = socket.socket()
handle.settimeout(0.2)
handle.connect(("127.0.0.1", int(sys.argv[1])))
handle.close()
PY
        then
            return 0
        fi
        kill -0 "$MOCK_PID" 2>/dev/null || { cat "$root/mock.log"; fail "the mock Forgejo exited"; }
        sleep 0.05
    done
    cat "$root/mock.log"
    fail "the mock Forgejo did not become ready"
}

stop_mock() {
    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill "$MOCK_PID" 2>/dev/null
        wait "$MOCK_PID" 2>/dev/null
    fi
    MOCK_PID=""
}

run_init() {
    local repo="$1"
    local log="$2"
    shift 2
    local root
    root="$(dirname "$repo")"
    local status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$root/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" "$@"
    ) >"$log" 2>&1 || status=$?
    if (( status != 0 )) \
        && [[ "${INIT_EXPECT_FAILURE:-0}" != "1" ]] \
        && ! grep -Fq 'open terminal failed: not a terminal' "$log"; then
        cat "$log"
        fail "$EXOMONAD_BIN $* failed with status $status"
    fi
    return 0
}

run_old_init() {
    local repo="$1"
    local log="$2"
    shift 2
    local root
    root="$(dirname "$repo")"
    local status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$root/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$OLD_BIN" "$@"
    ) >"$log" 2>&1 || status=$?
    echo "$status"
}

cleanup_inventory() {
    local repo="$1"
    local out="$2"
    local log="$3"
    local status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup inventory --out "$out"
    ) >"${out}.stdout" 2>"$log" || status=$?
    if (( status != 0 )); then cat "$log"; fail "cleanup inventory failed"; fi
    python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["fingerprint"])' "$out"
}

cleanup_apply() {
    local repo="$1"
    local inventory="$2"
    local fingerprint="$3"
    local reason="$4"
    local log="$5"
    local expectation="$6"
    shift 6
    local args=()
    local id
    for id in "$@"; do args+=(--target "$id"); done
    local status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply \
            --inventory "$inventory" --inventory-fingerprint "$fingerprint" \
            --reason "$reason" "${args[@]}"
    ) >"$log" 2>&1 || status=$?
    if [[ "$expectation" == "refuse" ]]; then
        (( status != 0 )) || { cat "$log"; fail "cleanup apply accepted a refused authorization"; }
        return 0
    fi
    (( status == 0 )) || { cat "$log"; fail "cleanup apply failed"; }
}

# cleanup_apply_mode <repo> <inventory> <fingerprint> <reason> <log> <mode> <ids...>
cleanup_apply_mode() {
    local repo="$1" inventory="$2" fingerprint="$3" reason="$4" log="$5" mode="$6"
    shift 6
    local args=()
    local id
    for id in "$@"; do args+=(--target "$id"); done
    local extra=()
    [[ "$mode" == "delete" ]] && extra+=(--delete-remote)
    local status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply \
            --inventory "$inventory" --inventory-fingerprint "$fingerprint" \
            --reason "$reason" "${extra[@]}" "${args[@]}"
    ) >"$log" 2>&1 || status=$?
    (( status == 0 )) || { cat "$log"; fail "cleanup apply ($mode) failed"; }
}

target_id() {
    local inventory="$1"
    local branch="$2"
    python3 - "$inventory" "$branch" <<'PY'
import json
import sys
document = json.load(open(sys.argv[1]))
for target in document["targets"]:
    if target.get("branch") == sys.argv[2] and target["cleanable"]:
        print(target["id"])
        break
else:
    raise SystemExit(f"no cleanable target for {sys.argv[2]}")
PY
}

remote_head() {
    git -C "$1" ls-remote --heads origin "refs/heads/$2" | awk '{print $1}'
}

assert_refuses() {
    local log="$1"
    local needle="$2"
    if ! grep -Fq 'refusing --recreate' "$log"; then
        cat "$log"
        fail "expected a --recreate refusal, none was printed"
    fi
    if ! grep -Fq "$needle" "$log"; then
        cat "$log"
        fail "the refusal does not name the expected reason ($needle)"
    fi
}

assert_no_recreate_refusal() {
    local log="$1"
    if grep -Fq 'refusing --recreate' "$log"; then
        cat "$log"
        fail "recreate still refuses the post-cleanup state"
    fi
}

assert_run_json_clean() {
    local repo="$1"
    local tail_before="$2"
    python3 - "$repo" "$tail_before" <<'PY'
import json
import sys
from pathlib import Path
repo = Path(sys.argv[1])
tail = int(sys.argv[2])
run = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
assert run.get("slices") == {}, f"fresh run replayed slices: {run.get('slices')}"
cursor = int(run.get("events", {}).get("last_consumed_offset", -1))
assert cursor >= tail, f"fresh cursor {cursor} is before the prior ledger tail {tail}"
PY
}

ledger_tail() {
    python3 - "$1" <<'PY'
import json
import sys
from pathlib import Path
repo = Path(sys.argv[1])
rows = []
for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl")):
    for line in segment.read_text().splitlines():
        if line.strip():
            rows.append(json.loads(line))
print(max((int(row["run_seq"]) for row in rows), default=0))
PY
}

no_replayed_rows() {
    local repo="$1"
    local since="$2"
    shift 2
    python3 - "$repo" "$since" "$@" <<'PY'
import json
import sys
from pathlib import Path
repo = Path(sys.argv[1])
since = int(sys.argv[2])
needles = sys.argv[3:]
rows = []
for segment in sorted((repo / ".exo/ledger/segments").glob("segment-*.jsonl")):
    for line in segment.read_text().splitlines():
        if line.strip():
            rows.append(json.loads(line))
bad = []
for row in rows:
    if int(row["run_seq"]) <= since:
        continue
    text = json.dumps(row)
    if any(needle in text for needle in needles):
        bad.append(row)
    if row.get("type") in {"tl.dispatch_intended", "tl.spawn_requested", "agent.spawned"}:
        bad.append(row)
assert not bad, f"fresh run replayed retired work: {bad[:2]}"
PY
}

# ---------------------------------------------------------------------------
# 1. Old code cannot reach a fresh start
# ---------------------------------------------------------------------------
step_1() {
    step 1 "the ded35037 build cannot reach a fresh start on the post-cleanup state"
    local repo
    repo="$(setup_repo oldcode)"
    local root; root="$(dirname "$repo")"
    python3 "$HELPER" seed-production --repo "$repo" > "$root/seed.json" \
        || fail "could not seed the production-shaped fixture"
    start_mock "$repo"
    assert_no_server
    if [[ -x "$OLD_BIN" ]]; then
        local status
        status="$(run_old_init "$repo" "$root/old-code-dry-run.log" \
            init --recreate --recreate-dry-run --session "$(new_session_name oldcode)")"
        # The old dry-run exits 0 but prints the gated plan; the destructive
        # path must still refuse. Both are recorded.
        grep -Fq "durable leaf identity is missing" "$root/old-code-dry-run.log" \
            || { cat "$root/old-code-dry-run.log"; fail "the old dry-run did not gate the remote-only leaf"; }
        grep -Fq "does not match the recorded publication head" "$root/old-code-dry-run.log" \
            || { cat "$root/old-code-dry-run.log"; fail "the old dry-run did not gate the drifted cleaned leaf"; }
        grep -Fq "no recorded process identity" "$root/old-code-dry-run.log" \
            || { cat "$root/old-code-dry-run.log"; fail "the old dry-run did not gate the legacy invocation"; }
        grep -Fq "base or unique commits cannot be verified" "$root/old-code-dry-run.log" \
            || { cat "$root/old-code-dry-run.log"; fail "the old dry-run did not gate the retained architecture remote"; }
        status="$(run_old_init "$repo" "$root/old-code-failure.log" \
            init --recreate --confirm-recreate --session "$(new_session_name oldcode)")"
        [[ "$status" != "0" ]] || { cat "$root/old-code-failure.log"; fail "the old build reached a fresh start"; }
        assert_refuses "$root/old-code-failure.log" "durable leaf identity is missing"
        assert_refuses "$root/old-code-failure.log" "does not match the recorded publication head"
        assert_refuses "$root/old-code-failure.log" "no recorded process identity"
        grep -Fq "base or unique commits cannot be verified" "$root/old-code-failure.log" \
            || { cat "$root/old-code-failure.log"; fail "the old build did not gate the retained architecture remote"; }
        cat "$root/old-code-dry-run.log" "$root/old-code-failure.log" > "$root/old-code.log"
        if [[ -n "$RETAIN" ]]; then
            mkdir -p "$RETAIN"
            cp "$root/old-code-dry-run.log" "$RETAIN/old-code-dry-run.log"
            cp "$root/old-code-failure.log" "$RETAIN/old-code-failure.log"
            cp "$root/old-code.log" "$RETAIN/old-code.log"
        fi
        say "old build plan gates and destructive refusal recorded"
    else
        [[ -n "$OLD_REFUSAL_LOG" && -s "$OLD_REFUSAL_LOG" ]] \
            || fail "the old build is absent and no captured refusal log was supplied (set E2E_REMOTE_RETIREMENT_OLD_BIN or E2E_REMOTE_RETIREMENT_OLD_REFUSAL); explicit environment skip"
        grep -Fq "durable leaf identity is missing" "$OLD_REFUSAL_LOG" \
            || fail "the captured old-code log lacks the missing-identity refusal"
        grep -Fq "does not match the recorded publication head" "$OLD_REFUSAL_LOG" \
            || fail "the captured old-code log lacks the head-drift refusal"
        grep -Fq "no recorded process identity" "$OLD_REFUSAL_LOG" \
            || fail "the captured old-code log lacks the legacy no-PID refusal"
        say "EXPLICIT SKIP: old binary absent; verified the captured ded35037 refusal log $OLD_REFUSAL_LOG"
    fi
    pass REMOTERETIRE-1
}

# ---------------------------------------------------------------------------
# 2. Inventory covers the whole old run
# ---------------------------------------------------------------------------
step_2() {
    step 2 "inventory exposes the remote-only target and recognizes prior retirements"
    local repo
    repo="$(setup_repo inventory)"
    local root; root="$(dirname "$repo")"
    python3 "$HELPER" seed-production --repo "$repo" > "$root/seed.json" || fail "seed failed"
    start_mock "$repo"
    local inventory="$root/inventory.json"
    local fingerprint
    fingerprint="$(cleanup_inventory "$repo" "$inventory" "$root/inventory.log")"
    printf '%s\n' "$fingerprint" > "$root/fingerprint"
    python3 - "$inventory" <<'PY'
import json
import sys
document = json.load(open(sys.argv[1]))
by_id = {target["id"]: target for target in document["targets"]}
remote = [t for t in document["targets"] if t.get("branch") == "main.leaf-remote" and t["cleanable"]]
assert remote, f"remote-only leaf is not cleanable: {document['targets']}"
assert remote[0]["remote_head"], "remote-only target has no remote head"
assert remote[0]["head_source"] == "remote", remote[0]["head_source"]
assert by_id.get("retired:main.leaf-cleaned"), "prior cleaned leaf is not recognized"
assert by_id["retired:main.leaf-cleaned"]["retired_by"], "retired target lacks its operation id"
assert by_id.get("retired:main.arch"), "prior architecture retirement is not recognized"
assert by_id["retired:main.arch"]["remote_head"], "retired target lacks the retained remote head"
assert by_id.get("branch:main") and not by_id["branch:main"]["cleanable"], "protecting main failed"
PY
    say "remote-only leaf is a cleanable target; prior leaf and architecture retirements are recognized"
    pass REMOTERETIRE-2
}

# ---------------------------------------------------------------------------
# 3. PRESERVE-REMOTE flow reaches exactly one fresh plan
# ---------------------------------------------------------------------------
step_3() {
    step 3 "PRESERVE-REMOTE cleanup reaches one fresh plan with no replay or duplicate effects"
    local repo
    repo="$(setup_repo preserve)"
    local root; root="$(dirname "$repo")"
    python3 "$HELPER" seed-production --repo "$repo" > "$root/seed.json" || fail "seed failed"
    start_mock "$repo"
    local inventory="$root/inventory.json"
    local fingerprint
    fingerprint="$(cleanup_inventory "$repo" "$inventory" "$root/inventory.log")"
    local id
    id="$(target_id "$inventory" main.leaf-remote)"
    local before
    before="$(remote_head "$repo" main.leaf-remote)"
    cleanup_apply "$repo" "$inventory" "$fingerprint" \
        "operator: preserve the verified remote and retire the old run" \
        "$root/apply.log" ok "$id"
    local operation
    operation="$(grep -F 'fresh cleanup completed:' "$root/apply.log" | tail -1 | sed 's/.*: //')"
    [[ -n "$operation" ]] || { cat "$root/apply.log"; fail "apply did not report a completed operation"; }
    [[ "$(remote_head "$repo" main.leaf-remote)" == "$before" ]] \
        || fail "PRESERVE-REMOTE changed the remote ref"
    local seed; seed="$(cat "$root/seed.json")"
    local remote_head_expected
    remote_head_expected="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["remote_leaf_head"])' "$seed")"
    [[ "$(git -C "$repo" rev-parse "refs/exo-cleanup/$operation/main.leaf-remote")" == "$remote_head_expected" ]] \
        || fail "the remote-only head was not preserved in the backup ref"
    # A retained remote that moved away from the operation's recorded head
    # un-retires the branch and must gate again.
    local cleaned_actual main_head
    cleaned_actual="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["cleaned_actual"])' "$seed")"
    main_head="$(git -C "$repo" rev-parse refs/heads/main)"
    (
        cd "$repo"
        GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            git push -q --force origin "$main_head:refs/heads/main.leaf-cleaned"
    ) || fail "could not move the retired remote head"
    run_init "$repo" "$root/moved-dry-run.log" \
        init --recreate --recreate-dry-run --session "$(new_session_name preserve)"
    grep -Fq "main.leaf-cleaned -> preserve" "$root/moved-dry-run.log" \
        || { cat "$root/moved-dry-run.log"; fail "a moved retained remote head did not un-retire the branch"; }
    (
        cd "$repo"
        GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            git push -q --force origin "$cleaned_actual:refs/heads/main.leaf-cleaned"
    ) || fail "could not restore the retired remote head"
    local tail_before
    tail_before="$(ledger_tail "$repo")"
    assert_no_server
    run_init "$repo" "$root/dry-run.log" \
        init --recreate --recreate-dry-run --session "$(new_session_name preserve)"
    assert_no_recreate_refusal "$root/dry-run.log"
    for needle in main.leaf-remote main.leaf-cleaned main.arch; do
        if grep -Fq "$needle" "$root/dry-run.log"; then
            cat "$root/dry-run.log"
            fail "the dry-run plan still enumerates $needle"
        fi
    done
    run_init "$repo" "$root/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name preserve)"
    run_init "$repo" "$root/start.log" \
        init --start --session "$(new_session_name preserve)"
    assert_run_json_clean "$repo" "$tail_before"
    no_replayed_rows "$repo" "$tail_before" main.leaf-remote main.leaf-cleaned main.arch main.stage
    kill_owned_server
    assert_no_server
    # A simulated restart of init must not duplicate the operation or recoveries.
    local operations_before
    operations_before="$(find "$repo/.exo/tl-loop/fresh-cleanup" -mindepth 1 -maxdepth 1 -type d | wc -l)"
    run_init "$repo" "$root/restart-dry-run.log" \
        init --recreate --recreate-dry-run --session "$(new_session_name preserve)"
    assert_no_recreate_refusal "$root/restart-dry-run.log"
    [[ "$(find "$repo/.exo/tl-loop/fresh-cleanup" -mindepth 1 -maxdepth 1 -type d | wc -l)" == "$operations_before" ]] \
        || fail "a restarted init created another cleanup operation"
    local recovery_count
    recovery_count="$(find "$repo/.exo/tl-loop/invocation-recovery" -name '*.json' 2>/dev/null | wc -l)"
    run_init "$repo" "$root/restart-recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name preserve)"
    [[ "$(find "$repo/.exo/tl-loop/invocation-recovery" -name '*.json' 2>/dev/null | wc -l)" == "$recovery_count" ]] \
        || fail "a restarted destructive recreate duplicated an invocation recovery"
    kill_owned_server
    assert_no_server
    printf '%s\n' "$operation" > "$root/operation"
    pass REMOTERETIRE-3
}

# ---------------------------------------------------------------------------
# 4. DELETE-REMOTE is separately authorized
# ---------------------------------------------------------------------------
step_4() {
    step 4 "DELETE-REMOTE requires the opt-in and deletes only the exact verified refs"
    local preserve_repo
    preserve_repo="$(setup_repo delete-preserve)"
    local preserve_root; preserve_root="$(dirname "$preserve_repo")"
    python3 "$HELPER" seed-remote-only --repo "$preserve_repo" \
        --branch main.leaf-preserve --pr 911 --agent leaf-preserve > "$preserve_root/seed.json" \
        || fail "could not seed the preserve fixture"
    start_mock "$preserve_repo"
    local inventory="$preserve_root/inventory.json"
    local fingerprint
    fingerprint="$(cleanup_inventory "$preserve_repo" "$inventory" "$preserve_root/inventory.log")"
    local id
    id="$(target_id "$inventory" main.leaf-preserve)"
    cleanup_apply_mode "$preserve_repo" "$inventory" "$fingerprint" \
        "operator: default preserve" "$preserve_root/apply.log" preserve "$id"
    [[ -n "$(remote_head "$preserve_repo" main.leaf-preserve)" ]] \
        || fail "a default apply deleted a remote ref"
    stop_mock

    local repo
    repo="$(setup_repo delete-mode)"
    local root; root="$(dirname "$repo")"
    python3 "$HELPER" seed-remote-only --repo "$repo" \
        --branch main.leaf-delete --pr 912 --agent leaf-delete > "$root/leaf.json" || fail "seed failed"
    python3 "$HELPER" seed-remote-ordered --repo "$repo" \
        --branch main.arch-delete --pr 47 --agent arch-delete > "$root/arch.json" || fail "seed arch failed"
    start_mock "$repo"
    inventory="$root/inventory.json"
    fingerprint="$(cleanup_inventory "$repo" "$inventory" "$root/inventory.log")"
    local leaf_id arch_id
    leaf_id="$(target_id "$inventory" main.leaf-delete)"
    arch_id="$(target_id "$inventory" main.arch-delete)"
    cleanup_apply_mode "$repo" "$inventory" "$fingerprint" \
        "operator: separately authorized remote deletion" "$root/delete.log" delete "$leaf_id" "$arch_id"
    [[ -z "$(remote_head "$repo" main.leaf-delete)" ]] || fail "the leaf remote ref survived DELETE-REMOTE"
    [[ -z "$(remote_head "$repo" main.arch-delete)" ]] || fail "the architecture remote ref survived DELETE-REMOTE"
    [[ -n "$(remote_head "$repo" main)" ]] || fail "DELETE-REMOTE touched main"
    grep -Fq 'fresh cleanup completed:' "$root/delete.log" || { cat "$root/delete.log"; fail "delete apply did not complete"; }
    assert_no_server
    run_init "$repo" "$root/dry-run.log" \
        init --recreate --recreate-dry-run --session "$(new_session_name delete-mode)"
    assert_no_recreate_refusal "$root/dry-run.log"
    stop_mock

    local moved
    moved="$(setup_repo delete-moved)"
    local moved_root; moved_root="$(dirname "$moved")"
    python3 "$HELPER" seed-remote-only --repo "$moved" \
        --branch main.leaf-moved --pr 913 --agent leaf-moved > "$moved_root/seed.json" || fail "seed failed"
    start_mock "$moved"
    inventory="$moved_root/inventory.json"
    fingerprint="$(cleanup_inventory "$moved" "$inventory" "$moved_root/inventory.log")"
    id="$(target_id "$inventory" main.leaf-moved)"
    (
        cd "$moved"
        printf 'moved\n' > moved.txt
        git add moved.txt
        git commit -q -m "moved head"
        git push -q --force origin "main:refs/heads/main.leaf-moved"
    ) || fail "could not move the remote head"
    local status=0
    (
        cd "$moved"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$(dirname "$moved")/git-ssh" \
            CHAINLINK_DB="$moved/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply \
            --inventory "$inventory" --inventory-fingerprint "$fingerprint" \
            --reason "operator: moved head must refuse" --delete-remote --target "$id"
    ) > "$moved_root/apply.log" 2>&1 || status=$?
    (( status != 0 )) || { cat "$moved_root/apply.log"; fail "a moved remote head was deleted"; }
    [[ -n "$(remote_head "$moved" main.leaf-moved)" ]] || fail "a refused delete removed the remote ref"
    grep -Eq 'changed|fingerprint' "$moved_root/apply.log" \
        || { cat "$moved_root/apply.log"; fail "the moved-head refusal does not explain the change"; }
    stop_mock
    pass REMOTERETIRE-4
}

# ---------------------------------------------------------------------------
# 5. Negatives and crash/concurrency recovery
# ---------------------------------------------------------------------------
step_5() {
    step 5 "negatives, partial crash resume, repeat and concurrent apply"

    # 5a missing target / 5f protected main / 5e dirty unowned worktree.
    local repo
    repo="$(setup_repo negatives)"
    local root; root="$(dirname "$repo")"
    python3 "$HELPER" seed-production --repo "$repo" > "$root/seed.json" || fail "seed failed"
    # An unrelated dirty worktree must never become cleanable.
    (
        cd "$repo"
        git branch -f feature-unrelated main
        git worktree add -q .exo/worktrees/unrelated feature-unrelated
        printf 'keep me\n' > .exo/worktrees/unrelated/dirty.txt
    ) || fail "could not seed the unrelated dirty worktree"
    start_mock "$repo"
    local inventory="$root/inventory.json"
    local fingerprint
    fingerprint="$(cleanup_inventory "$repo" "$inventory" "$root/inventory.log")"
    python3 - "$inventory" "$repo" <<'PY'
import json
import sys
document = json.load(open(sys.argv[1]))
by_id = {target["id"]: target for target in document["targets"]}
assert by_id["branch:main"]["cleanable"] is False
assert any(target["id"].startswith("worktree:") and not target["cleanable"] for target in document["targets"])
assert any("not owned" in reason for target in document["targets"] for reason in target["blocking_reasons"])
PY
    local worktree_id
    worktree_id="$(python3 - "$inventory" <<'PY'
import json,sys
document=json.load(open(sys.argv[1]))
print(next(t["id"] for t in document["targets"] if t["id"].startswith("worktree:") and not t["cleanable"]))
PY
)"
    local status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$root/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: missing" \
            --target does-not-exist
    ) > "$root/missing.log" 2>&1 || status=$?
    (( status != 0 )) || { cat "$root/missing.log"; fail "an unknown target was accepted"; }
    grep -Fq 'unknown cleanup target' "$root/missing.log" || fail "missing target refusal is unclear"
    status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$root/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: protected" \
            --target worktree:$repo/.exo/worktrees/unrelated
    ) > "$root/dirty.log" 2>&1 || status=$?
    (( status != 0 )) || { cat "$root/dirty.log"; fail "an unowned dirty worktree was cleaned"; }
    grep -Eq 'not cleanable|not owned' "$root/dirty.log" || { cat "$root/dirty.log"; fail "dirty refusal is unclear"; }
    status=0
    (
        cd "$repo"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$root/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: main" \
            --target branch:main
    ) > "$root/main.log" 2>&1 || status=$?
    (( status != 0 )) || { cat "$root/main.log"; fail "main was cleaned"; }
    grep -Fq 'not cleanable' "$root/main.log" || { cat "$root/main.log"; fail "main refusal is unclear"; }
    say "5a missing target, 5e dirty unowned worktree, and 5f protected main refuse"
    stop_mock

    # 5b changed ref head after inventory.
    local changed
    changed="$(setup_repo changed)"
    local changed_root; changed_root="$(dirname "$changed")"
    python3 "$HELPER" seed-remote-only --repo "$changed" \
        --branch main.leaf-changed --pr 921 --agent leaf-changed > "$changed_root/seed.json" || fail "seed failed"
    start_mock "$changed"
    inventory="$changed_root/inventory.json"
    fingerprint="$(cleanup_inventory "$changed" "$inventory" "$changed_root/inventory.log")"
    local id
    id="$(target_id "$inventory" main.leaf-changed)"
    (
        cd "$changed"
        printf 'changed\n' > changed.txt
        git add changed.txt
        git commit -q -m "changed head"
        git push -q --force origin "main:refs/heads/main.leaf-changed"
    ) || fail "could not move the changed head"
    status=0
    (
        cd "$changed"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$changed_root/git-ssh" \
            CHAINLINK_DB="$changed/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: changed" --target "$id"
    ) > "$changed_root/apply.log" 2>&1 || status=$?
    (( status != 0 )) || { cat "$changed_root/apply.log"; fail "a changed ref head was cleaned"; }
    [[ -n "$(remote_head "$changed" main.leaf-changed)" ]] || fail "a refused changed-head apply removed the ref"
    say "5b a changed ref head refuses before any change"
    stop_mock

    # 5c forge unreachable.
    local unreachable
    unreachable="$(setup_repo unreachable no)"
    local unreachable_root; unreachable_root="$(dirname "$unreachable")"
    python3 "$HELPER" seed-remote-only --repo "$unreachable" \
        --branch main.leaf-unreachable --pr 922 --agent leaf-unreachable > "$unreachable_root/seed.json" || fail "seed failed"
    inventory="$unreachable_root/inventory.json"
    status=0
    (
        cd "$unreachable"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$unreachable_root/git-ssh" \
            CHAINLINK_DB="$unreachable/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup inventory --out "$inventory"
    ) > "$unreachable_root/inventory.stdout" 2> "$unreachable_root/inventory.log" || status=$?
    (( status != 0 )) || { cat "$unreachable_root/inventory.log"; fail "an unreachable forge produced an inventory"; }
    grep -Eqi 'forgejo|fj |pull request|pr #' "$unreachable_root/inventory.log" \
        || { cat "$unreachable_root/inventory.log"; fail "the unreachable-forge refusal is unclear"; }
    say "5c an unreachable forge refuses instead of guessing PR state"
    stop_mock

    # 5d conflicting ownership and 5i partial crash resume / 5j repeat apply.
    local conflict
    conflict="$(setup_repo conflict)"
    local conflict_root; conflict_root="$(dirname "$conflict")"
    python3 "$HELPER" seed-remote-only --repo "$conflict" \
        --branch main.leaf-conflict --pr 923 --agent leaf-conflict > "$conflict_root/seed.json" || fail "seed failed"
    start_mock "$conflict"
    inventory="$conflict_root/inventory.json"
    fingerprint="$(cleanup_inventory "$conflict" "$inventory" "$conflict_root/inventory.log")"
    id="$(target_id "$inventory" main.leaf-conflict)"
    python3 "$HELPER" seed-incomplete-operation --repo "$conflict" --inventory "$inventory" --target "$id" >/dev/null \
        || fail "could not seed the conflicting operation"
    status=0
    (
        cd "$conflict"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$conflict_root/git-ssh" \
            CHAINLINK_DB="$conflict/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: conflict" --target "$id"
    ) > "$conflict_root/conflict.log" 2>&1 || status=$?
    (( status != 0 )) || { cat "$conflict_root/conflict.log"; fail "a conflicting half-done operation was ignored"; }
    grep -Fq 'partway through' "$conflict_root/conflict.log" || { cat "$conflict_root/conflict.log"; fail "conflict refusal is unclear"; }
    rm -rf "$conflict/.exo/tl-loop/fresh-cleanup/otherop0000000000000000000000001"
    say "5d a conflicting half-done operation refuses"
    stop_mock

    # 5i partial crash: complete an apply, remove the record, trim the journal
    # to the backup phase, and resume the same authorization.
    local crash
    crash="$(setup_repo crash)"
    local crash_root; crash_root="$(dirname "$crash")"
    python3 "$HELPER" seed-remote-only --repo "$crash" \
        --branch main.leaf-crash --pr 924 --agent leaf-crash > "$crash_root/seed.json" || fail "seed failed"
    start_mock "$crash"
    inventory="$crash_root/inventory.json"
    fingerprint="$(cleanup_inventory "$crash" "$inventory" "$crash_root/inventory.log")"
    id="$(target_id "$inventory" main.leaf-crash)"
    cleanup_apply_mode "$crash" "$inventory" "$fingerprint" \
        "operator: crash resume" "$crash_root/first.log" preserve "$id"
    local operation
    operation="$(grep -F 'fresh cleanup completed:' "$crash_root/first.log" | tail -1 | sed 's/.*: //')"
    local opdir="$crash/.exo/tl-loop/fresh-cleanup/$operation"
    rm -f "$opdir/operation.json"
    python3 - "$opdir/journal.jsonl" <<'PY'
import json,sys
path=sys.argv[1]
events=[json.loads(line) for line in open(path) if line.strip()]
keep=[]
for event in events:
    if event["phase"] in {"authorized","operation_completed"}:
        continue
    keep.append(event)
    if event["phase"] == "backup_ref":
        break
open(path,"w").write("".join(json.dumps(event)+"\n" for event in keep))
PY
    cleanup_apply_mode "$crash" "$inventory" "$fingerprint" \
        "operator: crash resume" "$crash_root/resume.log" preserve "$id"
    grep -Fq 'resumed and completed' "$crash_root/resume.log" \
        || { cat "$crash_root/resume.log"; fail "the resumed apply did not say it resumed"; }
    [[ -f "$opdir/operation.json" ]] || fail "the resumed apply did not publish the operation record"
    local before_hash after_hash
    before_hash="$(sha256sum "$opdir/operation.json" "$opdir/journal.jsonl" | sha256sum)"
    cleanup_apply_mode "$crash" "$inventory" "$fingerprint" \
        "operator: crash resume" "$crash_root/repeat.log" preserve "$id"
    grep -Fq 'fresh cleanup already complete:' "$crash_root/repeat.log" \
        || { cat "$crash_root/repeat.log"; fail "a repeat apply did not say already complete"; }
    after_hash="$(sha256sum "$opdir/operation.json" "$opdir/journal.jsonl" | sha256sum)"
    [[ "$before_hash" == "$after_hash" ]] || fail "a repeat apply rewrote the operation evidence"
    say "5i a partial crash resumes, and 5j a repeat apply is a byte-identical no-op"
    stop_mock

    # 5k concurrent apply.
    local concurrent
    concurrent="$(setup_repo concurrent)"
    local concurrent_root; concurrent_root="$(dirname "$concurrent")"
    python3 "$HELPER" seed-remote-only --repo "$concurrent" \
        --branch main.leaf-concurrent --pr 925 --agent leaf-concurrent > "$concurrent_root/seed.json" || fail "seed failed"
    start_mock "$concurrent"
    inventory="$concurrent_root/inventory.json"
    fingerprint="$(cleanup_inventory "$concurrent" "$inventory" "$concurrent_root/inventory.log")"
    id="$(target_id "$inventory" main.leaf-concurrent)"
    (
        cd "$concurrent"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$concurrent_root/git-ssh" \
            CHAINLINK_DB="$concurrent/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: concurrent" --target "$id"
    ) > "$concurrent_root/one.log" 2>&1 &
    local one=$!
    (
        cd "$concurrent"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$concurrent_root/git-ssh" \
            CHAINLINK_DB="$concurrent/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: concurrent" --target "$id"
    ) > "$concurrent_root/two.log" 2>&1 &
    local two=$!
    wait "$one" || { cat "$concurrent_root/one.log"; fail "the first concurrent apply failed"; }
    wait "$two" || { cat "$concurrent_root/two.log"; fail "the second concurrent apply failed"; }
    local operations
    operations="$(find "$concurrent/.exo/tl-loop/fresh-cleanup" -mindepth 1 -maxdepth 1 -type d | wc -l)"
    [[ "$operations" == "1" ]] || fail "concurrent apply created $operations operations"
    grep -Eq 'fresh cleanup (completed|already complete|resumed)' "$concurrent_root/one.log"
    grep -Eq 'fresh cleanup (completed|already complete|resumed)' "$concurrent_root/two.log"
    say "5k concurrent apply runs exactly once"
    stop_mock

    # 5l unverifiable remote-only backup object.
    local unverifiable
    unverifiable="$(setup_repo unverifiable)"
    local unverifiable_root; unverifiable_root="$(dirname "$unverifiable")"
    python3 "$HELPER" seed-remote-only --repo "$unverifiable" \
        --branch main.leaf-unverifiable --pr 926 --agent leaf-unverifiable > "$unverifiable_root/seed.json" || fail "seed failed"
    start_mock "$unverifiable"
    inventory="$unverifiable_root/inventory.json"
    fingerprint="$(cleanup_inventory "$unverifiable" "$inventory" "$unverifiable_root/inventory.log")"
    id="$(target_id "$inventory" main.leaf-unverifiable)"
    cleanup_apply_mode "$unverifiable" "$inventory" "$fingerprint" \
        "operator: unverifiable backup" "$unverifiable_root/first.log" preserve "$id"
    operation="$(grep -F 'fresh cleanup completed:' "$unverifiable_root/first.log" | tail -1 | sed 's/.*: //')"
    local head
    head="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["head"])' "$(cat "$unverifiable_root/seed.json")")"
    rm -rf "$unverifiable/.exo/tl-loop/fresh-cleanup/$operation"
    local object_path="$unverifiable/.git/objects/${head:0:2}/${head:2}"
    [[ -f "$object_path" ]] || fail "the fixture object is not loose; cannot exercise the missing-object refusal"
    mv "$object_path" "$unverifiable_root/object.bak"
    status=0
    (
        cd "$unverifiable"
        env HOME="$RR_HOME" CODEX_HOME="$CODEX_HOME" GIT_SSH_COMMAND="$unverifiable_root/git-ssh" \
            CHAINLINK_DB="$unverifiable/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply --inventory "$inventory" \
            --inventory-fingerprint "$fingerprint" --reason "operator: unverifiable backup" --target "$id"
    ) > "$unverifiable_root/unverifiable.log" 2>&1 || status=$?
    mv "$unverifiable_root/object.bak" "$object_path"
    (( status != 0 )) || { cat "$unverifiable_root/unverifiable.log"; fail "an unverifiable backup object was accepted"; }
    grep -Fq 'not present' "$unverifiable_root/unverifiable.log" \
        || { cat "$unverifiable_root/unverifiable.log"; fail "the missing-object refusal is unclear"; }
    [[ -n "$(remote_head "$unverifiable" main.leaf-unverifiable)" ]] || fail "a refused apply deleted the remote ref"
    say "5l a remote-only backup whose object is absent refuses"
    stop_mock

    # 5g live controller and 5h unknown controller.
    local live
    live="$(setup_repo live-controller)"
    local live_root; live_root="$(dirname "$live")"
    python3 "$HELPER" seed-unknown-legacy --repo "$live" > "$live_root/seed.json" || fail "seed failed"
    python3 - "$live/.exo/tl-loop/controller-lifecycle.lock" <<'PY' &
import fcntl
import sys
import time
handle = open(sys.argv[1], "w")
handle.write('{"pid": 1, "acquired_at": 1.0}\n')
handle.flush()
fcntl.flock(handle, fcntl.LOCK_EX)
time.sleep(300)
PY
    LOCK_HELPER_PID=$!
    for _ in $(seq 1 100); do
        [[ -s "$live/.exo/tl-loop/controller-lifecycle.lock" ]] && break
        sleep 0.05
    done
    assert_no_server
    INIT_EXPECT_FAILURE=1 run_init "$live" "$live_root/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name live)"
    assert_refuses "$live_root/recreate.log" "is gated"
    grep -Fq 'is held' "$live_root/recreate.log" || fail "the live controller refusal does not name the held lock"
    kill -0 "$LOCK_HELPER_PID" 2>/dev/null || fail "the live controller helper was killed"
    kill "$LOCK_HELPER_PID" 2>/dev/null
    wait "$LOCK_HELPER_PID" 2>/dev/null
    LOCK_HELPER_PID=""
    say "5g a held controller lock stays gated and no process is stopped"

    local unknown
    unknown="$(setup_repo unknown-controller)"
    local unknown_root; unknown_root="$(dirname "$unknown")"
    python3 "$HELPER" seed-unknown-legacy --repo "$unknown" > "$unknown_root/seed.json" || fail "seed failed"
    assert_no_server
    INIT_EXPECT_FAILURE=1 run_init "$unknown" "$unknown_root/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name unknown)"
    assert_refuses "$unknown_root/recreate.log" "no structural controller-liveness proof"
    grep -Fq 'Supply the recorded process identity' "$unknown_root/recreate.log" \
        || fail "the unknown-controller refusal does not say how to supply evidence"
    local evidence="$unknown/.exo/tl-loop/invocation-evidence/stage-inv-stage.json"
    [[ -f "$evidence" ]] || fail "the unknown-controller evidence record was not published"
    python3 - "$evidence" <<'PY'
import json,sys
record=json.load(open(sys.argv[1]))
assert record["action"] == "collected_legacy_invocation_evidence"
assert record["evidence"]["decision"] == "gated"
assert record["evidence"]["missing_evidence"]
PY
    say "5h an unknown controller stays gated, names the missing evidence, and is audited"
    pass REMOTERETIRE-5
}

# ---------------------------------------------------------------------------
# 6. Retained artifact fingerprints
# ---------------------------------------------------------------------------
step_6() {
    step 6 "retained artifact fingerprints"
    [[ -n "$RETAIN" ]] || fail "E2E_REMOTE_RETIREMENT_RETAIN is required for step 6; explicit environment skip"
    local repo
    repo="$WORK/preserve/repo"
    [[ -d "$repo" ]] || fail "the preserve fixture is missing; run step 3 first"
    local operation
    operation="$(cat "$WORK/preserve/operation" 2>/dev/null || true)"
    [[ -n "$operation" ]] || fail "the preserve operation id is missing"
    mkdir -p "$RETAIN"
    local out="$RETAIN/remote-retirement-fingerprints.json"
    python3 "$HELPER" fingerprints --repo "$repo" --operation "$operation" \
        --out "$out" >/dev/null || fail "could not retain fingerprints"
    grep -Fq 'backup_refs' "$out" || fail "the fingerprint file lacks backup refs"
    grep -Fq 'remote_heads' "$out" || fail "the fingerprint file lacks remote heads"
    grep -Fq 'operation.json' "$out" || fail "the fingerprint file lacks the operation record"
    say "retained fingerprints: $out"
    pass REMOTERETIRE-6
}

# ---------------------------------------------------------------------------
# 7. Explicit environment mode
# ---------------------------------------------------------------------------
step_7() {
    step 7 "environment and isolation"
    assert_no_server
    if [[ -x "$OLD_BIN" ]]; then
        say "old-code binary: $OLD_BIN"
    else
        say "EXPLICIT SKIP: old-code binary absent at $OLD_BIN; step 1 verified $OLD_REFUSAL_LOG"
    fi
    [[ -n "$RETAIN" ]] || say "EXPLICIT SKIP: E2E_REMOTE_RETIREMENT_RETAIN is unset; step 6 will fail rather than silently pass"
    pass REMOTERETIRE-7
}

if want_step 1; then step_1; fi
if want_step 2; then step_2; fi
if want_step 3; then step_3; fi
if want_step 4; then step_4; fi
if want_step 5; then step_5; fi
if want_step 6; then step_6; fi
if want_step 7; then step_7; fi

assert_no_server
printf 'REMOTERETIRE-ALL PASS\n'
