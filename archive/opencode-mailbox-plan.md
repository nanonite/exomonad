# Plan: OpenCode Mailbox Delivery

## Context

Claude Code agents receive `notify_parent` messages via the native Teams inbox:
`write_to_inbox()` → CC's InboxPoller → native `<teammate-message>`.

OpenCode agents have no equivalent. `opencode_acp.rs` (`spawn_and_prompt` / `opencode serve --port 0`) exists in the codebase but is **never called** from handlers or the binary — OpenCode agents are launched via tmux `send-keys` like Gemini workers. Delivery for OpenCode falls through to raw tmux STDIN injection: fragile and unstructured.

The `opencode-mailbox` community plugin (richardanaya) is purely tool-based (agents call `watch_unread_mail`). We want infrastructure-push instead: server writes, plugin reads — same model as CC Teams inbox.

**Solution**: JSONL mailbox file per agent (`{agent_working_dir}/.exo/mailbox.jsonl`) written by Rust delivery + `experimental.chat.system.transform` hook in the existing TypeScript plugin to inject unread messages into system context on every model turn. tmux injection stays as the wake-up trigger.

## Delivery Flow

```
notify_parent (child) → deliver_to_agent()
  1. Detect agent_type == OpenCode (via AgentResolver)
  2. [NEW] write to {agent_working_dir}/.exo/mailbox.jsonl (JSONL append, fsync)
  3. tmux injection: existing path fires as wake-up ("You have a message in your inbox")

On next model turn (OpenCode plugin via experimental.chat.system.transform):
  → read mailbox.jsonl, extract unread
  → push "[INBOX from {from}] {text}" into output.system[]
  → mark messages read (rewrite file with "read": true)
```

## Changes Required

### 1. `rust/exomonad-core/src/services/delivery.rs`

Add `write_opencode_mailbox(agent_dir: &Path, from: &str, message: &str) -> Result<()>`:
```rust
async fn write_opencode_mailbox(agent_dir: &Path, from: &str, message: &str) -> Result<()> {
    let mailbox_path = agent_dir.join(".exo/mailbox.jsonl");
    let entry = serde_json::json!({
        "from": from,
        "text": message,
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "read": false,
    });
    let mut file = tokio::fs::OpenOptions::new()
        .create(true).append(true).open(&mailbox_path).await?;
    use tokio::io::AsyncWriteExt;
    file.write_all(format!("{}\n", entry).as_bytes()).await?;
    file.sync_data().await?;
    Ok(())
}
```

In `deliver_to_agent()`: before the existing ACP/Teams/tmux chain, look up the agent record via `ctx.agent_resolver().get(agent_key).await`. If `agent_type == AgentType::OpenCode`, call `write_opencode_mailbox()` using `crate::services::resolve_working_dir(agent_key)`. Non-fatal: `warn!` on error, continue to tmux.

Agent type resolution uses the already-imported `crate::services::agent_control::AgentType` and `resolve_working_dir` (used at lines ~511, ~514, ~715 in delivery.rs).

### 2. `rust/exomonad-core/src/opencode_plugin.rs`

Add `experimental.chat.system.transform` to `OPENCODE_PLUGIN_TS`. The outer `server: Plugin = async (input) => { ... }` already receives `input: PluginInput` where `input.directory` is the agent's working directory:

```typescript
"experimental.chat.system.transform": async (_input, output) => {
  const mailboxPath = input.directory + "/.exo/mailbox.jsonl";
  try {
    const { existsSync, readFileSync, writeFileSync } = await import("node:fs");
    if (!existsSync(mailboxPath)) return;
    const lines = readFileSync(mailboxPath, "utf8")
      .trim().split("\n").filter(Boolean);
    const entries: any[] = lines.map((l) => JSON.parse(l));
    const unread = entries.filter((e) => !e.read);
    if (unread.length === 0) return;
    for (const msg of unread) {
      output.system.push(`[INBOX from ${msg.from}] ${msg.text}`);
      msg.read = true;
    }
    writeFileSync(mailboxPath, entries.map((e) => JSON.stringify(e)).join("\n") + "\n");
  } catch {
    // non-fatal
  }
},
```

Bun supports `node:fs` natively. Dynamic import used to keep the plugin clean.

### 3. `docs/decisions/opencode-hooks.md`

Add **Mailbox Delivery** section:
- Path: `{agent_working_dir}/.exo/mailbox.jsonl`
- Writer: `write_opencode_mailbox()` in delivery.rs, triggered for `AgentType::OpenCode`
- Reader: `experimental.chat.system.transform` hook in plugin
- Wake-up: existing tmux injection still fires (brief nudge to trigger a model turn)
- Format: `{"from":"…","text":"…","timestamp":"…","read":false}`
- Note: OpenCode ACP (`opencode_acp.rs`) is NOT used — OpenCode agents are tmux-launched

## Critical Files

| File | Change |
|------|--------|
| `rust/exomonad-core/src/services/delivery.rs` | Add `write_opencode_mailbox()`, call for OpenCode agents |
| `rust/exomonad-core/src/opencode_plugin.rs` | Add `experimental.chat.system.transform` hook |
| `docs/decisions/opencode-hooks.md` | Document mailbox delivery path |

## What Does NOT Change

- `opencode_acp.rs` — not touched (unused in practice)
- tmux injection — kept as wake-up; mailbox is structured content on top
- Teams inbox / CC InboxPoller — Claude Code only, unchanged

## Verification

```bash
# 1. Build
just build

# 2. Manual smoke test: write a message, start opencode, trigger a turn
echo '{"from":"parent","text":"Wave 1 complete, merge PR #5","timestamp":"2026-05-12T00:00:00Z","read":false}' \
  >> .exo/mailbox.jsonl
opencode   # on next model call system context should contain "[INBOX from parent] Wave 1 complete..."

# 3. Full integration test
exomonad init --opencode-as-tl
# spawn a worker that calls notify_parent
# verify .exo/mailbox.jsonl is written with correct entry
# verify entry is marked read after TL makes a model call

# 4. Cargo tests
cargo test --workspace
```
