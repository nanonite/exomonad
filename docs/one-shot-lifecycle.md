# Cross-provider one-shot lifecycle

ExoMonad keeps one workflow owner per Chainlink issue: one agent identity, one
worktree, one branch, and one PR. An invocation is process-attempt metadata
inside that owner. `resume_pr` replaces the invocation record in the same
worktree and PR; it does not create a stacked PR or a second owner.

## Provider contract

| Provider | Assignment boundary | Live guidance | Dormant guidance | Authoritative result |
| --- | --- | --- | --- | --- |
| Claude | One assignment per process | Teams inbox, then the exact current pane | Durable inbox, shown on resume | PR/review/CI |
| Codex | One assignment per process | Exact current tmux pane | Durable inbox, shown on resume | PR/review/CI |
| Shoal | One assignment per process | UDS, then exact current pane | Durable inbox, shown on resume | PR/review/CI |
| OpenCode | One assignment per process | Exact current tmux pane | Durable inbox, shown on resume | PR/review/CI |
| Codex | One assignment per process | Exact current tmux pane | Durable inbox, shown on resume | PR/review/CI |
| Process | External companion process | Exact target only when one is registered | Durable inbox for a managed identity | External process contract |

One-shot does not mean non-interactive. While a process is alive, its unread
inbox guidance may be injected into the exact invocation's validated pane.
Routing uses the current `routing.json` target and rejects stale or unverifiable
targets. It never redirects a stale message to the root pane. When there is no
live invocation, the durable inbox row remains unread for the next `resume_pr`.

## Measured usage sources

| Provider | Authoritative per-invocation source | Recorded |
| --- | --- | --- |
| Claude (one-shot) | `claude -p --output-format json` envelope captured from stdout with `tee`, so it also stays visible in the pane | yes |
| Codex | last `token_count` `total_token_usage` in the `Stop` hook's rollout transcript | yes |
| OpenCode | cumulative `session.usage.updated` totals forwarded on the plugin's `Stop` payload | yes |
| Shoal | none available: `shoal-agent` is external and exposes no documented usage output to this repository | no |
| Process | none: a Process companion is a plain tmux command with no agent invocation | no |

A harness that gains a source must write the normalised envelope to the
invocation-owned `EXOMONAD_INVOCATION_USAGE_FILE` (or be translated by a hook
like Codex and OpenCode). A missing, partial, contradictory or zero report
still records nothing; no number is inferred from elapsed time or text length.

## Configured route changes on continuation

Worker and reviewer harness, model, and effort settings describe the route for
the next invocation. A dormant failed assignment can use the current worker
route through the supported blocked-work or exact-PR resume path while keeping
its logical owner name, issue, branch, worktree, and historical invocation
records. The transition is recorded in the event ledger before launch; the new
invocation records the selected route and links to its predecessor. Historical
invocation metadata is not rewritten.

An active or unresolved invocation is not replaced. Continuation reports a
specific blocker until its exact lifecycle outcome is known. A published PR
resume still validates its owner, repository, branch, base, PR number, and exact
current head before launching. A reviewer spawned after a route change uses the
configured reviewer route and remains bound to the PR head being reviewed.
When the route is already current, route reconciliation does not emit another
transition or restart an otherwise active invocation.

## Lifecycle telemetry

The host emits `agent.invocation.started`, `agent.invocation.finished`, and
`agent.guidance.delivery` through the existing tracing and `.exo/events`
JSONL facilities. The structured payload includes:

- provider and role;
- invocation ID and generation;
- trigger (`spawn`, `resume_pr`, or `review`);
- PR number and head SHA when known;
- outcome/status and delivery channel; and
- `delivery_vs_authoritative`, which is `delivery_only` for inbox/tmux/UDS
  guidance and `metadata_only` for process lifecycle events; and
- measured `usage` (`input_tokens`, `output_tokens`, `total_tokens`) when a
  one-shot harness produced its own per-invocation measurement: Claude's JSON
  envelope, Codex's per-session rollout `token_count` totals, and OpenCode's
  cumulative `session.usage.updated` totals. Shoal and `Process` expose no such
  source, so their finished rows carry no `usage` and their continuations
  conserve the budget estimate.

An injection success, process exit, or local push is not a PR/review/CI state
transition. The Forgejo publication, exact-SHA review verdict, and CI
observations remain authoritative.

## Staged rollout and rollback

Set `EXOMONAD_ONE_SHOT_LIFECYCLE` explicitly to one of:

| Value | Meaning |
| --- | --- |
| `enabled` (default) | Run lifecycle checks and emit telemetry. |
| `shadow` | Run checks and emit observations, without changing authoritative workflow transitions. |
| `disabled` | Make the new lifecycle contract opt-out observable; retain safe invocation metadata and exact-pane rejection. |

The parser also accepts `on`/`true`/`1`, `observe`, and `off`/`false`/`0`.
Unknown values are logged and safely use `enabled`; they do not enable a root
fallback. Existing one-shot execution, durable inbox persistence, and stale
target rejection remain in force in every mode.

To roll out, set the variable to `shadow`, inspect the structured lifecycle
events across all provider types, then change it to `enabled`. To roll back,
set it to `shadow` first (to keep observations while freezing authoritative
transitions) or `disabled` for an explicit opt-out, then restart the host so
the process reads the setting consistently. Remove the variable to restore
the default `enabled` mode.

