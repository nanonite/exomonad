# E2E acceptance modes and test pattern details

Moved verbatim from the root `CLAUDE.md`.

`just e2e-role-config` runs `tests/e2e/init-recovery/run.sh` with
`E2E_ROLE_CONFIG_ONLY=1`. That mode reuses the same Phase 0 build, fresh WASM,
isolated Codex home and run-scoped tmux server as the composed acceptance, then
runs only `tests/e2e/init-recovery/role-config-acceptance.sh`: a standalone
`exomonad serve` loaded from project configuration, an `init` repeating the
same harness/model/effort values, repeat-init duplicate checks, genuine
model/effort/harness overrides that must hold before dispatch, and a
no-identity (old-binary) server that must hold with
`role_configuration_unavailable`. It prints `ROLECONFIG-1..5` and
`ROLECONFIG-ALL PASS`. The R1 regression is
`tests/e2e/init-recovery/check_role_config_preflight.py` plus the
`init::tests::*preflight*` unit tests; the recorded red-on-old-code logs live in
the run's evidence directory.

`just e2e-stored-proof` runs `tests/e2e/init-recovery/run.sh` with
`E2E_STORED_PROOF_ONLY=1`. It reuses the same Phase 0 build, fresh explicitly
selected WASM, isolated Codex home and run-scoped tmux server, then runs
`tests/e2e/init-recovery/stored-proof-acceptance.sh`: the retained
`sha256:v1:` terminal-owner authorization, the rejected prelaunch configuration
action, the approved #814 recovery gate and the historical f446/f285 receipts
are seeded against a real standalone `serve`, and `init --continue` with
identical explicit flags must derive one linked `sha256:v2:` authorization and
launch exactly one generation-3 OpenCode DeepSeek/high successor. Repeat init
before and after a supported server restart adds no duplicate launch, and
`check-stored-proof-negatives.py` runs the shipped controller archive against
every negative (forged/malformed digest, wrong owner/scope/manifest/predecessor,
unaccepted identity, unknown prior effect, live worker, independent gate
rejection, genuine model/effort change). It also re-runs the role-configuration
acceptance and prints `STOREDPROOF-1..6` then `STOREDPROOF-ALL PASS`.

`just e2e-stored-proof-literal` runs the same Phase 0 build with
`E2E_STORED_PROOF_ONLY=1 E2E_STORED_PROOF_LITERAL=1`, then runs
`tests/e2e/init-recovery/stored-proof-literal-acceptance.sh`. Instead of
regenerating a v1 proof under a scratch policy, it copies the ACTUAL retained
controlled-plan backup read-only and installs the retained historical
`harness_policy.toml`, `harness_capability.toml` and child manifest
(`4be5ddad...`). The shipped controller must reproduce the literal v1 digest
`a8b9524b...` under that context before continuation, then link exactly one
generation-3 OpenCode DeepSeek/high successor to `f285`, preserve every
historical byte, and add no duplicate after repeat init or a server-only
restart. It prints `LITERAL-1..5` then `LITERAL-ALL PASS`. The digest excludes
the assignment coordinates (ledger sequence, dispatch intent id, terminal
invocation digest, worktree fingerprint), so those alone are rebound to the
disposable ledger and worktree; the retained values name a read-only operator
filesystem. Set `E2E_STORED_PROOF_RETAINED` to point at another backup copy.

`just e2e-dispatch-collision` runs the same Phase 0 build, fresh explicit WASM,
isolated Codex home, run-scoped tmux server and standalone `serve` as the
stored-proof modes. It seeds the production-shaped history the literal fixture
used to omit (both old `tl.dispatch_intended`/`tl.spawn_requested` rows, the
exact rejected prelaunch journal, the literal `a8b9524b...` proof and the
approved gate), replays the old v1 request through the production host path so
the exact prelaunch refusal is durable, then proves the reauthorized v2 retry
selects one declaration, launches one real generation-3 OpenCode DeepSeek/high
successor, adds no duplicate across repeat init, server restart, adoption and
concurrent requests, holds every host negative control, and leaves historical
bytes unchanged. Before that retry it pauses the real compiled server after
authorization persistence, after request persistence, after launch and after
durable adoption, kills the controller and host at that exact window, then
restarts and re-runs compiled `init --continue` at each boundary. Each marker is
checked for its exact boundary, dispatch scope, paused-host pid and live
`exomonad serve` command; the adoption window also requires the durable
`.exo/agents/<owner>/adoption.json` receipt, exactly one launch row older than
the marker, and a controller journal action still `intended` with no result. See
the interruption table in
`docs/guides/changing-routes-mid-run.md`. Set
`E2E_DISPATCH_RETAIN_ARTIFACTS` to retain, per boundary, and independently
rehash the exact binary, WASM guests and controller archive consumed by the
passing run. It
prints `DISPATCH-1..6` then `DISPATCH-ALL PASS`. `just
e2e-dispatch-interruptions` (`E2E_DISPATCH_INTERRUPT_ONLY=1`) runs the four
interruption boundaries in separate fixtures and prints
`DISPATCH-INTERRUPT-<boundary> PASS` then `DISPATCH-INTERRUPT-ALL PASS`. The
resolver and its backward-compatibility contract are described in
`docs/guides/changing-routes-mid-run.md`; the Docker-free syntax/compile checks
are part of `just check-e2e-init-recovery`.

