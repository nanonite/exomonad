#!/usr/bin/env bash
# Compiled actual-init acceptance for #1610.
#
# A. STALE INVOCATION (#1608 follow-up): the shipped
#    `exomonad init --recreate --confirm-recreate` decides stale-invocation
#    recovery from the real tmux socket state and the real /proc process
#    identity. Every fixture owns a disposable repository, an isolated
#    TMUX_TMPDIR with no server (or exactly one run-owned server for step 6),
#    and a genuinely dead or live recorded process.
#
# B. FRESH CLEANUP (#1609 follow-up): the three stale classes are seeded with
#    generic names, plain recreate refuses, `exomonad cleanup inventory|apply`
#    retires exactly the named targets with backup refs and archives, a stale
#    authorization refuses, a repeat apply is a no-op, and a later compiled
#    `init --recreate` + `init --start` creates a fresh run with no replay and
#    no duplicate effects.
#
# Selected by E2E_STALE_CLEANUP_ONLY=1 in run.sh, which supplies the Phase 0
# build, fresh WASM, isolated HOME/Codex home and a run-scoped tmux server.
set -uo pipefail

export NO_COLOR=1

EXOMONAD_BIN="${1:?binary path required}"
STALE_DIR="${2:?fixture directory required}"
STALE_HOME="${3:?isolated home required}"
CODEX_HOME="${4:?Codex home required}"
SOURCE_ROOT="${5:?source workspace required}"
WASM_DIR="${6:?fresh WASM directory required}"
mkdir -p "$STALE_DIR" "$STALE_HOME" "$CODEX_HOME"
# Every init runs with cwd inside a disposable repository, so every path this
# script passes to a command must be absolute before the first cd.
EXOMONAD_BIN="$(cd "$(dirname "$EXOMONAD_BIN")" && pwd)/$(basename "$EXOMONAD_BIN")"
STALE_HOME="$(cd "$STALE_HOME" && pwd)"
CODEX_HOME="$(cd "$CODEX_HOME" && pwd)"
SOURCE_ROOT="$(cd "$SOURCE_ROOT" && pwd)"
WASM_DIR="$(cd "$WASM_DIR" && pwd)"
HELPER="$SOURCE_ROOT/tests/e2e/init-recovery/stale_cleanup_fixture.py"
MOCK_SERVER="$SOURCE_ROOT/tests/e2e/init-recovery/stale-cleanup-forgejo.py"
TMUX_SOCKET_DIR="${TMUX_TMPDIR:?run-scoped TMUX_TMPDIR required by the harness}"
STEPS="${E2E_STALE_CLEANUP_STEP:-all}"
RETAIN="${E2E_STALE_CLEANUP_RETAIN:-}"

MOCK_PID=""
LIVE_HELPER_PID=""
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
    if [[ -e "$path" ]]; then
        stat -c '%i %Y %s' "$path"
    else
        printf 'absent\n'
    fi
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
    if [[ -n "$LIVE_HELPER_PID" ]] && kill -0 "$LIVE_HELPER_PID" 2>/dev/null; then
        kill "$LIVE_HELPER_PID" 2>/dev/null
        wait "$LIVE_HELPER_PID" 2>/dev/null
    fi
    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill "$MOCK_PID" 2>/dev/null
        wait "$MOCK_PID" 2>/dev/null
    fi
    # Only the run-owned server is ever addressed: TMUX_TMPDIR is the
    # run-scoped directory supplied by run.sh and TMUX/TMUX_PANE are scrubbed.
    tmux_iso kill-server 2>/dev/null
    if tmux_iso list-sessions >/dev/null 2>&1; then
        printf 'ERROR: stale-cleanup tmux server survived teardown\n' >&2
        status=1
    fi
    if [[ -n "$DEFAULT_SOCKET_BEFORE" ]] \
        && [[ "$(default_socket_state)" != "$DEFAULT_SOCKET_BEFORE" ]]; then
        printf 'ERROR: the default tmux server changed during the run\n' >&2
        status=1
    fi
    if (( status != 0 )); then
        printf 'ERROR: stale-cleanup acceptance failed; fixture kept at %s\n' "$STALE_DIR" >&2
    else
        rm -rf -- "$STALE_DIR"
    fi
    exit "$status"
}
trap cleanup EXIT INT TERM

