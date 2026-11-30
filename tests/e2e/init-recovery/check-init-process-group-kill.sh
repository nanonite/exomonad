#!/usr/bin/env bash
# Deterministic regression check for Chainlink #1607.
#
# `run_init_at_boundary` starts `exomonad init --continue` inside a subshell so
# it can change directory and apply the harness environment. Because that
# subshell is not `exec`-ed into `init`, `$!` names the wrapper bash and the real
# init is its child. A wrapper-only kill therefore leaves the actual init alive,
# still holding `.exo/tl-loop/init-reconcile.lock`, and the post-restart
# `init --continue` fails to acquire it.
#
# This script demonstrates both halves:
#   1. the old idiom (wrapper-only kill) provably leaves the lock holder alive;
#   2. the fixed idiom (`set -m` + kill the whole process group) stops it.
#
# It runs no ExoMonad binary and touches no project state.
set -euo pipefail

tmp="$(mktemp -d "${TMPDIR:-/tmp}/exo-init-pgroup.XXXXXX")"
old_holder=""
new_holder=""
cleanup() {
    [[ -n "$old_holder" ]] && kill -9 "$old_holder" 2>/dev/null || true
    [[ -n "$new_holder" ]] && kill -9 "$new_holder" 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT

worker="$tmp/holder.sh"
cat > "$worker" <<'WORKER'
#!/usr/bin/env bash
set -euo pipefail
# Stands in for `exomonad init`: record the process that owns the lock, then
# keep running the way a live init keeps reconciling.
printf '{"pid":%d}\n' "$$" > "$1"
exec sleep 300
WORKER
chmod +x "$worker"

recorded_pid() {
    python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["pid"])' "$1"
}

pid_alive() { kill -0 "$1" 2>/dev/null; }

# Same shape as the harness: the launch helper is a shell function, so bash
# cannot `exec` the subshell into the real process and `$!` is the wrapper.
run_holder() {
    env FAKE_INIT=1 bash "$@"
}

wait_for_lock() {
    local lock="$1"
    for _ in $(seq 1 250); do
        [[ -f "$lock" ]] && return 0
        sleep 0.02
    done
    return 1
}

# --- Old idiom: no process-group isolation -------------------------------
mkdir -p "$tmp/old"
(
    cd "$tmp/old"
    run_holder "$worker" "$tmp/old/init-reconcile.lock"
) &
old_wrapper=$!
wait_for_lock "$tmp/old/init-reconcile.lock" \
    || { echo "FAIL: old-idiom holder never published the lock" >&2; exit 1; }
old_holder="$(recorded_pid "$tmp/old/init-reconcile.lock")"
if [[ "$old_holder" == "$old_wrapper" ]]; then
    echo "FAIL: the old idiom exec'd into the holder; it no longer models the harness wrapper" >&2
    exit 1
fi
# The boundary did exactly this: kill the background job's $!.
kill -9 "$old_wrapper" 2>/dev/null || true
wait "$old_wrapper" 2>/dev/null || true
if ! pid_alive "$old_holder"; then
    echo "FAIL: a wrapper-only kill stopped the holder; cannot reproduce the harness shape" >&2
    exit 1
fi
echo "OLD-IDIOM: wrapper-only kill left lock holder pid $old_holder alive"
kill -9 "$old_holder" 2>/dev/null || true
for _ in $(seq 1 250); do pid_alive "$old_holder" || break; sleep 0.02; done
if pid_alive "$old_holder"; then
    echo "FAIL: could not clean up the old-idiom holder pid $old_holder" >&2
    exit 1
fi
old_holder=""

# --- Fixed idiom: job control + process-group kill -----------------------
mkdir -p "$tmp/new"
set -m
(
    cd "$tmp"
    run_holder "$worker" "$tmp/new/init-reconcile.lock"
) &
new_wrapper=$!
set +m
wait_for_lock "$tmp/new/init-reconcile.lock" \
    || { echo "FAIL: new-idiom holder never published the lock" >&2; exit 1; }
new_holder="$(recorded_pid "$tmp/new/init-reconcile.lock")"
new_pgid="$(ps -o pgid= -p "$new_wrapper" | tr -d ' ')"
if [[ "$new_pgid" != "$new_wrapper" ]]; then
    echo "FAIL: job control did not give the launch its own process group (pgid=$new_pgid)" >&2
    exit 1
fi
kill -9 -- "-$new_wrapper" 2>/dev/null || true
wait "$new_wrapper" 2>/dev/null || true
for _ in $(seq 1 250); do pid_alive "$new_holder" || break; sleep 0.02; done
if pid_alive "$new_holder"; then
    echo "FAIL: group kill left lock holder pid $new_holder alive" >&2
    exit 1
fi
echo "GROUP-KILL: holder pid $new_holder stopped with its init process group"
new_holder=""
echo "INIT-PGROUP-OK"
