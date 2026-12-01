#!/usr/bin/env bash
# Mutation-check the #1611 acceptance. Each mutation must make a specific
# acceptance step fail. Sources are restored byte-for-byte afterwards.
#
# Usage: remote-retirement-mutations.sh <repo-root> <evidence-dir>
set -uo pipefail

ROOT="${1:?repository root required}"
EVIDENCE="${2:?evidence directory required}"
mkdir -p "$EVIDENCE"
cd "$ROOT"

FILES=(
    rust/exomonad/src/init.rs
    rust/exomonad/src/init/fresh_cleanup.rs
    rust/exomonad/src/stale_invocation.rs
)
BACKUP="$(mktemp -d "${TMPDIR:-/tmp}/rr-mutation-backup.XXXXXX")"
restore() {
    local file
    for file in "${FILES[@]}"; do
        mkdir -p "$BACKUP/$(dirname "$file")"
        [[ -f "$BACKUP/$file" ]] && cp "$BACKUP/$file" "$file"
    done
}
trap 'restore; rm -rf "$BACKUP"' EXIT INT TERM

declare -A BASE
for file in "${FILES[@]}"; do
    mkdir -p "$BACKUP/$(dirname "$file")"
    cp "$file" "$BACKUP/$file"
    BASE[$file]="$(sha256sum "$file" | cut -d' ' -f1)"
done

run_step_expect_failure() {
    local name="$1"
    local step="$2"
    local log="$EVIDENCE/mutation-$name.log"
    local status=0
    E2E_REMOTE_RETIREMENT_ONLY=1 \
        E2E_REMOTE_RETIREMENT_STEP="$step" \
        E2E_REMOTE_RETIREMENT_RETAIN="$EVIDENCE/retained-mutation-$name" \
        ./tests/e2e/init-recovery/run.sh > "$log" 2>&1 || status=$?
    if (( status == 0 )); then
        printf 'MUTATION %s WAS NOT CAUGHT (step %s passed)\n' "$name" "$step" >&2
        return 1
    fi
    printf 'mutation %s caught by step %s\n' "$name" "$step"
    return 0
}

restore_and_verify() {
    local file
    for file in "${FILES[@]}"; do
        cp "$BACKUP/$file" "$file"
    done
    for file in "${FILES[@]}"; do
        local now
        now="$(sha256sum "$file" | cut -d' ' -f1)"
        [[ "$now" == "${BASE[$file]}" ]] \
            || { printf 'RESTORE FAILED for %s\n' "$file" >&2; exit 1; }
    done
}

# (i) Honor a retirement without comparing the retained remote head.
python3 - <<'PY'
from pathlib import Path
path = Path("rust/exomonad/src/init/fresh_cleanup.rs")
text = path.read_text()
old = """            Ok(Some(remote_head))
                if retirement.remote_head.as_deref() == Some(remote_head.as_str()) =>
            {
                Ok(Some(retirement))
            }
            Ok(Some(_)) => Ok(None),"""
new = """            Ok(Some(_)) => Ok(Some(retirement)),
            Ok(None) => Ok(None),"""
assert old in text, "mutation (i) anchor missing"
path.write_text(text.replace(old, new))
PY
run_step_expect_failure "honor-retirement-without-remote-head" 3 || exit 1
restore_and_verify

# (ii) Delete the remote without the separate opt-in.
python3 - <<'PY'
from pathlib import Path
path = Path("rust/exomonad/src/init/fresh_cleanup.rs")
text = path.read_text()
old = "if snapshot.authorization.remote_mode == RemoteMode::DeleteRemote {"
new = "if true {"
assert old in text, "mutation (ii) anchor missing"
path.write_text(text.replace(old, new, 1))
PY
run_step_expect_failure "delete-remote-without-opt-in" 4 || exit 1
restore_and_verify

# (iii) Treat a no-PID invocation as dead.
python3 - <<'PY'
from pathlib import Path
path = Path("rust/exomonad/src/stale_invocation.rs")
text = path.read_text()
old = "    if missing.is_empty() {\n        return Ok(InvocationLiveness::LegacyStale { evidence });"
new = "    if true {\n        return Ok(InvocationLiveness::LegacyStale { evidence });"
assert old in text, "mutation (iii) anchor missing"
path.write_text(text.replace(old, new, 1))
PY
run_step_expect_failure "treat-no-pid-invocation-as-dead" 5 || exit 1
restore_and_verify

# (iv) Skip the remote-only backup-ref object verification.
python3 - <<'PY'
from pathlib import Path
path = Path("rust/exomonad/src/init/fresh_cleanup.rs")
text = path.read_text()
old = """                if !git_object_exists(project_dir, actual) {
                    bail!(
                        "remote head {actual} for {remote}/{branch} is not present locally after fetch; refusing to write an unverifiable backup ref"
                    );
                }
"""
assert old in text, "mutation (iv) first anchor missing"
text = text.replace(old, "", 1)
old2 = """        if !git_object_exists(project_dir, actual) {
            bail!(
                "cleanup backup ref {reference} names {actual}, but that object is not present; refusing"
            );
        }
"""
assert old2 in text, "mutation (iv) second anchor missing"
text = text.replace(old2, "", 1)
path.write_text(text)
PY
run_step_expect_failure "skip-remote-only-backup-verification" 5 || exit 1
restore_and_verify

printf 'ALL MUTATIONS CAUGHT\n'