mkdir -p "$STALE_DIR" "$STALE_HOME/.exo" "$CODEX_HOME"
DEFAULT_SOCKET_BEFORE="$(default_socket_state)"
say "default tmux socket state: $DEFAULT_SOCKET_BEFORE"
say "run-owned tmux directory: $TMUX_SOCKET_DIR"

python3 "$SOURCE_ROOT/scripts/build_tl_loop_archive.py" \
    --source "$SOURCE_ROOT/tl_loop" --output "$STALE_HOME/.exo/tl_loop.pyz" >/dev/null \
    || fail "could not build the isolated TL controller archive"
python3 "$SOURCE_ROOT/scripts/check_tl_loop_archive.py" \
    "$STALE_HOME/.exo/tl_loop.pyz" --source "$SOURCE_ROOT/tl_loop" >/dev/null \
    || fail "the isolated TL controller archive failed its source check"

export HOME="$STALE_HOME"
export EXOMONAD_CODEX_MODEL="${EXOMONAD_CODEX_MODEL:-e2e-unused-model}"
unset TMUX TMUX_PANE EXOMONAD_TMUX_SOCKET

# ---------------------------------------------------------------------------
# Fixture construction
# ---------------------------------------------------------------------------
new_session_name() { printf 'e2e-stale-%s' "$1"; }

