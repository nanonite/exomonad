//! CLI Integration Tests for exomonad
//!
//! Tests CLI behavior for the thin HTTP hook client.
//! `exomonad hook` is now a thin HTTP forwarder to the server. When the server
//! is unreachable, it fails open (prints `{"continue":true}` and exits 0).
//! Full E2E tests require a running server — see `tests/mcp_integration.rs`.

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn test_hook_json() -> String {
    r#"{
        "session_id": "test-session-123",
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_input": {"file_path": "/tmp/test.txt", "content": "hello world"},
        "transcript_path": "/tmp/transcript.jsonl",
        "cwd": "/home/test",
        "permission_mode": "default"
    }"#
    .to_string()
}

fn minimal_hook_json() -> String {
    r#"{
        "session_id": "s",
        "hook_event_name": "PreToolUse",
        "transcript_path": "/tmp/t.jsonl",
        "cwd": "/",
        "permission_mode": "default"
    }"#
    .to_string()
}

fn init_cli_git_repository(path: &Path) {
    let run_git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(path)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run Git fixture command");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.name", "init preflight test"]);
    run_git(&["config", "user.email", "init-preflight@example.invalid"]);
    fs::write(path.join("tracked.txt"), "tracked\n").unwrap();
    run_git(&["add", "tracked.txt"]);
    run_git(&["commit", "-q", "-m", "fixture"]);
}

/// A harness-owned usage source is recorded before the fail-open server lookup,
/// so a stop still reports measured usage when the server is unreachable.
#[test]
fn hook_stop_records_codex_and_opencode_usage_before_failing_open(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = exomonad_test_support::tempdir_outside_any_repo();
    let transcript = root.path().join("rollout.jsonl");
    fs::write(
        &transcript,
        concat!(
            r#"{"type":"session_meta","payload":{"id":"session"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":12,"cached_input_tokens":4,"cache_write_input_tokens":0,"output_tokens":3,"reasoning_output_tokens":1,"total_tokens":15}}}}"#,
            "\n"
        ),
    )?;

    let codex_usage = root.path().join("codex-usage.json");
    let codex_payload = serde_json::json!({
        "session_id": "session",
        "hook_event_name": "Stop",
        "transcript_path": transcript,
        "cwd": root.path(),
    });
    cargo_bin_cmd!("exomonad")
        .current_dir(root.path())
        .args(["hook", "stop", "--runtime", "codex"])
        .env("EXOMONAD_INVOCATION_USAGE_FILE", &codex_usage)
        .write_stdin(codex_payload.to_string())
        .assert()
        .success();
    let codex: serde_json::Value = serde_json::from_str(&fs::read_to_string(&codex_usage)?)?;
    assert_eq!(codex["usage"]["input_tokens"], 12);
    assert_eq!(codex["usage"]["output_tokens"], 3);
    assert_eq!(codex["usage"]["total_tokens"], 15);

    let opencode_usage = root.path().join("opencode-usage.json");
    let opencode_payload = serde_json::json!({
        "type": "session.execution.succeeded",
        "data": {"sessionID": "ses_fixture"},
        "exomonad_usage": {
            "input_tokens": 30,
            "output_tokens": 5,
            "total_tokens": 35
        }
    });
    cargo_bin_cmd!("exomonad")
        .current_dir(root.path())
        .args(["hook", "stop", "--runtime", "opencode"])
        .env("EXOMONAD_INVOCATION_USAGE_FILE", &opencode_usage)
        .write_stdin(opencode_payload.to_string())
        .assert()
        .success();
    let opencode: serde_json::Value = serde_json::from_str(&fs::read_to_string(&opencode_usage)?)?;
    assert_eq!(opencode["usage"]["total_tokens"], 35);

    Ok(())
}

/// When the server is not running, hook should fail open: exit 0, print allow JSON.
#[test]
fn test_hook_fails_open_when_server_unreachable() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    cmd.args(["hook", "pre-tool-use"])
        .write_stdin(test_hook_json())
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""continue":true"#));

    Ok(())
}

