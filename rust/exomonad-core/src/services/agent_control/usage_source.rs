//! Harness-owned per-invocation usage sources delivered through hooks.
//!
//! A one-shot Claude invocation writes its own `claude -p --output-format json`
//! envelope to the invocation-owned usage file. Codex and OpenCode do not print
//! that envelope, but each exposes an authoritative per-invocation counter of
//! its own:
//!
//! * Codex writes a per-session rollout JSONL and its `Stop` hook names that
//!   exact transcript (`transcript_path`). The last `token_count` event in the
//!   transcript carries the session's cumulative `total_token_usage`.
//! * OpenCode emits `session.usage.updated` with the session's cumulative
//!   provider-reported token totals. The generated plugin accumulates those
//!   totals and attaches them to its terminal `Stop` payload as
//!   `exomonad_usage`. The shape is the pinned v2.3.2 event schema; a supported
//!   version that does not emit it contributes no usage rather than a guess.
//!
//! Both sources are normalised into the same `{"usage": {...}}` envelope the
//! Claude path already produces, so [`super::invocation`] has one parser. The
//! harness's own `total_tokens` is carried through; `input_tokens` and
//! `output_tokens` always sum to it. Nothing here estimates usage from elapsed
//! time or text length.
//!
//! Shoal and `Process` expose no such source in this repository: the Shoal
//! binary is external and its output is not part of this workspace, and a
//! `Process` companion is a plain tmux command with no agent invocation. Their
//! finished rows therefore stay absent rather than guessing.

use super::invocation::InvocationUsage;
use crate::protocol::Runtime;
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Only the tail of a Codex rollout is read. The transcript is append-only and
/// `token_count` events are written after every model call, so the last one is
/// always near the end; a large session must not make a synchronous hook read
/// the whole file.
const CODEX_TRANSCRIPT_TAIL_BYTES: u64 = 4 * 1024 * 1024;

/// Read the usage a Codex `Stop` hook reports and write it for this invocation.
///
/// `usage_path` is the invocation-owned `EXOMONAD_INVOCATION_USAGE_FILE`.
pub fn record_hook_usage(
    runtime: Runtime,
    payload: &Value,
    usage_path: &Path,
) -> Result<(), String> {
    let usage = match runtime {
        Runtime::Codex => usage_from_codex_stop_payload(payload)?,
        Runtime::OpenCode => usage_from_opencode_stop_payload(payload)?,
        // Claude's one-shot process writes the envelope through its own stdout
        // redirect; there is no hook payload to translate.
        Runtime::Claude => return Ok(()),
    };
    write_usage_envelope(usage_path, &usage)
}

/// Translate a Codex `Stop` payload into the invocation usage envelope source.
pub fn usage_from_codex_stop_payload(payload: &Value) -> Result<InvocationUsage, String> {
    let transcript = payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "Codex Stop payload has no transcript_path".to_string())?;
    usage_from_codex_rollout(Path::new(transcript))
}

/// Translate an OpenCode `Stop` payload into the invocation usage source.
///
/// The generated plugin sends the cumulative session totals as
/// `exomonad_usage: { input_tokens, output_tokens, total_tokens }`. The
/// harness-reported total is authoritative and must equal the reported parts.
pub fn usage_from_opencode_stop_payload(payload: &Value) -> Result<InvocationUsage, String> {
    let usage = payload
        .get("exomonad_usage")
        .and_then(Value::as_object)
        .ok_or_else(|| "OpenCode Stop payload has no exomonad_usage".to_string())?;
    let total_tokens = required_counter(usage, "total_tokens")?;
    let output_tokens = required_counter(usage, "output_tokens")?;
    let input_tokens = required_counter(usage, "input_tokens")?;
    let summed = input_tokens
        .checked_add(output_tokens)
        .ok_or_else(|| "OpenCode token counters overflow".to_string())?;
    if summed != total_tokens {
        return Err(format!(
            "OpenCode exomonad_usage total_tokens {total_tokens} does not equal \
             input_tokens + output_tokens ({summed})"
        ));
    }
    if total_tokens == 0 {
        return Err("OpenCode exomonad_usage reports zero tokens".to_string());
    }
    Ok(InvocationUsage {
        input_tokens,
        output_tokens,
        total_tokens,
    })
}