setup_repo() {
    local name="$1"
    local root="$STALE_DIR/$name"
    local repo="$root/repo"
    local remote="$root/remote.git"
    mkdir -p "$root" "$repo"
    (
        cd "$repo"
        git init -q -b main
        git config user.name "Exomonad stale-cleanup acceptance"
        git config user.email "stale-cleanup-e2e@example.invalid"
        printf 'stale-cleanup acceptance base\n' > README.md
        mkdir -p docs
        printf 'acceptance notes\n' > docs/notes.txt
        git add -A
        git commit -q -m "stale-cleanup acceptance base"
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
        HOME="$STALE_HOME" CODEX_HOME="$CODEX_HOME" "$EXOMONAD_BIN" new \
            > "$root/new.log" 2>&1 \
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
        cat >> .exo/config.toml <<'EOF'

[reviewer]
agent_type = "codex"
model = "gpt-5.6-luna"
effort_level = "medium"
EOF
        export CHAINLINK_DB="$repo/.chainlink/issues.db"
        chainlink init --no-hooks --db "$CHAINLINK_DB" > "$root/chainlink-init.log" 2>&1 \
            || { cat "$root/chainlink-init.log"; fail "chainlink init failed for $name"; }
        # A failed git checkout in fixture setup can leave this behind; the
        # compiled binary must start from a real, clear repository.
        rm -f .git/index.lock
    ) || fail "fixture construction failed for $name"
    printf '%s\n' "$repo"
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
        env HOME="$STALE_HOME" CODEX_HOME="$CODEX_HOME" \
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

# Assert the fixture's ordered branch, worktree, identity, and invocation are
# all still intact (a refused recreate removed nothing).
assert_intact() {
    local repo="$1"
    local agent="$2"
    local branch="$3"
    local invocation_sha="$4"
    git -C "$repo" show-ref --verify --quiet "refs/heads/$branch" \
        || fail "ordered branch $branch was removed by a refused recreate"
    [[ -d "$repo/.exo/worktrees/$agent" ]] \
        || fail "ordered worktree for $agent was removed by a refused recreate"
    [[ -f "$repo/.exo/agents/$agent/identity.json" ]] \
        || fail "ordered identity for $agent was removed by a refused recreate"
    [[ -f "$repo/.exo/agents/$agent/invocation.json" ]] \
        || fail "ordered invocation for $agent was removed by a refused recreate"
    [[ "$(sha256sum "$repo/.exo/agents/$agent/invocation.json" | cut -d' ' -f1)" == "$invocation_sha" ]] \
        || fail "invocation bytes changed during a refused recreate"
    if [[ -d "$repo/.exo/tl-loop/invocation-recovery" ]] \
        && [[ -n "$(find "$repo/.exo/tl-loop/invocation-recovery" -maxdepth 1 -name '*.json' -print -quit)" ]]; then
        fail "a refused recreate wrote a recovery record"
    fi
}

assert_recovered() {
    local repo="$1"
    local agent="$2"
    local branch="$3"
    local invocation="$4"
    local invocation_sha="$5"
    local expect_outcome="${6:-}"
    local args=(
        verify-recovery
        --repo "$repo"
        --agent "$agent"
        --invocation "$invocation"
        --invocation-sha "$invocation_sha"
    )
    if [[ -n "$expect_outcome" ]]; then
        args+=(--expect-outcome "$expect_outcome")
    fi
    python3 "$HELPER" "${args[@]}" >/dev/null \
        || fail "stale-invocation audit record verification failed"
    git -C "$repo" show-ref --verify --quiet "refs/heads/$branch" \
        && fail "the recovered ordered branch $branch survived destructive recreate"
    [[ ! -e "$repo/.exo/worktrees/$agent" ]] \
        || fail "the recovered ordered worktree survived destructive recreate"
}

start_live_helper() {
    sleep 300 &
    LIVE_HELPER_PID=$!
    for _ in $(seq 1 100); do
        [[ -r "/proc/$LIVE_HELPER_PID/stat" ]] && return 0
        sleep 0.05
    done
    fail "the live helper process did not start"
}

stop_live_helper() {
    if [[ -n "$LIVE_HELPER_PID" ]] && kill -0 "$LIVE_HELPER_PID" 2>/dev/null; then
        kill "$LIVE_HELPER_PID" 2>/dev/null
        wait "$LIVE_HELPER_PID" 2>/dev/null
    fi
    LIVE_HELPER_PID=""
}

mock_url_from_config() {
    python3 - "$1" <<'PY'
import sys
from pathlib import Path
for line in (Path(sys.argv[1]) / ".exo" / "config.toml").read_text().splitlines():
    if line.strip().startswith("forgejo_url"):
        print(line.split("=", 1)[1].strip().strip('"'))
PY
}

ensure_mock_forgejo() {
    local repo="$1"
    local root
    root="$(dirname "$repo")"
    local url
    url="$(mock_url_from_config "$repo")"
    [[ -n "$url" ]] || fail "the fixture config has no forgejo_url"
    if curl -fsS "$url/api/v1/repos/owner/repo/pulls/101" >/dev/null 2>&1; then
        return 0
    fi
    local port="${url##*:}"
    python3 "$MOCK_SERVER" --repo "$repo" --port "$port" > "$root/mock.log" 2>&1 &
    MOCK_PID=$!
    local attempt
    for attempt in $(seq 1 100); do
        curl -fsS "$url/api/v1/repos/owner/repo/pulls/101" >/dev/null 2>&1 && return 0
        kill -0 "$MOCK_PID" 2>/dev/null \
            || { cat "$root/mock.log"; fail "the mock Forgejo exited before becoming ready"; }
        sleep 0.05
    done
    cat "$root/mock.log"
    fail "the mock Forgejo did not become ready at $url"
}

stop_mock_forgejo() {
    if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
        kill "$MOCK_PID" 2>/dev/null
        wait "$MOCK_PID" 2>/dev/null
    fi
    MOCK_PID=""
}

# ---------------------------------------------------------------------------
# A. STALE INVOCATION
# ---------------------------------------------------------------------------
stale_fixture() {
    local name="$1"
    local process="$2"
    local repo="$STALE_DIR/$name/repo"
    mkdir -p "$STALE_DIR/$name"
    setup_repo "$name" > "$STALE_DIR/$name/setup.log" 2>&1 \
        || { cat "$STALE_DIR/$name/setup.log"; fail "could not create the $name fixture"; }
    local seed
    if [[ "$process" == "live" || "$process" == "reuse" ]]; then
        start_live_helper
        local ticks
        ticks="$(python3 - "$LIVE_HELPER_PID" <<'PY'
import sys
raw = open(f"/proc/{sys.argv[1]}/stat", encoding="utf-8").read()
print(raw.rsplit(") ", 1)[1].split()[19])
PY
)"
        seed="$(python3 "$HELPER" seed-ordered --repo "$repo" --process "$process" \
            --pid "$LIVE_HELPER_PID" --start-ticks "$ticks")" \
            || fail "could not seed the $name ordered fixture"
    else
        seed="$(python3 "$HELPER" seed-ordered --repo "$repo" --process "$process")" \
            || fail "could not seed the $name ordered fixture"
    fi
    printf '%s\n' "$seed" > "$STALE_DIR/$name/seed.json"
}