#[test]
fn test_init_help_describes_worker_and_reviewer_flags() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    let output = cmd
        .args(["init", "--help"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let help = String::from_utf8(output)?;

    assert_eq!(
        help.matches("valid: claude|opencode|codex|shoal").count(),
        1
    );
    assert!(!help.contains("--tl"));
    assert!(!help.contains("--opencode-as-tl"));
    assert!(help.contains("CLI effort flags override config.toml"));
    assert!(help.contains("forked TLs, leaves, ephemeral workers, and companions"));
    assert!(help.contains("Maximum reviewer rounds before a PR is escalated to Stuck"));

    Ok(())
}

#[test]
fn test_init_and_new_advertise_the_stale_codex_root_config_flag(
) -> Result<(), Box<dyn std::error::Error>> {
    for subcommand in ["init", "new"] {
        let output = cargo_bin_cmd!("exomonad")
            .args([subcommand, "--help"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let help = String::from_utf8(output)?;

        assert!(
            help.contains("--retire-stale-codex-root-config"),
            "`exomonad {subcommand} --help` does not offer the flag:\n{help}"
        );
    }

    Ok(())
}

/// A project still carrying an ExoMonad-written project-root `.codex/config.toml`
/// must not start: Codex applies that file to every session opened in the project
/// (chainlink #1145). The refusal names the file and the exact repair.
#[test]
fn test_init_refuses_a_stale_exomonad_generated_project_root_codex_config() {
    let project = tempdir().expect("create temporary project");
    fs::create_dir_all(project.path().join(".exo")).expect("create .exo directory");
    fs::write(project.path().join(".exo/config.toml"), "")
        .expect("mark the directory as an ExoMonad project");
    let stale = project.path().join(".codex/config.toml");
    fs::create_dir_all(stale.parent().expect("config parent")).expect("create .codex directory");
    fs::write(&stale, generated_root_codex_config()).expect("write the stale root config");

    cargo_bin_cmd!("exomonad")
        .args(["init", "--continue"])
        .current_dir(project.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "mv .codex/config.toml .codex/config.toml.exomonad-stale.1.bak",
        ))
        .stderr(predicate::str::contains("--retire-stale-codex-root-config"));

    assert!(
        stale.exists(),
        "the refusal must not have edited or deleted the operator's file"
    );
}

#[test]
fn init_exits_nonzero_and_preserves_state_for_an_unproven_git_index_lock() {
    let project = tempdir().expect("create temporary project");
    let home = tempdir().expect("create isolated home");
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("resolve repository root");
    let archive = home.path().join(".exo/tl_loop.pyz");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    let archive_status = Command::new("python3")
        .arg(repository.join("scripts/build_tl_loop_archive.py"))
        .args(["--source"])
        .arg(repository.join("tl_loop"))
        .args(["--output"])
        .arg(&archive)
        .status()
        .expect("build isolated TL controller archive");
    assert!(archive_status.success());
    init_cli_git_repository(project.path());
    fs::create_dir_all(project.path().join(".exo/tl-loop/root")).unwrap();
    fs::write(project.path().join(".exo/config.toml"), "").unwrap();
    let checkpoint = project.path().join(".exo/tl-loop/root/run.json");
    let journal = project.path().join(".exo/tl-loop/root/actions.jsonl");
    let manual_hold = project.path().join(".exo/tl-loop/root/manual-hold.json");
    fs::write(&checkpoint, br#"{"fsm":{"phase":"tl_failed"}}"#).unwrap();
    fs::write(&journal, b"retained journal\n").unwrap();
    fs::write(&manual_hold, b"retained manual hold\n").unwrap();
    let lock = project.path().join(".git/index.lock");
    fs::write(&lock, b"").unwrap();
    let saved_checkpoint = fs::read(&checkpoint).unwrap();
    let saved_journal = fs::read(&journal).unwrap();
    let saved_manual_hold = fs::read(&manual_hold).unwrap();
    let saved_index = fs::read(project.path().join(".git/index")).unwrap();

    let output = cargo_bin_cmd!("exomonad")
        .args(["init", "--continue"])
        .env("HOME", home.path())
        .current_dir(project.path())
        .output()
        .expect("run init against the isolated project");

    assert!(
        !output.status.success(),
        "unsafe init unexpectedly succeeded"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Git mutation readiness is uncertain"),
        "missing lock-readiness diagnostic: {stderr}"
    );
    assert!(
        stderr.contains(&format!("{:?}", lock)),
        "missing exact lock path: {stderr}"
    );
    assert!(
        stderr.contains("ledger"),
        "missing retained audit location: {stderr}"
    );
    assert!(stderr.contains("Do not remove or overwrite the lock"));
    assert!(stderr.contains("exomonad init --continue"));
    assert!(lock.exists(), "uncertain native lock must be retained");
    assert_eq!(fs::read(&checkpoint).unwrap(), saved_checkpoint);
    assert_eq!(fs::read(&journal).unwrap(), saved_journal);
    assert_eq!(fs::read(&manual_hold).unwrap(), saved_manual_hold);
    assert_eq!(
        fs::read(project.path().join(".git/index")).unwrap(),
        saved_index
    );
    assert!(
        !project.path().join(".exo/logs/init.jsonl").exists(),
        "init must stop before recording a new workflow invocation"
    );
}

#[test]
fn test_init_continue_requires_audited_migration_for_legacy_aggregate_defaults() {
    let project = tempdir().expect("create temporary project");
    let home = tempdir().expect("create isolated home");
    init_cli_git_repository(project.path());
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("resolve repository root");
    let archive = home.path().join(".exo/tl_loop.pyz");
    fs::create_dir_all(archive.parent().expect("archive parent"))
        .expect("create isolated runtime directory");
    let archive_status = Command::new("python3")
        .arg(repository.join("scripts/build_tl_loop_archive.py"))
        .args(["--source"])
        .arg(repository.join("tl_loop"))
        .args(["--output"])
        .arg(&archive)
        .status()
        .expect("build isolated TL controller archive");
    assert!(archive_status.success());

    let fixture_script = concat!(
        "import sys; from pathlib import Path; ",
        "from tl_loop.tests.plan_reconciliation_fixtures import _project; ",
        "from tl_loop.fsm.scope import TLPRFiled; ",
        "from tl_loop.state.plan_reconciliation import analyze_plan_reconciliation; ",
        "_, _, child, accepted, candidate = _project(Path(sys.argv[1]), candidate_issue_id=None, ",
        "legacy_aggregate_review_default=True, ",
        "legacy_completed_issue_binding=True, ",
        "include_completed_spawn_journal=True, legacy_completed_dispatch=True, ",
        "legacy_integration_coordinator_binding=True, ",
        "terminal_aggregate_handoff=True, controller_alias='architecture', ",
        "five_ordered_stages=True); ",
        "assert accepted == candidate; ",
        "assert isinstance(child.load().recursive_fsm, TLPRFiled); ",
        "assert analyze_plan_reconciliation(Path(sys.argv[1])).can_apply"
    );
    let fixture_status = Command::new("python3")
        .arg("-c")
        .arg(fixture_script)
        .arg(project.path())
        .env("PYTHONPATH", &repository)
        .status()
        .expect("build historical workspace fixture");
    assert!(fixture_status.success());
    fs::write(project.path().join(".exo/config.toml"), "")
        .expect("mark fixture as an ExoMonad project");
    for name in ["harness_policy.toml", "review-policy.toml"] {
        fs::copy(
            repository.join(".exo").join(name),
            project.path().join(".exo").join(name),
        )
        .expect("copy required startup policy");
    }

    let snapshot = project.path().join(".exo/tl-loop/plan.snapshot");
    let candidate = project.path().join(".exo/tl-loop/plan.json");
    let before_snapshot = fs::read(&snapshot).expect("read accepted snapshot");
    let before_candidate = fs::read(&candidate).expect("read unchanged candidate");
    assert_eq!(before_snapshot, before_candidate);

    let dry_run = cargo_bin_cmd!("exomonad")
        .args(["plan", "reconcile", "--dry-run"])
        .env("HOME", home.path())
        .current_dir(project.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: serde_json::Value =
        serde_json::from_slice(&dry_run).expect("decode production reconciliation report");
    assert!(report["can_apply"]
        .as_bool()
        .expect("dry-run can_apply boolean"));
    let fingerprint = report["evidence_fingerprint"]
        .as_str()
        .expect("dry-run evidence fingerprint");

    cargo_bin_cmd!("exomonad")
        .args(["init", "--continue"])
        .env("HOME", home.path())
        .current_dir(project.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "persisted plan migration is required before continuation",
        ))
        .stderr(predicate::str::contains("--expected-fingerprint"));

    cargo_bin_cmd!("exomonad")
        .args([
            "plan",
            "reconcile",
            "--apply",
            "--reason",
            "Apply the verified TLPRFiled legacy completion migration",
            "--expected-fingerprint",
            fingerprint,
        ])
        .env("HOME", home.path())
        .current_dir(project.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("\"applied\": true"));

    assert_eq!(
        fs::read(&snapshot).expect("snapshot remains unchanged after migration"),
        before_snapshot
    );
    assert_eq!(
        fs::read(&candidate).expect("candidate remains unchanged after migration"),
        before_candidate
    );
}

/// The project-root Codex config an ExoMonad older than the per-agent layout
/// wrote for a Codex root agent, generated by the same renderer init uses today.
fn generated_root_codex_config() -> String {
    exomonad_core::codex_config::render_codex_config(
        "root",
        "tl",
        "# Root TL protocol\n\nRetired root protocol text.",
        None,
        &std::collections::HashMap::new(),
        std::path::Path::new("/usr/local/bin/exomonad"),
        std::path::Path::new("/tmp/exomonad-stale-root-project"),
    )
}

/// Minimal input also fails open when server is unreachable.
#[test]
fn test_hook_minimal_input_fails_open() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    cmd.args(["hook", "pre-tool-use"])
        .write_stdin(minimal_hook_json())
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""continue":true"#));

    Ok(())
}

/// Empty stdin still fails open (server gets empty body, returns error, client allows).
#[test]
fn test_hook_empty_stdin_fails_open() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    cmd.args(["hook", "pre-tool-use"])
        .write_stdin("")
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""continue":true"#));

    Ok(())
}

/// Invalid JSON still fails open.
#[test]
fn test_hook_invalid_json_fails_open() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    cmd.args(["hook", "pre-tool-use"])
        .write_stdin("not valid json")
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""continue":true"#));

    Ok(())
}

