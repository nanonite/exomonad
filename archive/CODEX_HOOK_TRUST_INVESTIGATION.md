# Codex Hook Trust — Investigation & Plan

**Date:** 2026-05-16
**Chainlink:** #212 (parent)
**Status:** Investigation complete; implementation tasks queued

## Problem

ExoMonad needs Codex agents to fire `exomonad hook <event> --runtime codex` for PreToolUse, PostToolUse, and Stop with **zero interactive trust prompts**. The previous approach (commit 8934378f) put hooks in project-local `.codex/config.toml` and marked the project trusted in the user config. That gets the hooks *loaded* but does not skip Codex's separate hook-trust review.

We need a path that is:
- Fully automated (no human keystrokes)
- User-level (no `sudo`, no `/etc/*` writes)
- Coexists with users who run Claude Code / OpenCode / Gemini through `exomonad init` and never touch Codex

## Why The Obvious Options Don't Work

### Option A — Managed hooks via `requirements.toml`

The only mechanism in Codex that marks hooks `is_managed = true` (which short-circuits trust review entirely via `HookTrustStatus::Managed`) is the managed requirements layer.

**Linux load path is hardcoded** in `codex-rs/config/src/loader/mod.rs:459`:

```rust
#[cfg(unix)]
fn system_requirements_toml_file() -> io::Result<AbsolutePathBuf> {
    AbsolutePathBuf::from_absolute_path(Path::new("/etc/codex/requirements.toml"))
}
```

There is a `LoaderOverrides.system_requirements_path` field on the loader, but it is only set by test-only constructors (`without_managed_config_for_tests`, `with_managed_config_path_for_tests`). All production callers (`tui/main.rs`, `app-server/main.rs`) use `LoaderOverrides::default()`. No CLI flag, no env var.

`/etc/codex/` is 755 root:root. Writing requires sudo. Cost: every `exomonad init` would either prompt for sudo or require a documented manual install step — for a session the user may not even use for Codex. **Rejected.**

### Option B — Patch Codex to honor a `CODEX_SYSTEM_REQUIREMENTS_PATH` env var

~10 lines wiring `LoaderOverrides.system_requirements_path` from `env::var`. Technically clean, but vendoring a Codex fork for one env var is a maintenance liability. **Rejected unless Option C fails.**

### Option C — Pre-seed `[hooks.state]` trust entries with correct hashes

Codex computes a per-hook hash and compares against `trusted_hash` stored in the user config under `[hooks.state]`. The hash is over the hook's normalized identity. **The hash is fully deterministic; nothing about it depends on runtime state.** The prior attempt at this approach failed because exomonad's hash format did not match Codex's. If we reproduce the algorithm exactly, this gets zero prompts with zero `/etc/*` writes.

## How Codex Computes The Hash (Confirmed In Source)

### Hash function — `codex-rs/config/src/fingerprint.rs:37`

```rust
pub fn version_for_toml(value: &TomlValue) -> String {
    let json = serde_json::to_value(value).unwrap_or(JsonValue::Null);
    let canonical = canonical_json(&json);            // sort all object keys recursively
    let serialized = serde_json::to_vec(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(serialized);
    let hash = hasher.finalize();
    let hex = hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!("sha256:{hex}")
}
```

`canonical_json` walks the JSON value and sorts every object's keys; arrays preserve order; scalars unchanged.

### What gets hashed — `codex-rs/hooks/src/engine/discovery.rs:495`

```rust
fn command_hook_hash(event_name, matcher, group, normalized_handler) -> String {
    let mut group = group.clone();
    group.matcher = matcher.map(ToOwned::to_owned);
    group.hooks = vec![normalized_handler];
    let identity = NormalizedHookIdentity {
        event_name: hook_event_key_label(event_name),  // "pre_tool_use", "post_tool_use", "stop"
        group,
    };
    let value = TomlValue::try_from(identity).unwrap();
    version_for_toml(&value)
}
```

