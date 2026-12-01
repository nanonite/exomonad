# Init, sessions, and recovery details

Moved verbatim from the root `CLAUDE.md`.

A tmux pane's environment is fixed when tmux spawns the pane's process, so a value
written with `set-environment` after `new-session` returns reaches only the windows
created afterwards. `init` therefore hands `CODEX_HOME` to `new-session` itself as
`-e CODEX_HOME=<path>`, which makes the window it renames to `Server` — and so
every agent `exomonad serve` spawns — resolve the run's Codex home even when a tmux
server started by another process already exists. It then reads that pane's own
process ID and the tmux server's process ID through the same selected socket, waits
for the pane executable to differ from the server executable, then polls
`/proc/<pane-pid>/environ` until it exposes the exported `CODEX_HOME` on three
consecutive reads. The executable link can update before procfs settles on the new
environment, so one matching read at the exec boundary is not enough. A bounded timeout
fails startup with the last observed environment and process details. `tmux show-environment`
is not a substitute for that check: the session and window environments both follow
later writes.

The three init modes are explicit and recorded in `.exo/tl-loop/session-mode.json`
and the run checkpoint. In this surface-only phase, omitting a mode retains the
--continue is the safe default. Supplying more than one mode is rejected.
--start refuses a non-terminal existing run, while --recreate requires an
explicit destruction-plan confirmation. tl_loop status reports the recorded
mode alongside the durable state.

**The shared ledger is a record, not fresh-run input.** `.exo/ledger/segments`
and `.exo/run_id` are workspace-wide and append-only. `--start` and `--recreate`
do not delete or rewrite either. A fresh checkpoint seeds its durable
`events.last_consumed_offset` at the current ledger tail, so events written by
an earlier plan are history and are never replayed as input. This holds for
nested and sub-TL runs too: their owner coordinates are added to the same fresh
checkpoint rather than replacing it. `--continue` is the only mode that replays
unconsumed events, beginning at the checkpoint's persisted cursor. Replay is
also scoped to the current plan: an event naming a slice or leaf that the
accepted plan manifest does not declare is acknowledged as history and cannot
open a human gate, while an event for a declared slice (such as
`agent.task_blocked`) still follows the normal recovery or park path.
`--start` leaves every ledger segment byte-identical.

**Retiring a run with an operator-skipped stage.** `exomonad init --recreate
--confirm-recreate` is the supported way to replace a run whose plan is finished
because a stage was operator-skipped (including a `--dependency-policy block`
hold that leaves the run in `tl_running`). Use `--recreate-dry-run` first to
inspect exactly what will be removed. Branch cleanup derives its decisions from
the durable run checkpoints under `.exo/tl-loop/<run-scope>/run.json`, not from
an invocation file alone:

- An invocation record that still reads `running` for a slice whose durable
  status is `skipped` is stale by construction: the controller never launches a
  skipped stage again, so recreate does not treat it as live.
- A leaf whose durable slice status is `merged` is accounted for by that
  checkpoint and the retained base ref. Its missing
  `.exo/agents/<agent>/identity.json` cannot orphan unpublished work, so it does
  not block cleanup.
- An ordered controller invocation that still reads `running` is reclassified
  only by an audited stale-invocation recovery. All three independent proofs
  must hold: the project's tmux server is positively absent (a missing socket or
  refused connection, never an inaccessible or permission-denied socket), the
  invocation's recorded process is proven gone or proven to be a different
  process (PID plus `/proc` start time scoped by boot id, so PID reuse and a
  reboot are distinguished), and no independent worker or pane observation
  shows it live. The historical `invocation.json` is never rewritten: one
  immutable record is appended under
  `.exo/tl-loop/invocation-recovery/<agent>-<invocation>.json` with the actor,
  the evidence, and the before/after invocation-byte hashes. Repeating the
  recovery keeps the first record, and a concurrent recreate cannot append a
  second one.

An old invocation record with no recorded PID/start time is unprovable, never
dead, and keeps its gate unless one structural fact proves no live controller
holds the run: the shipped controller holds
`.exo/tl-loop/controller-lifecycle.lock` for its whole run, so a lock that
exists, records a prior owner, and is exclusively acquirable right now is
positive proof. The collector also records tmux absence, the server-socket
state, and a `/proc` scan for project controller processes in an immutable
`.exo/tl-loop/invocation-evidence/<agent>-<invocation>.json` record. A scan
that finds nothing is evidence, not proof. Without the structural lock proof the
invocation stays gated and the message names what evidence is missing and how to
supply it. Recreate still refuses when:

- an invocation for a slice that is not durably `skipped` is live or cannot be
  proven stale (including an inaccessible tmux socket or an unreadable
  `/proc`), and the gate names exactly what was unprovable;
- a server or controller is still live and cannot be stopped;
- an ordered branch has unverified or non-zero unique commits, a dirty
  worktree, a mismatched identity, or ownership it cannot prove;
- a leaf branch has a dirty or unverifiable worktree, a head that no longer
  matches the recorded publication, or a missing identity when its durable
  slice is not `merged`;