/// Parse the last `token_count` event out of a Codex rollout transcript.
pub fn usage_from_codex_rollout(path: &Path) -> Result<InvocationUsage, String> {
    let file = File::open(path)
        .map_err(|error| format!("cannot open Codex transcript {}: {error}", path.display()))?;
    let length = file
        .metadata()
        .map_err(|error| format!("cannot stat Codex transcript {}: {error}", path.display()))?
        .len();
    let start = length.saturating_sub(CODEX_TRANSCRIPT_TAIL_BYTES);
    let mut file = file;
    file.seek(SeekFrom::Start(start))
        .map_err(|error| format!("cannot seek Codex transcript {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(CODEX_TRANSCRIPT_TAIL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read Codex transcript {}: {error}", path.display()))?;

    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        // The tail may begin in the middle of a line; that partial line is not
        // evidence and must never be parsed as a record.
        lines.next();
    }

    let mut last = None;
    for line in lines {
        if let Some(usage) = codex_usage_from_rollout_line(line) {
            last = Some(usage);
        }
    }
    last.ok_or_else(|| {
        format!(
            "Codex transcript {} has no token_count usage in its last {} bytes",
            path.display(),
            bytes.len()
        )
    })
}

fn codex_usage_from_rollout_line(line: &str) -> Option<InvocationUsage> {
    let record: Value = serde_json::from_str(line).ok()?;
    if record.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = record.get("payload")?.as_object()?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let totals = payload.get("info")?.get("total_token_usage")?.as_object()?;
    let output_tokens = totals.get("output_tokens")?.as_u64()?;
    let total_tokens = totals.get("total_tokens")?.as_u64()?;
    if total_tokens == 0 || output_tokens > total_tokens {
        return None;
    }
    // Codex's total is authoritative. Reasoning output is already part of
    // `output_tokens`, and cached/cache-write input is part of `input_tokens`,
    // so a derived input keeps the record's two parts summing to the reported
    // total without guessing how a provider split cache accounting.
    Some(InvocationUsage {
        input_tokens: total_tokens - output_tokens,
        output_tokens,
        total_tokens,
    })
}

fn required_counter(usage: &Map<String, Value>, key: &str) -> Result<u64, String> {
    usage
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("exomonad_usage {key} must be a non-negative integer"))
}