`normalized_handler` is `HookHandlerConfig::Command { command, command_windows: None, timeout_sec: Some(timeout), r#async, status_message }`.

For ExoMonad's Codex hooks, the inputs are static per Codex install:

| Hook | event_name | matcher | command | timeout | async | status_message |
|------|------------|---------|---------|---------|-------|----------------|
| PreToolUse | `pre_tool_use` | `*` | `exomonad hook pre-tool-use --runtime codex` | 600 | false | None |
| PostToolUse | `post_tool_use` | `*` | `exomonad hook post-tool-use --runtime codex` | 600 | false | None |
| Stop | `stop` | None | `exomonad hook stop --runtime codex` | 600 | false | None |

The `--runtime codex` flag is part of the command string — exomonad's hook dispatcher is **agent-type based**, so Claude/Gemini/OpenCode hooks all use different command strings and would produce different hashes if we ever hashed them (we don't; they each have their own trust mechanism). Only Codex needs this dance.

Inputs do not vary per-worktree, per-session, or per-user. They **do** vary if:
- We ever switch from `exomonad` (PATH lookup) to an absolute binary path
- We ever change a hook command's flags, timeout, or matcher
- A user customizes any of the above via config

Therefore the hashes are **deterministic at config-write time**, not compile-time constants. `install_codex_hook_trust` must read the same command strings it just wrote to `.codex/config.toml` and hash *those*, not hash from a hardcoded table. Anything else risks the prior failure mode under future template changes.

### Key format — `codex-rs/hooks/src/lib.rs:91`

```rust
pub fn hook_key(key_source: &str, event_name, group_index, handler_index) -> String {
    format!("{key_source}:{}:{group_index}:{handler_index}",
            hook_event_key_label(event_name))
}
```

For project-source hooks, `key_source` is `source_path.display().to_string()` — the absolute path to the worktree's `.codex/config.toml`. So:

```
/home/user/.exo/worktrees/feat.foo-codex/.codex/config.toml:pre_tool_use:0:0
```

This **does** vary per-worktree (one entry per worktree per event). But it's known at the moment we write the project config, so we can append matching `[hooks.state]` entries to the user config atomically.

## Implementation Plan

### Stable pieces (independent of worktree)

A new module `codex_hook_hash` in `rust/exomonad-core/src/` that reproduces:

1. `version_for_toml(value: &toml::Value) -> String` — port of `codex-rs/config/src/fingerprint.rs`. Tiny; ~20 lines including `canonical_json`.
2. A constructor for `NormalizedHookIdentity { event_name, group: MatcherGroup { matcher, hooks: [Command{...}] } }` that takes the **actual** command/matcher/timeout we just rendered and serializes via `toml::Value::try_from` to match Codex's serialization byte-for-byte.
3. `compute_codex_hook_hash(event_label, matcher, command, timeout, async_, status_message) -> String` — the user-facing entry point. Hashes are computed at config-write time from the strings that just went into `.codex/config.toml`, not from a frozen table. This keeps us correct if the Codex hook template (template strings, timeouts, or eventually absolute-vs-PATH binary path) changes.

### Per-worktree wiring

The three hash values are fixed (computed once from the static command strings). The keys vary per agent because `key_source` is the absolute path to that agent's `.codex/config.toml`. Seeding fires at **every site that writes a codex config**:

1. `exomonad init` if the root TL is codex → root TL config dir
2. `spawn_codex` / `spawn_leaf` (codex) → leaf worktree
3. `fork_wave` with `agent_type=Codex` → sub-TL worktree
4. `spawn_worker` if codex → per-agent config dir (no git worktree, but still has `.codex/config.toml`)
5. `spawn_reviewer_subtree` (codex) → detached/read-only reviewer worktree

Sites 2–5 already converge at a **single call site**: `rust/exomonad-core/src/services/agent_control/internal.rs:698-714`, where `render_codex_config` → `trust_codex_project` → `fs::write(...config.toml)` runs for any codex-typed agent regardless of role. `install_codex_hook_trust` belongs immediately after `trust_codex_project` at that one site; all four spawn flows pick it up for free.