step_1() {
    step 1 "dead recorded PID is recovered, historical invocation bytes stay identical"
    local seed repo agent branch invocation sha
    stale_fixture a1 dead
    seed="$(cat "$STALE_DIR/a1/seed.json")"
    repo="$STALE_DIR/a1/repo"
    agent="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["agent"])' "$seed")"
    branch="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["branch"])' "$seed")"
    invocation="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation"])' "$seed")"
    sha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation_sha256"])' "$seed")"
    assert_no_server
    run_init "$repo" "$STALE_DIR/a1/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a1)"
    grep -Fq "main.$agent -> remove" "$STALE_DIR/a1/recreate.log" \
        || { cat "$STALE_DIR/a1/recreate.log"; fail "the recreate plan did not remove the stale branch"; }
    assert_recovered "$repo" "$agent" "$branch" "$invocation" "$sha" "is dead"
    kill_owned_server
    assert_no_server
    pass STALEINV-1
}

step_2() {
    step 2 "live recorded PID refuses and removes nothing"
    local seed repo agent branch invocation sha
    stale_fixture a2 live
    seed="$(cat "$STALE_DIR/a2/seed.json")"
    repo="$STALE_DIR/a2/repo"
    agent="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["agent"])' "$seed")"
    branch="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["branch"])' "$seed")"
    invocation="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation"])' "$seed")"
    sha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation_sha256"])' "$seed")"
    assert_no_server
    INIT_EXPECT_FAILURE=1 run_init "$repo" "$STALE_DIR/a2/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a2)"
    assert_refuses "$STALE_DIR/a2/recreate.log" "is still running"
    assert_intact "$repo" "$agent" "$branch" "$sha"
    kill -0 "$LIVE_HELPER_PID" 2>/dev/null || fail "the live recorded process was killed"
    stop_live_helper
    pass STALEINV-2
}

step_3() {
    step 3 "an old record with no process identity refuses"
    local seed repo agent branch invocation sha
    stale_fixture a3 none
    seed="$(cat "$STALE_DIR/a3/seed.json")"
    repo="$STALE_DIR/a3/repo"
    agent="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["agent"])' "$seed")"
    branch="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["branch"])' "$seed")"
    invocation="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation"])' "$seed")"
    sha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation_sha256"])' "$seed")"
    assert_no_server
    INIT_EXPECT_FAILURE=1 run_init "$repo" "$STALE_DIR/a3/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a3)"
    assert_refuses "$STALE_DIR/a3/recreate.log" "has no recorded process identity"
    assert_intact "$repo" "$agent" "$branch" "$sha"
    pass STALEINV-3
}

step_4() {
    step 4 "a reused PID with different start ticks is a different process and recovers"
    local seed repo agent branch invocation sha
    stale_fixture a4 reuse
    seed="$(cat "$STALE_DIR/a4/seed.json")"
    repo="$STALE_DIR/a4/repo"
    agent="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["agent"])' "$seed")"
    branch="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["branch"])' "$seed")"
    invocation="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation"])' "$seed")"
    sha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation_sha256"])' "$seed")"
    assert_no_server
    run_init "$repo" "$STALE_DIR/a4/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a4)"
    assert_recovered "$repo" "$agent" "$branch" "$invocation" "$sha" "different process"
    kill -0 "$LIVE_HELPER_PID" 2>/dev/null \
        || fail "the reused-PID process was killed instead of distinguished"
    stop_live_helper
    kill_owned_server
    assert_no_server
    pass STALEINV-4
}