/// Write the normalised envelope the finish path consumes.
///
/// The write is a same-directory rename so a concurrent finish read observes
/// either the previous source or the complete new one, never a partial file.
pub fn write_usage_envelope(path: &Path, usage: &InvocationUsage) -> Result<(), String> {
    let envelope = serde_json::json!({
        "usage": {
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "total_tokens": usage.total_tokens,
        }
    });
    let bytes = serde_json::to_vec(&envelope)
        .map_err(|error| format!("cannot serialize usage envelope: {error}"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("usage path {} has no parent directory", path.display()))?;
    let temporary = parent.join(format!(
        ".usage-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&temporary, &bytes)
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(format!(
                "cannot move usage source into {}: {error}",
                path.display()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent_control::invocation::parse_invocation_usage_envelope;
    use tempfile::TempDir;

    fn codex_rollout(events: &[Value]) -> String {
        events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn token_count(input: u64, cached: u64, output: u64, total: u64) -> Value {
        serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": input,
                        "cached_input_tokens": cached,
                        "cache_write_input_tokens": 0,
                        "output_tokens": output,
                        "reasoning_output_tokens": 0,
                        "total_tokens": total
                    }
                }
            }
        })
    }

    #[test]
    fn codex_rollout_uses_the_last_cumulative_token_count() {
        let root = TempDir::new().expect("tempdir");
        let path = root.path().join("rollout.jsonl");
        std::fs::write(
            &path,
            codex_rollout(&[
                serde_json::json!({"type": "session_meta", "payload": {"id": "session"}}),
                token_count(100, 40, 10, 110),
                serde_json::json!({"type": "event_msg", "payload": {"type": "agent_message"}}),
                token_count(250, 60, 25, 275),
            ]),
        )
        .expect("rollout");

        let usage = usage_from_codex_rollout(&path).expect("usage");
        assert_eq!(
            usage,
            InvocationUsage {
                input_tokens: 250,
                output_tokens: 25,
                total_tokens: 275,
            }
        );
    }

    #[test]
    fn codex_rollout_without_token_count_is_not_a_measurement() {
        let root = TempDir::new().expect("tempdir");
        let path = root.path().join("rollout.jsonl");
        std::fs::write(
            &path,
            codex_rollout(&[
                serde_json::json!({"type": "session_meta", "payload": {"id": "session"}}),
                serde_json::json!({"type": "event_msg", "payload": {"type": "agent_message"}}),
            ]),
        )
        .expect("rollout");
        assert!(usage_from_codex_rollout(&path).is_err());
    }

    #[test]
    fn codex_rollout_reads_only_the_bounded_tail() {
        let root = TempDir::new().expect("tempdir");
        let path = root.path().join("rollout.jsonl");
        let padding = "x".repeat((CODEX_TRANSCRIPT_TAIL_BYTES as usize) + 1024);
        let body = format!("{padding}\n{}\n", token_count(10, 0, 5, 15));
        std::fs::write(&path, body).expect("rollout");

        let usage = usage_from_codex_rollout(&path).expect("tail usage");
        assert_eq!(usage.total_tokens, 15);
    }

    #[test]
    fn codex_stop_payload_requires_the_harness_transcript_path() {
        assert!(usage_from_codex_stop_payload(&serde_json::json!({})).is_err());
        assert!(
            usage_from_codex_stop_payload(&serde_json::json!({"transcript_path": ""})).is_err()
        );
    }

    #[test]
    fn opencode_stop_payload_carries_the_cumulative_totals() {
        let usage = usage_from_opencode_stop_payload(&serde_json::json!({
            "type": "session.execution.succeeded",
            "exomonad_usage": {
                "input_tokens": 30,
                "output_tokens": 5,
                "total_tokens": 35
            }
        }))
        .expect("opencode usage");
        assert_eq!(
            usage,
            InvocationUsage {
                input_tokens: 30,
                output_tokens: 5,
                total_tokens: 35,
            }
        );
    }

    #[test]
    fn opencode_stop_payload_rejects_missing_inconsistent_or_zero_totals() {
        for usage in [
            serde_json::json!({}),
            serde_json::json!({"input_tokens": 30, "output_tokens": 5}),
            serde_json::json!({"input_tokens": 30, "output_tokens": 5, "total_tokens": 99}),
            serde_json::json!({"input_tokens": 0, "output_tokens": 0, "total_tokens": 0}),
        ] {
            let payload = serde_json::json!({"exomonad_usage": usage});
            assert!(usage_from_opencode_stop_payload(&payload).is_err());
        }
    }

    #[test]
    fn a_written_envelope_is_read_back_by_the_invocation_parser() {
        let root = TempDir::new().expect("tempdir");
        let path = root.path().join("usage.json");
        let usage = InvocationUsage {
            input_tokens: 30,
            output_tokens: 5,
            total_tokens: 35,
        };
        write_usage_envelope(&path, &usage).expect("write envelope");
        let raw = std::fs::read_to_string(&path).expect("read envelope");
        assert_eq!(
            parse_invocation_usage_envelope(&raw).expect("parse envelope"),
            usage
        );
    }

    #[test]
    fn record_hook_usage_translates_codex_and_leaves_claude_alone() {
        let root = TempDir::new().expect("tempdir");
        let transcript = root.path().join("rollout.jsonl");
        std::fs::write(&transcript, codex_rollout(&[token_count(10, 0, 5, 15)])).expect("rollout");
        let usage_path = root.path().join("usage.json");
        let payload = serde_json::json!({"transcript_path": transcript});

        record_hook_usage(Runtime::Codex, &payload, &usage_path).expect("codex usage");
        let raw = std::fs::read_to_string(&usage_path).expect("usage file");
        assert_eq!(
            parse_invocation_usage_envelope(&raw).expect("parse"),
            InvocationUsage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: 15,
            }
        );

        std::fs::remove_file(&usage_path).expect("remove");
        record_hook_usage(Runtime::Claude, &payload, &usage_path).expect("claude no-op");
        assert!(!usage_path.exists());
    }
}