- PRs are protected and `--force-recreate` was not supplied;
- pending human gates exist and `--allow-pending-gate` was not supplied.

`--recreate-dry-run` builds the same plan and therefore reports the same
remove/preserve decision, including the stale-invocation reason, for each
branch. A dry run never appends a recovery record; the destructive path appends
it only after every other gate has passed.

**Audited fresh-plan cleanup of obsolete branch evidence.** When `--recreate`
still refuses because a branch carries stale evidence — a leaf whose
`.exo/agents/<agent>/identity.json` is missing, a closed or merged PR whose
recorded head differs from the actual branch head, or a positive-stage
invocation that still reads `running` — use the supported two-phase cleanup.
It is narrower than `--force-recreate`: it names exact targets and never
fabricates ownership.

```bash
# Read-only: writes nothing except the optional --out file.
exomonad cleanup inventory --out .exo/tl-loop/fresh-cleanup-inventory.json

# Explicit compare-and-set authorization of exact target ids.
exomonad cleanup apply \
  --inventory .exo/tl-loop/fresh-cleanup-inventory.json \
  --inventory-fingerprint <fingerprint> \
  --target leaf:main.leaf \
  --reason "operator: retire the #811 residue"

# Separate opt-in for deleting the named targets' verified remote refs.
exomonad cleanup apply ... --delete-remote --target remote:main.leaf
```

The inventory derives its candidate list and gates from the same
`build_recreate_plan` observation code recreate uses. It records every actual
worktree, local branch ref and head, remote branch head, recorded run-checkpoint
status, publication/PR record with recorded and actual head, the #1608
invocation classification, and identity presence. Each candidate has a stable id
(`ordered:<branch>`, `leaf:<branch>`, `worktree:<path>`, `branch:<ref>`,
`remote:<branch>`, `retired:<branch>`), its blocking reasons, and an evidence
hash; the whole inventory has one fingerprint. A branch that survives only on
the remote is a `remote:<branch>` target whose actual head is the remote head.
A branch a completed operation already retired is a `retired:<branch>` target
that names its operation instead of looking like fresh residue. Worktrees and
branches that no recorded run or publication owns are listed but never
cleanable.

`apply` re-inventories under the init lifecycle lock. It refuses, changing
nothing, when the inventory fingerprint or any named target's evidence hash
(including the exact remote head) changed, when a target is unknown, or when
any target is not cleanable. It never acts on an unnamed target. For each named
target it copies the invocation, identity, publication, and PR observation
records into an immutable operation directory under
`.exo/tl-loop/fresh-cleanup/<operation>/`, writes
`refs/exo-cleanup/<operation>/<branch>` at the actual head so unique commits
remain recoverable, journals before/after hashes, and only then removes the
worktree and local branch ref. A remote-only head is fetched first and both the
fetched head and the local object are verified before the backup ref is
written; a failed or changed fetch refuses. It never rewrites an invocation or
identity record, or creates an identity.

The default PRESERVE-REMOTE mode never deletes a remote branch and records the
exact remote head in the operation. DELETE-REMOTE requires both the separate
`--delete-remote` opt-in and the exact target ids; it deletes only a remote ref
whose current head still equals the authorized head, using a
`--force-with-lease` compare-and-set, so a head that moved refuses. A completed
operation retires the exact branch through its journal while the backup ref
still proves the preserved head and the operation archive directory still
exists. PRESERVE-REMOTE is honored even though the remote still exists, but only
while that remote still points at the head the operation recorded; a moved
remote head un-retires the branch and gates. DELETE-REMOTE is honored only when
the remote ref is proven absent. An operation record written before #1611 has
no separate remote-head field; its preserved head is treated as the recorded
remote head, so the retained remote retires the branch only while it equals that
exact head. Any missing proof falls back to the normal
gates. Whether an explicit authorization may override a gate is decided by a
closed gate kind (missing identity, head drift, publication evidence, live
invocation, worktree shape, dirty, or unclassified), never by the
human-readable gate text, which is display and audit evidence only. An
unclassified gate is never overridable.

A legacy ordered invocation with no recorded process identity is evidence-only.
The collector records the tmux absence, server-socket state, a `/proc` scan for
project controller processes, and the shipped controller's
`.exo/tl-loop/controller-lifecycle.lock` state under
`.exo/tl-loop/invocation-evidence/<agent>-<invocation>.json` using the same
immutable hard-link discipline as the #1608 recovery record. Only an
exclusively acquirable, previously-owned controller lifecycle lock is
structural proof that no live controller holds the run; finding no process by a
plain scan is not proof. Without that proof the invocation stays gated and the
message names the missing evidence and how to supply it. A destructive attempt
records the evidence even when it refuses; a dry run writes nothing.