/// An OpenCode PreToolUse for an unknown non-MCP tool id fails closed at the
/// CLI boundary: exit 2 with a deny envelope naming the id and the table to
/// update. This must not depend on a reachable server, or a new built-in would
/// fail open exactly when it skips the role guardrails.
#[test]
fn test_opencode_unknown_tool_pre_tool_use_denies() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    // Exact v2 plugin payload shape from OPENCODE_PLUGIN_TS.
    cmd.args(["hook", "pre-tool-use", "--runtime", "opencode"])
        .write_stdin(
            r#"{"tool_name":"futuretool","session_id":"ses_opencode","call_id":"call-1","args":{}}"#,
        )
        .assert()
        .code(2)
        .stdout(predicate::str::contains(r#""permissionDecision":"deny""#))
        .stdout(predicate::str::contains("futuretool"))
        .stdout(predicate::str::contains("canonical_opencode_builtin"));

    Ok(())
}

/// Codex hooks fail open with Codex's no-op stdout shape.
#[test]
fn test_codex_hook_fails_open_when_server_unreachable() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    cmd.args(["hook", "pre-tool-use", "--runtime", "codex"])
        .write_stdin(r#"{"event":"pre-tool-use","tool":"bash","args":{"command":"ls"}}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("{}"));

    Ok(())
}

/// Different hook types all work as thin client.
#[test]
fn test_hook_other_event_types_fail_open() -> Result<(), Box<dyn std::error::Error>> {
    for event in &["post-tool-use", "stop", "session-end", "subagent-stop"] {
        let mut cmd = cargo_bin_cmd!("exomonad");
        cmd.args(["hook", event])
            .write_stdin(minimal_hook_json())
            .assert()
            .success()
            .stdout(predicate::str::contains(r#""continue":true"#));
    }

    Ok(())
}

/// Subcommand is required (no more Option<Commands> fallback).
#[test]
fn test_no_subcommand_shows_help() -> Result<(), Box<dyn std::error::Error>> {
    let mut cmd = cargo_bin_cmd!("exomonad");

    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("Usage"));

    Ok(())
}

#[test]
fn test_claude_model_list_includes_haiku_5_5_and_haiku_4_5(
) -> Result<(), Box<dyn std::error::Error>> {
    let output = cargo_bin_cmd!("exomonad")
        .args(["models", "claude"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let models = String::from_utf8(output)?;

    assert!(models.lines().any(|line| line == "claude-haiku-5-5"));
    assert!(models
        .lines()
        .any(|line| line == "claude-haiku-4-5-20251001"));

    Ok(())
}

#[test]
fn test_clean_help_exposes_safe_targeting_and_apply_flags() -> Result<(), Box<dyn std::error::Error>>
{
    let mut cmd = cargo_bin_cmd!("exomonad");

    let output = cmd
        .args(["clean", "--help"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let help = String::from_utf8(output)?;
    assert!(help.contains("--name <NAME>"));
    assert!(help.contains("--sweep"));
    assert!(help.contains("--apply"));
    assert!(help.contains("--reason <REASON>"));
    assert!(help.contains("--preserve-unique-commits"));
    assert!(help.contains("--allow-no-pr"));
    assert!(help.contains("--discard-dirty"));
    Ok(())
}

#[test]
fn test_clean_requires_a_target_before_contacting_server() {
    let mut cmd = cargo_bin_cmd!("exomonad");
    cmd.args(["clean"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid exomonad clean arguments"));
}

#[test]
fn test_clean_rejects_name_and_sweep_together() {
    let mut cmd = cargo_bin_cmd!("exomonad");
    cmd.args(["clean", "--name", "leaf", "--sweep"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

#[test]
fn test_record_plan_snapshot_cli_persists_stdin_identity() {
    let project = tempdir().expect("create temporary project");
    let accepted = br#"{"plan":{"leaves":[{"name":"waited"}]}}"#;
    let digest = format!("{:x}", Sha256::digest(accepted));

    cargo_bin_cmd!("exomonad")
        .args([
            "record-plan-snapshot",
            "--project-root",
            project.path().to_str().expect("temporary path is UTF-8"),
            "--expected-digest",
            &digest,
        ])
        .write_stdin(accepted)
        .assert()
        .success();

    assert_eq!(
        fs::read(project.path().join(".exo/tl-loop/plan.snapshot"))
            .expect("read persisted plan snapshot"),
        accepted
    );
    assert_eq!(
        fs::read_to_string(project.path().join(".exo/tl-loop/plan.snapshot.sha256"))
            .expect("read persisted plan digest"),
        format!("{digest}\n")
    );
    assert!(!project
        .path()
        .join(".exo/tl-loop/plan-transition.json")
        .exists());
}

#[test]
fn test_record_plan_snapshot_cli_rejects_prepared_recreate_journal() {
    let project = tempdir().expect("create temporary project");
    let state = project.path().join(".exo/tl-loop");
    fs::create_dir_all(&state).expect("create TL state directory");
    let journal = state.join("plan-transition.json");
    let prepared = br#"{"phase":"prepared","archive_name":"root.previous"}"#;
    fs::write(&journal, prepared).expect("prepare recreate journal");
    let accepted = br#"{"plan":{"leaves":[{"name":"late"}]}}"#;
    let digest = format!("{:x}", Sha256::digest(accepted));

    cargo_bin_cmd!("exomonad")
        .args([
            "record-plan-snapshot",
            "--project-root",
            project.path().to_str().expect("temporary path is UTF-8"),
            "--expected-digest",
            &digest,
        ])
        .write_stdin(accepted)
        .assert()
        .failure()
        .stderr(predicate::str::contains("plan transition is in progress"));

    assert_eq!(fs::read(journal).expect("read prepared journal"), prepared);
    assert!(!state.join("plan.snapshot").exists());
    assert!(!state.join("plan.snapshot.sha256").exists());
}