step_5() {
    step 5 "dry-run reports the same decision and a repeat destructive run records once"
    local seed repo agent branch invocation sha
    stale_fixture a5 dead
    seed="$(cat "$STALE_DIR/a5/seed.json")"
    repo="$STALE_DIR/a5/repo"
    agent="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["agent"])' "$seed")"
    branch="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["branch"])' "$seed")"
    invocation="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation"])' "$seed")"
    sha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation_sha256"])' "$seed")"
    assert_no_server
    run_init "$repo" "$STALE_DIR/a5/dry-run.log" \
        init --recreate --recreate-dry-run --session "$(new_session_name a5)"
    grep -Fq "main.$agent -> remove" "$STALE_DIR/a5/dry-run.log" \
        || { cat "$STALE_DIR/a5/dry-run.log"; fail "the dry-run plan did not remove the stale branch"; }
    grep -Fq "stale invocation $invocation recovered" "$STALE_DIR/a5/dry-run.log" \
        || { cat "$STALE_DIR/a5/dry-run.log"; fail "the dry-run plan did not report the stale decision"; }
    if [[ -d "$repo/.exo/tl-loop/invocation-recovery" ]] \
        && [[ -n "$(find "$repo/.exo/tl-loop/invocation-recovery" -maxdepth 1 -name '*.json' -print -quit)" ]]; then
        fail "the dry-run wrote a recovery record"
    fi
    run_init "$repo" "$STALE_DIR/a5/recreate-1.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a5)"
    assert_recovered "$repo" "$agent" "$branch" "$invocation" "$sha" "is dead"
    local record="$repo/.exo/tl-loop/invocation-recovery/$agent-$invocation.json"
    local first_sha
    first_sha="$(sha256sum "$record" | cut -d' ' -f1)"

    run_init "$repo" "$STALE_DIR/a5/recreate-2.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a5)"
    local count
    count="$(find "$repo/.exo/tl-loop/invocation-recovery" -maxdepth 1 -name '*.json' | wc -l)"
    [[ "$count" == "1" ]] || fail "a repeat destructive recreate recorded $count audit records"
    [[ "$(sha256sum "$record" | cut -d' ' -f1)" == "$first_sha" ]] \
        || fail "a repeat destructive recreate rewrote the audit record"
    kill_owned_server
    assert_no_server
    pass STALEINV-5
}