Site 1 (init) must call the same helper. Either init reuses the spawn-side codex-config writer (preferred — single source of truth) or it invokes `install_codex_hook_trust` next to its own config write. Either way the rule is **one-to-one with the config write**: any path that produces a `.codex/config.toml` produces matching `[hooks.state]` entries in the user config in the same operation.

Non-codex agents (claude/gemini/opencode leaves and workers) never write a codex config, so they consume no Codex trust budget.

When `render_codex_config` writes `<worktree>/.codex/config.toml`:

1. Build the absolute path string the way Codex would (`source_path.display().to_string()` — match exactly, including symlink handling).
2. Compute the three keys: `{abs_path}:pre_tool_use:0:0`, `:post_tool_use:0:0`, `:stop:0:0`.
3. Acquire a file lock on the user config (multiple `fork_wave` agents could race here).
4. Read user `~/.codex/config.toml`, parse, set `[hooks.state."<key>"]` entries with `trusted_hash = "<precomputed>"` for each.
5. Write atomically (write-tmp, rename).

The lock matters: a wave of N codex agents will each want to append entries simultaneously. Use a sidecar lockfile in `$CODEX_HOME/` (e.g., `~/.codex/.exomonad-config.lock`) acquired with `fcntl`.

### Verification

Tests that must exist before the implementation is considered done:

1. **Hash parity test** — depend on the `codex-config` crate from `vendor/codex` (or a pinned copy), call its `version_for_toml` against the same `NormalizedHookIdentity` we feed our function, assert equality. This is the only test that will catch the bug from the prior attempt.
2. **End-to-end smoke** — spawn a Codex agent in an e2e harness, exercise a tool call, assert the PreToolUse hook fired without any interactive prompt being raised. Likely requires extending `tests/e2e/` with a codex-specific scenario.
3. **Concurrency test** — race 4 concurrent writers against the user config, assert no entries are lost.

## Risks

- **Codex changes its hash algorithm or normalization.** Pinned to whatever version is in `vendor/codex` or installed on the user's machine. Mitigation: hash parity test in CI; bail loudly at `exomonad init` time if computed hash doesn't match Codex's runtime computation (cheap probe).
- **Path canonicalization mismatch.** Codex uses `source_path.display().to_string()` — if the user's home is a symlink or there's case-folding, our key may diverge. Mitigation: use the same path string we hand to Codex (via `--cd`) and assert in the test harness.
- **User trust state schema evolves.** Unlikely (Codex `[hooks.state]` is documented), but adding fields would not break us; renaming `trusted_hash` would. Cheap to detect.
- **Race on `~/.codex/config.toml`.** Real risk during `fork_wave`. Mitigation: lockfile, atomic rename.

## Why Option C Is Worth The Bet

- **Zero `/etc` writes.** No sudo, no install ritual.
- **No Codex source patches.** Just track upstream.
- **Static cost.** Per-agent overhead is one file lock + a few TOML inserts — cheap.
- **Failure mode is loud.** If the hash is wrong, the prompt appears, the user notices immediately. We're not silently degrading anything.

## Work Beyond Commit 8934378f

The shipped commit (project trust + project-local hooks) is correct and stays. The new work layers on top:

1. New module `codex_hook_hash` with `version_for_toml` port and `NormalizedHookIdentity` mirror.
2. New function `install_codex_hook_trust(user_config_path, worktree_config_path) -> Result<()>` that does the lock + read + insert + atomic-write dance.
3. Wire it into the codex spawn path next to `trust_codex_project`.
4. Hash parity unit test against the real `codex_config` crate.
5. E2E test under `tests/e2e/codex-hook-trust/` that asserts no prompt fires.
6. Remove or simplify any leftover hash machinery from the pre-revert state if any references linger.