`just e2e-stale-cleanup` closes the compiled-acceptance gap left by #1608 and
#1609 and runs `tests/e2e/init-recovery/run.sh` with
`E2E_STALE_CLEANUP_ONLY=1`. It reuses the Phase 0 build, fresh WASM, isolated
HOME/Codex home and a run-scoped `TMUX_TMPDIR` whose isolated server is checked
before and after the run. Mode A drives the real compiled
`exomonad init --recreate --confirm-recreate` in a disposable repository with
NO tmux server: a recorded-running ordered invocation whose recorded process
identity is a genuinely dead PID is recovered, exactly one immutable
`.exo/tl-loop/invocation-recovery/<agent>-<invocation>.json` is written, and
the historical `invocation.json` bytes hash (before/after in the audit record)
are unchanged. A live recorded PID, an old record with no process identity, and
a present tmux server each refuse and remove nothing; a reused PID with
different start ticks is a different process and recovers;
`--recreate-dry-run` reports the same decision without writing a record, and a
repeat destructive run records once. Mode B builds the three #1609 stale
classes with generic names (a leaf with no durable identity, a closed PR whose
recorded head differs from the actual branch head, and a positive-stage
invocation recorded running with a dead process and tmux absent), proves plain
recreate refuses, runs `exomonad cleanup inventory` and `exomonad cleanup
apply` with exact targets, fingerprint and reason, and verifies backup refs at
the actual heads, archived original bytes, removed worktrees/local branches,
untouched main and unrelated dirty worktree, a stale authorization refusal, and
an idempotent repeat apply. It then runs `init --recreate --confirm-recreate`
and `init --start` from current main: the fresh run checkpoint is created from
the new plan, its ledger cursor is seeded at the tail, and no row, dispatch, or
effect for a retired slice is replayed or duplicated. It prints
`STALEINV-1..6`, `STALEINV-ALL PASS`, `FRESHCLEAN-1..5`, and
`FRESHCLEAN-ALL PASS`, and retains artifact fingerprints (operation record,
journal, backup-ref shas, ledger segments) under
`E2E_STALE_CLEANUP_RETAIN` when set.

`just e2e-remote-retirement` (`E2E_REMOTE_RETIREMENT_ONLY=1`) closes the gap
left by #1608/#1609/#1610 after a successful cleanup, when recreate still saw
retained remote refs and a legacy no-PID controller. It reuses the Phase 0
build, fresh WASM, isolated HOME/Codex home and a run-scoped `TMUX_TMPDIR` with
no server. The production-shaped fixture has a remote-only leaf, an
already-cleaned leaf whose closed PR records a drifted head, a merged
architecture PR whose remote is retained, and a legacy positive-stage
invocation with no process identity. Step 1 runs the ded35037 build against the
same fixture and records its gated plan and destructive refusal; when that
build is absent it verifies the checked-in captured refusal at
`tests/e2e/init-recovery/fixtures/remote-retirement-old-code-refusal.log` and
prints the skip, never silently. Inventory lists the
remote-only target as cleanable with its backup-ref plan and recognizes the
prior retirements. PRESERVE-REMOTE cleanup fetches and verifies the actual
remote head into `refs/exo-cleanup/<operation>/<branch>`, leaves every remote
untouched, and lets `--recreate`/`--start` reach exactly one fresh plan with no
replay and no duplicate effect even after a restarted init; moving a retained
remote head un-retires the branch and gates again. DELETE-REMOTE is a separate
fixture: the default apply deletes nothing, the `--delete-remote` opt-in deletes
only the exact verified refs under a lease, and a head that moved refuses.
Negatives cover a missing target, changed head, unreachable forge, conflicting
half-done operation, dirty unowned worktree, protected `main`, a held controller
lock (no process is stopped), an unknown no-PID invocation (stays gated, names
the missing evidence, and publishes the evidence record), a partial crash
resume, a byte-identical repeat, concurrent apply, and an unverifiable
remote-only backup object. It prints `REMOTERETIRE-1..7` then
`REMOTERETIRE-ALL PASS` and retains operation, journal, backup-ref and remote
head fingerprints under `E2E_REMOTE_RETIREMENT_RETAIN`.
`tests/e2e/init-recovery/remote-retirement-mutations.sh` mutation-checks the
acceptance: honoring a retirement without the remote-head comparison, deleting
without the opt-in, treating a no-PID invocation as dead, and skipping the
remote-only backup verification each make a named step fail, and the source is
restored byte-for-byte.