step_6() {
    step 6 "a present tmux server means absence is not established"
    local seed repo agent branch invocation sha
    stale_fixture a6 dead
    seed="$(cat "$STALE_DIR/a6/seed.json")"
    repo="$STALE_DIR/a6/repo"
    agent="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["agent"])' "$seed")"
    branch="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["branch"])' "$seed")"
    invocation="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation"])' "$seed")"
    sha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["invocation_sha256"])' "$seed")"
    assert_no_server
    tmux_iso new-session -d -s "e2e-stale-keeper" 'sleep 300'
    local socket="$TMUX_SOCKET_DIR/tmux-$(id -u)/default"
    case "$socket" in
        "$TMUX_SOCKET_DIR"/*) ;;
        *) fail "the isolated tmux socket is not inside the run-owned directory: $socket" ;;
    esac
    case "$socket" in
        /tmp/tmux-*) fail "the isolated tmux socket resolved to the default server: $socket" ;;
    esac
    [[ -S "$socket" ]] || fail "the isolated tmux server did not create $socket"
    tmux_iso display-message -p '#{pid}' >/dev/null 2>&1 \
        || fail "the isolated tmux server is not answering"

    INIT_EXPECT_FAILURE=1 run_init "$repo" "$STALE_DIR/a6/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name a6)"
    assert_refuses "$STALE_DIR/a6/recreate.log" "absence is not established"
    assert_intact "$repo" "$agent" "$branch" "$sha"
    kill_owned_server
    assert_no_server
    pass STALEINV-6
}

# ---------------------------------------------------------------------------
# B. FRESH CLEANUP
# ---------------------------------------------------------------------------
cleanup_targets=(ordered:main.stage-alpha leaf:main.leaf-alpha leaf:main.leaf-beta)

step_b1() {
    step B1 "plain recreate refuses on the three stale classes and removes nothing"
    local repo
    repo="$(setup_repo cleanup)"
    local seed
    seed="$(python3 "$HELPER" seed-cleanup --repo "$repo")" || fail "could not seed the cleanup fixture"
    printf '%s\n' "$seed" > "$STALE_DIR/cleanup/seed.json"
    local mock_port
    mock_port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
    python3 - "$repo" "http://127.0.0.1:$mock_port" <<'PY'
import sys
from pathlib import Path
config = Path(sys.argv[1]) / ".exo" / "config.toml"
text = config.read_text()
if "forgejo_url" not in text:
    text = text.replace(
        'worker_effort_level = "xhigh"\n',
        'worker_effort_level = "xhigh"\n'
        f'forgejo_url = "{sys.argv[2]}"\n'
        'forgejo_token = "stale-cleanup-token"\n',
    )
    config.write_text(text)
PY
    ensure_mock_forgejo "$repo"
    assert_no_server
    INIT_EXPECT_FAILURE=1 run_init "$repo" "$STALE_DIR/cleanup/refuse.log" \
        init --recreate --confirm-recreate --session "$(new_session_name cleanup)"
    assert_refuses "$STALE_DIR/cleanup/refuse.log" "durable leaf identity is missing"
    assert_refuses "$STALE_DIR/cleanup/refuse.log" "local branch head does not match the recorded publication head"
    for branch in main.leaf-alpha main.leaf-beta main.stage-alpha; do
        git -C "$repo" show-ref --verify --quiet "refs/heads/$branch" \
            || fail "refused recreate removed $branch"
    done
    [[ -d "$repo/.exo/worktrees/stage-alpha" ]] || fail "refused recreate removed the ordered worktree"
    pass FRESHCLEAN-1
}

step_b2() {
    step B2 "inventory classifies exactly the stale targets; stale authorization refuses"
    local repo="$STALE_DIR/cleanup/repo"
    [[ -d "$repo" ]] || fail "the cleanup fixture is missing; run B1 first"
    ensure_mock_forgejo "$repo"
    inventory_probe "$repo" \
        "$STALE_DIR/cleanup/inventory.json" \
        "$STALE_DIR/cleanup/inventory.log" \
        "$STALE_DIR/cleanup/inventory.stdout"
    local fingerprint
    fingerprint="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["fingerprint"])' "$STALE_DIR/cleanup/inventory.json")"
    [[ -n "$fingerprint" ]] || fail "the inventory printed no fingerprint"
    printf '%s\n' "$fingerprint" > "$STALE_DIR/cleanup/fingerprint"
    python3 "$HELPER" inventory --inventory "$STALE_DIR/cleanup/inventory.json" \
        --cleanable "${cleanup_targets[@]}" \
        --blocked branch:main branch:feature-unrelated \
        "worktree:$repo/.exo/worktrees/unrelated" >/dev/null \
        || fail "inventory target classification differs from the fixture"
    cp "$STALE_DIR/cleanup/inventory.json" "$STALE_DIR/cleanup/inventory-stale.json"
    python3 - "$STALE_DIR/cleanup/inventory-stale.json" <<'PY'
import json
import sys
path = sys.argv[1]
document = json.load(open(path))
for target in document["targets"]:
    if target["id"] == "ordered:main.stage-alpha":
        target["evidence_sha256"] = "0" * 64
json.dump(document, open(path, "w"))
PY
    apply_cleanup "$repo" \
        "$STALE_DIR/cleanup/inventory-stale.json" "$fingerprint" \
        "operator: stale evidence must be refused" \
        "$STALE_DIR/cleanup/apply-stale.log" refuse "${cleanup_targets[@]}"
    grep -Fq 'evidence for target' "$STALE_DIR/cleanup/apply-stale.log" \
        || { cat "$STALE_DIR/cleanup/apply-stale.log"; fail "the stale authorization was not refused for changed evidence"; }
    if git -C "$repo" for-each-ref --format='%(refname)' refs/exo-cleanup | grep -q .; then
        fail "the refused stale authorization wrote a backup ref"
    fi
    [[ ! -d "$repo/.exo/tl-loop/fresh-cleanup" ]] \
        || [[ -z "$(find "$repo/.exo/tl-loop/fresh-cleanup" -mindepth 1 -print -quit)" ]] \
        || fail "the refused stale authorization wrote an operation archive"
    pass FRESHCLEAN-2
}

step_b3() {
    step B3 "apply preserves actual heads and archives, then removes exactly the named targets"
    local repo="$STALE_DIR/cleanup/repo"
    [[ -f "$STALE_DIR/cleanup/inventory.json" ]] || fail "the inventory is missing; run B2 first"
    ensure_mock_forgejo "$repo"
    local fingerprint
    fingerprint="$(cat "$STALE_DIR/cleanup/fingerprint")"
    apply_cleanup "$repo" \
        "$STALE_DIR/cleanup/inventory.json" "$fingerprint" \
        "operator: retire the stale plan residue" \
        "$STALE_DIR/cleanup/apply.log" ok "${cleanup_targets[@]}"
    local line
    line="$(grep -F 'fresh cleanup completed:' "$STALE_DIR/cleanup/apply.log" | tail -1)"
    [[ -n "$line" ]] || { cat "$STALE_DIR/cleanup/apply.log"; fail "apply did not report a completed operation"; }
    local operation="${line##*: }"
    printf '%s\n' "$operation" > "$STALE_DIR/cleanup/operation"
    local seed
    seed="$(cat "$STALE_DIR/cleanup/seed.json")"
    local base alpha beta stage unrelated
    base="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["base"])' "$seed")"
    alpha="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["alpha_head"])' "$seed")"
    beta="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["beta_actual"])' "$seed")"
    stage="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["stage_head"])' "$seed")"
    unrelated="$(git -C "$repo" rev-parse feature-unrelated)"
    python3 "$HELPER" verify-cleanup --repo "$repo" --operation "$operation" \
        --base "$base" --alpha-head "$alpha" --beta-actual "$beta" \
        --stage-head "$stage" --unrelated-head "$unrelated" >/dev/null \
        || fail "post-cleanup state verification failed"
    pass FRESHCLEAN-3
}

step_b4() {
    step B4 "a repeat apply is an idempotent no-op"
    local repo="$STALE_DIR/cleanup/repo"
    [[ -f "$STALE_DIR/cleanup/operation" ]] || fail "no completed operation; run B3 first"
    ensure_mock_forgejo "$repo"
    local fingerprint operation
    fingerprint="$(cat "$STALE_DIR/cleanup/fingerprint")"
    operation="$(cat "$STALE_DIR/cleanup/operation")"
    local before after
    before="$(snapshot_cleanup_state "$repo" "$operation")"
    apply_cleanup "$repo" \
        "$STALE_DIR/cleanup/inventory.json" "$fingerprint" \
        "operator: retire the stale plan residue" \
        "$STALE_DIR/cleanup/apply-again.log" ok "${cleanup_targets[@]}"
    grep -Fq "fresh cleanup already complete: $operation" "$STALE_DIR/cleanup/apply-again.log" \
        || { cat "$STALE_DIR/cleanup/apply-again.log"; fail "the repeat apply did not report the completed operation"; }
    after="$(snapshot_cleanup_state "$repo" "$operation")"
    [[ "$before" == "$after" ]] || fail "a repeat apply changed the operation record, journal, refs, or ledger"
    pass FRESHCLEAN-4
}

step_b5() {
    step B5 "a fresh run starts from the new plan with no replay and no duplicate effects"
    local repo="$STALE_DIR/cleanup/repo"
    [[ -f "$STALE_DIR/cleanup/operation" ]] || fail "no completed operation; run B3 first"
    local operation
    operation="$(cat "$STALE_DIR/cleanup/operation")"
    printf '{"run_id":"root","plan":{"workers":[]}}\n' > "$repo/.exo/tl-loop/plan.json"
    local tail_before
    tail_before="$(python3 "$HELPER" ledger-tail --repo "$repo")"
    printf '%s\n' "$tail_before" > "$STALE_DIR/cleanup/tail-before"
    assert_no_server
    run_init "$repo" "$STALE_DIR/cleanup/recreate.log" \
        init --recreate --confirm-recreate --session "$(new_session_name cleanup)"
    [[ -n "$(find "$repo/.exo/tl-loop" -maxdepth 1 -name 'root.invalid-*' -print -quit)" ]] \
        || fail "recreate did not archive the prior root checkpoint"
    run_init "$repo" "$STALE_DIR/cleanup/start.log" \
        init --start --session "$(new_session_name cleanup)"
    python3 - "$repo" "$tail_before" <<'PY'
import json
import sys
from pathlib import Path

repo = Path(sys.argv[1])
tail_before = int(sys.argv[2])
run = json.loads((repo / ".exo/tl-loop/root/run.json").read_text())
cursor = int(run.get("events", {}).get("last_consumed_offset", -1))
assert cursor >= tail_before, (
    f"the fresh run seeded its cursor at {cursor}, before the pre-start ledger tail {tail_before}"
)
assert cursor > 0, "the fresh run did not seed its ledger cursor at the tail"
assert run.get("slices") == {}, f"the empty new plan produced slices: {list(run.get('slices', {}))}"
PY
    python3 "$HELPER" new-rows --repo "$repo" --since "$tail_before" \
        --slice-ids stage-alpha main.stage-alpha inv-stage-alpha \
        leaf-alpha main.leaf-alpha leaf-beta main.leaf-beta >/dev/null \
        || fail "the fresh run replayed a retired slice"
    local out="$STALE_DIR/cleanup/fingerprints.json"
    if [[ -n "$RETAIN" ]]; then
        mkdir -p "$RETAIN"
        out="$RETAIN/fresh-cleanup-fingerprints.json"
    fi
    python3 "$HELPER" fingerprints --repo "$repo" --operation "$operation" --out "$out" \
        || fail "could not retain the cleanup artifact fingerprints"
    say "retained cleanup fingerprints: $out"
    grep -Fq 'operation_record_sha256' "$out" || fail "the retained fingerprint file is incomplete"
    kill_owned_server
    assert_no_server
    pass FRESHCLEAN-5
}

# `cleanup inventory` and `cleanup apply` are run through the compiled binary.
inventory_probe() {
    local repo="$1"
    local inventory="$2"
    local log="$3"
    local stdout="$4"
    local status=0
    (
        cd "$repo"
        env HOME="$STALE_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup inventory --out "$inventory"
    ) > "$stdout" 2> "$log" || status=$?
    if (( status != 0 )); then
        cat "$log"
        fail "cleanup inventory failed with status $status"
    fi
}

apply_cleanup() {
    local repo="$1"
    local inventory="$2"
    local fingerprint="$3"
    local reason="$4"
    local log="$5"
    local expectation="$6"
    shift 6
    local target_args=()
    local target
    for target in "$@"; do
        target_args+=(--target "$target")
    done
    local status=0
    (
        cd "$repo"
        env HOME="$STALE_HOME" CODEX_HOME="$CODEX_HOME" \
            GIT_SSH_COMMAND="$(dirname "$repo")/git-ssh" \
            CHAINLINK_DB="$repo/.chainlink/issues.db" \
            "$EXOMONAD_BIN" cleanup apply \
            --inventory "$inventory" --inventory-fingerprint "$fingerprint" \
            --reason "$reason" "${target_args[@]}"
    ) > "$log" 2>&1 || status=$?
    if [[ "$expectation" == "refuse" ]]; then
        if (( status == 0 )); then
            cat "$log"
            fail "cleanup apply accepted an authorization it was expected to refuse"
        fi
        return 0
    fi
    if (( status != 0 )); then
        cat "$log"
        fail "cleanup apply failed with status $status"
    fi
}

snapshot_cleanup_state() {
    local repo="$1"
    local operation="$2"
    {
        sha256sum "$repo/.exo/tl-loop/fresh-cleanup/$operation/operation.json"
        sha256sum "$repo/.exo/tl-loop/fresh-cleanup/$operation/journal.jsonl"
        git -C "$repo" for-each-ref --format='%(refname) %(objectname)' "refs/exo-cleanup/$operation"
        find "$repo/.exo/ledger/segments" -maxdepth 1 -name '*.jsonl' -print0 \
            | sort -z | xargs -0 sha256sum
        sha256sum "$repo/.exo/tl-loop/invocation-recovery/stage-alpha-inv-stage-alpha.json"
    } | sort
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
if want_step 1; then step_1; fi
if want_step 2; then step_2; fi
if want_step 3; then step_3; fi
if want_step 4; then step_4; fi
if want_step 5; then step_5; fi
if want_step 6; then step_6; fi
if want_step B1; then step_b1; fi
if want_step B2; then step_b2; fi
if want_step B3; then step_b3; fi
if want_step B4; then step_b4; fi
if want_step B5; then step_b5; fi

# Teardown of helper processes happens in the trap; verify the isolated server
# is gone before declaring the run successful.
assert_no_server
printf 'STALEINV-ALL PASS\nFRESHCLEAN-ALL PASS\n'