The command still refuses a live or unprovable invocation (only the #1608
positive proof, or #1611's structural controller-lock proof, makes it stale), a
live or unknown worker/pane, a live project server socket, a dirty worktree, an
open PR, a protected PR, an inaccessible Forgejo/PR lookup for a target that
needs PR state, and `main`/the default branch. A closed or merged
PR with a drifted head is accepted only when the exact target is authorized;
the operation record then carries both the recorded and actual heads and the
backup ref preserves the actual head. A missing identity is accepted only when
the exact target is named, and the operation record states `no durable identity`.
Rerunning the same authorization resumes an interrupted operation without
double-archiving or double-removing; a different authorization against a
half-done operation refuses, and the lifecycle lock excludes concurrent apply.
The compiled disposable actual-init acceptance is `just e2e-remote-retirement`
(`REMOTERETIRE-1..7`): the production-shaped post-cleanup state, PRESERVE-REMOTE
to one fresh plan with no replay, separately authorized DELETE-REMOTE, negatives,
crash resume/concurrency, and the legacy no-PID gate.

Recreate archives (`root.invalid-*`) and operator repair snapshots under
`.exo/tl-loop/repair-backups/<snapshot>/` are diagnostic evidence. The
worktree-claim scan ignores both trees, so a copied checkpoint that still reads
`tl_running` does not block a new run; an active sibling or nested run claiming
the same worktree still fails closed. `repair-backups` is reserved and cannot be
used as a run id.

When continuing, ExoMonad compares .exo/tl-loop/plan.json byte-for-byte with
the immutable .exo/tl-loop/plan.snapshot recorded at session creation. Plan
drift is rejected before orchestration resumes. Existing agent directories are
classified from their invocation record and verified publication ownership;
the decision is recorded in each directory's continuation.json. A preserved
invocation keeps its original ID verbatim, while an invocation classified for
recreation carries an explicit reason for the later spawn path.

A completed workspace-shutdown handoff is scoped by the root run and by an
already-ended controller lifetime, not by the tmux session name. `init
--continue` therefore adopts the same run's completed handoff even under a
`--session` override; both the recorded and adopting session names are retained
as archive evidence. The handoff is validated before the controller is
released on both startup paths, so an incomplete, unsafe, foreign, conflicting,
or still-live handoff fails before ownership is committed. The handoff epoch
must not be the epoch being started, a pending target epoch, or the epoch of a
committed controller whose pane is still live; it is not required to equal the
latest epoch marker, because a later failed `init --continue` may have advanced
the marker while the handoff still names the earlier stopped lifetime. Archival
happens only after the controller startup commits, and a remaining archive
failure leaves the pending target and startup fence intact so the next
`init --continue` resumes the exact controller pane and archives once.

**Init lifecycle lock.** `.exo/tl-loop/init-reconcile.lock` serializes
concurrent `exomonad init` invocations for one project, so two of them cannot
race between inspecting session health and creating repair windows. The lock is
a published metadata file (`pid`, `created_at`, `ttl_seconds`), not an open file
descriptor: no child inherits it, and the recorded PID is the process that must
stop for the lock to go away. Acquisition reclaims a stale lock only when its
mtime is older than the TTL or its recorded owner PID is dead, and otherwise
waits.

The TTL and the contention wait are separate values. `init` records a one-hour
stale TTL and also asks for a one-hour wait, so a live concurrent init is
awaited instead of failing after an unrelated fixed bound. A timeout reports
the wait it used and names the holder (`held by live pid <pid> since
<timestamp>`), and the recorded PID is the first place to look when an
interrupted run seems to hold the lock: kill the whole init process group, not
just a wrapper shell in front of it. The `acquire`/`acquire_within` split in
`claude-teams-bridge::file_lock` keeps callers that only need the default
bounded wait from mistaking the TTL for that wait.

Optional local Forgejo CI stack:
```bash
cd forgejo
docker compose up -d
```

**Project setup:**
```bash
exomonad new                     # Bootstrap new project (.exo/config.toml, WASM, rules)
```

**Server management:**
```bash
exomonad reload                  # Clear WASM plugin cache (next call loads fresh from disk)
exomonad shutdown                # Gracefully shut down the running server
```

**Log and evidence management:**
```bash
exomonad logs import --source <path> [--source <path>] [--format auto|jsonl|json|sqlite|text] [--dry-run] [--rebuild] [--include-quarantined]
                                 # Normalize log sources into .exo/analysis/atlas.db. Explicit,
                                 # idempotent, and read-only with respect to the source files.
                                 # Sources under .exo/worktrees-residue/ are forensic evidence about a
                                 # worktree that no longer exists and are excluded unless
                                 # --include-quarantined is passed; the count is reported as
                                 # excluded_quarantined_sources.
exomonad logs drop-segments --older-than-seconds 2592000 [--dry-run]
                                 # Whole-segment retention on closed ledger segments
exomonad logs export --mode aggregate --output .exo/analysis/export
                                 # L4 compile — the only shareable output
exomonad logs measure --output .exo/analysis/measurement [--require-ready]
                                 # Local detectors, incidents, adjudication, measurement gate
```
See [docs/guides/migrating-to-the-tl-loop.md](docs/guides/migrating-to-the-tl-loop.md)
for using `logs import` to bring an older project's history into the same
Failure Atlas view.