`just e2e-recreated-leaf-recovery` is non-interactive like
`just e2e-tl-loop-active`: it builds the binary and WASM from this worktree,
brings up its own disposable Forgejo, and prints one PASS/FAIL line per T-item.
It owns everything it creates and fails if anything outlives the run — see
§ Real-server integration tests below.

`just e2e-blocked-resume-host` runs `tests/e2e/blocked-resume-host/` against the
compiled `exomonad serve`, a run-scoped tmux server and the production
controller journal/reconciler. It holds a real host handler past the old 10s
client deadline and proves the controller adopts exactly one launch from the
ledger by `dispatch_intent_id`; SIGKILLs the host before the worker window
exists and after the window/routing record exists but before `agent.spawned`;
drives the before-window recovery with a real `exomonad init --continue`; keeps
a long-running reconciliation tick that holds on absent evidence and adopts on
a later tick; proves a host that records only a terminal `agent.spawn_failed`
is held rather than relaunched; and replays a generic held ordered stage through
the skip path. That last case produces the held `unknown` entry with the
compiled host, answers the real `-skip` gate through the shipped `tl_loop gate`
CLI with a reason and dependency policy, and asserts one linked
`operator_skipped` record, a `SKIPPED` stage, a released next stage, no launch
row, no owner window, byte-identical original journal/ledger/checkpoint/
snapshot content apart from the appended record, and a repeated
`exomonad init --continue` that adds nothing. The skipped stage's linked
Chainlink issue is left open for a fresh plan. The case is
`skip-held-stage`. A missing binary, WASM, or tmux
is an explicit SKIP with its reason.

`just e2e-tl-loop-active` is intentionally non-interactive: it uses a bounded
Python controller, a bare scratch remote, deterministic effect/review stubs,
and the exact default TL-window command without creating an ExoMonad session.

`just test` builds the WASM plugins before running the full Rust workspace test
set, so the WASM integration target has its plugin available. New Rust test
targets must be reachable from `just test`. `just rust-test` is the fast
library-only Rust loop. `just rust-test-all` runs the full Rust workspace test
set, including native integration targets. New Rust tests must also remain
reachable from `just rust-test-all`. `just test` also runs
`just tl-loop-typecheck`, which applies the strict mypy configuration in
`tl_loop/pyproject.toml` through `scripts/check_typecheck_ratchet.py`. Its
checked-in `tl_loop/typecheck-baseline.json` records per-file, per-error-code
counts and the mypy version that produced them, and may only shrink; run
`tl_loop/.venv/bin/python scripts/check_typecheck_ratchet.py --update` after
fixing errors, and pass `--allow-increase` only when deliberately accepting new
type debt. CI runs the same recipe in the `typecheck` job of
`.forgejo/workflows/ci.yml`: it creates a throwaway virtualenv and installs the
`dev` extra's tools directly (`pytest`, the pinned `mypy`, and `ruff`) instead
of installing the `tl-loop` package, whose wheel has no runtime dependencies
and is never imported by the job. `EXOMONAD_PY` points at that virtualenv's
python. `just e2e-typecheck-ci` runs the real job, extracted from the real
workflow, against a disposable Forgejo (see § Real-server integration tests).
Run the tmux first-window environment integration tests with
`just tmux-session-environment-test [inside_nix] [tmpdir]`; the default is
`true /tmp`. Pass `false` to use the host Rust toolchain and tmux binary.
