//! exomonad: Rust host with embedded Haskell WASM plugin.
//!
//! This binary runs as a sidecar in each agent container, handling:
//! - Claude Code hooks via HTTP forwarding to the server
//! - MCP tools via WASM plugin (server-side)
//!
//! WASM plugins are loaded from file (server-side only).

mod app_state;
mod clean;
mod codex_model;
mod codex_prune_trust;
mod control;
mod control_cleanup;
mod control_gate;
mod control_plan;
mod control_read_model;
mod control_recovery;
mod control_task_budget;
mod dashboard;
#[cfg(debug_assertions)]
mod experiment_analysis;
#[cfg(debug_assertions)]
mod experiment_harness;
mod git_lock;
mod init;
mod logging;
mod logs;
mod mcp_stdio;
mod models;
mod new;
mod opencode_models;
mod plan;
mod revert;
mod serve;
mod stale_invocation;
mod uds_client;

use exomonad::config;
use urlencoding::encode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use exomonad_core::protocol::{Runtime as HookRuntime, ServiceRequest};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use exomonad_core::{
    codex_noop_envelope, format_codex_hook_response, normalize_codex_hook_payload,
    normalize_opencode_hook_payload, opencode_unknown_tool_deny, HookEnvelope, HookEventType,
};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tracing::warn;

fn shutdown_endpoint_path(workspace_control_plane: bool) -> &'static str {
    if workspace_control_plane {
        "/shutdown/workspace"
    } else {
        "/shutdown"
    }
}

// ============================================================================
// CLI Types
// ============================================================================

#[derive(Parser)]
#[command(name = "exomonad")]
#[command(about = "ExoMonad: Rust host with embedded Haskell WASM plugin for agent orchestration")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect or revise an active TL plan.
    Plan(plan::PlanArgs),

    /// Inspect or safely clean stale managed-agent resources through the server.
    Clean(clean::CleanArgs),

    /// Inventory and explicitly apply audited fresh-plan cleanup of obsolete
    /// branch evidence. Inventory is read-only; apply requires exact target
    /// ids, the current inventory fingerprint, and a reason.
    Cleanup(init::CleanupArgs),

    /// Inspect or explicitly recover a native Git index lock without a server.
    GitLock(git_lock::GitLockArgs),

    /// Inspect and reclaim historical ExoMonad Codex hook trust residue.
    ///
    /// A dry run by default: it lists the exact `[hooks.state]` keys whose
    /// ownership it can re-prove against an attested ExoMonad binary, and every
    /// entry it refuses to claim with the reason. Nothing is written without
    /// `--apply`. Never run from init or spawn.
    CodexPruneTrust(codex_prune_trust::CodexPruneTrustArgs),

    /// Handle a Claude Code hook event (thin HTTP client → server)
    Hook {
        /// The hook event type to handle
        #[arg(value_enum)]
        event: HookEventType,

        /// The runtime environment.
        #[arg(long, default_value = "claude")]
        runtime: HookRuntime,
    },

    /// Initialize tmux session for this project.
    ///
    /// Creates a new session if none exists, or attaches to existing.
    /// Session name is read from .exo/config.toml tmux_session field.
    Init {
        /// Optionally override session name (default: from config)
        #[arg(long)]
        session: Option<String>,
        /// Start a fresh run.
        #[arg(long)]
        start: bool,
        /// Continue the existing run while preserving durable state.
        #[arg(long = "continue")]
        continue_: bool,
        /// Delete existing session and create fresh.
        #[arg(long)]
        recreate: bool,
        /// Allow --recreate to archive an unanswered human gate.
        #[arg(long)]
        allow_pending_gate: bool,
        /// Confirm the displayed destructive --recreate plan.
        #[arg(long)]
        confirm_recreate: bool,
        /// Allow destroying protected approved and CI-green PRs.
        #[arg(long)]
        force_recreate: bool,
        /// Display the destructive --recreate plan without changing anything.
        #[arg(long)]
        recreate_dry_run: bool,
        /// Enable OpenRouter for LLM routing
        #[arg(long)]
        openrouter: bool,
        /// Set spawn agent type for workers/teammates. The worker effort level is
        /// inherited by forked TLs, leaves, ephemeral workers, and companions.
        #[arg(long)]
        worker: Option<String>,
        /// Model for spawned workers for any supported worker harness.
        #[arg(long)]
        worker_model: Option<String>,
        /// Effort inherited by forked TLs, leaves, ephemeral workers, and companions.
        /// For OpenCode this becomes the model's `--variant` when supported.
        #[arg(long, value_enum)]
        worker_effort_level: Option<config::EffortLevel>,
        /// Effort for automatically spawned reviewers: low, medium, high, xhigh, or max.
        /// CLI effort flags override config.toml.
        #[arg(long, value_enum)]
        reviewer_effort_level: Option<config::EffortLevel>,
        /// Set reviewer agent type (valid: claude|opencode|codex|shoal).
        /// Overrides [reviewer] in config.toml.
        #[arg(long)]
        reviewer: Option<String>,
        /// Model for the reviewer agent. Validated against the agent type.
        #[arg(long)]
        reviewer_model: Option<String>,
        /// Maximum reviewer rounds before a PR is escalated to Stuck.
        /// Overrides `.exo/review-policy.toml` for this initialized session.
        #[arg(long, value_parser = config::parse_positive_u32)]
        reviewer_max_rounds: Option<u32>,
        /// Enable additional human-readable tracing. Required structured
        /// telemetry is emitted regardless of this flag.
        #[arg(long)]
        verbose: bool,
        /// Skip TL controller preflight validation (for explicit recovery/debug use).
        #[arg(long)]
        skip_preflight: bool,
        /// Pin which git remote exomonad's PR/CI operations (file_pr, merge_pr,
        /// the Forgejo watcher, and push) use, for repos with more than one
        /// remote configured (e.g. a GitHub `origin` alongside a Forgejo
        /// remote). Must already exist (`git remote add <name> <url>` first).
        /// Persisted via `git config --local exomonad.remote <name>`, so it
        /// applies to this repo and every worktree spawned from it. Omit to
        /// keep today's behavior: auto-detect, preferring a remote named
        /// `origin`.
        #[arg(long)]
        set_git_remote: Option<String>,
        /// Clear all persisted inbox messages and metadata before starting.
        #[arg(long)]
        reset_inbox: bool,
        /// Explicitly import legacy sources before starting. Repeat as needed.
        #[arg(long = "import-legacy", value_name = "PATH")]
        import_legacy: Vec<PathBuf>,
        /// Inspect explicit legacy sources without writing atlas.db.
        #[arg(long)]
        import_legacy_dry_run: bool,
        /// Back up and move aside a stale ExoMonad-generated project-root
        /// `.codex/config.toml` left by an ExoMonad older than this one. Without
        /// this flag, init refuses to start while that file is present, because
        /// Codex applies it to every session opened in the project.
        #[arg(long = "retire-stale-codex-root-config")]
        retire_stale_codex_root_config: bool,
    },

    /// Persist accepted recreate plan bytes supplied on stdin.
    RecordPlanSnapshot {
        /// Project whose plan identity is being recorded.
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        /// SHA-256 digest of the exact bytes supplied on stdin.
        #[arg(long)]
        expected_digest: String,
    },

    /// Initialize a new exomonad project in the current directory.
    /// Creates .exo/config.toml, .gitignore entries, copies WASM, and rules template.
    New {
        /// Project name (unused, reserved for future)
        #[arg(long)]
        name: Option<String>,
        /// Maximum review rounds before a PR is escalated to Stuck (default: 5)
        #[arg(long)]
        reviewer_max_rounds: Option<u32>,
        /// Back up and move aside a stale ExoMonad-generated project-root
        /// `.codex/config.toml` left by an ExoMonad older than this one. Without
        /// this flag, new refuses to scaffold while that file is present,
        /// because Codex applies it to every session opened in the project.
        #[arg(long = "retire-stale-codex-root-config")]
        retire_stale_codex_root_config: bool,
    },

    /// Recompile WASM plugin from Haskell source
    Recompile {
        /// WASM package to build (default: from config wasm_name, usually "devswarm")
        #[arg(long)]
        role: Option<String>,
    },

    /// Import legacy or immutable session logs into the rebuildable analysis store
    Logs {
        #[command(subcommand)]
        command: LogsCommands,
    },

    /// Run MCP server on Unix domain socket (.exo/server.sock)
    ///
    /// Loads WASM from file path (not embedded) with hot reload on change.
    Serve {
        /// Run the deterministic TL autonomy benchmark without Forgejo.
        #[cfg(debug_assertions)]
        #[arg(long)]
        mock_watcher: bool,
    },

    /// Run stdio MCP proxy (stdin/stdout ↔ UDS server)
    McpStdio {
        /// Agent role (e.g., "tl", "dev", "worker")
        #[arg(long)]
        role: String,
        /// Agent name (e.g., "root", "feature-impl")
        #[arg(long)]
        name: String,
    },

    /// Show the live Forgejo and agent watcher dashboard
    Watch {
        /// Refresh interval in seconds
        #[arg(long, default_value_t = 5)]
        interval: u64,
    },

    /// Reply to a UI request
    Reply {
        /// Request ID
        #[arg(long)]
        id: String,

        /// JSON payload
        #[arg(long)]
        payload: Option<String>,

        /// Cancel the request
        #[arg(long)]
        cancel: bool,
    },

    /// List available models per agent harness.
    Models {
        /// Harness: opencode, claude, or codex. Omit for all.
        #[arg(value_name = "HARNESS")]
        harness: Option<String>,
        /// Provider filter (opencode only). E.g. "anthropic", "openai".
        #[arg(value_name = "PROVIDER")]
        provider: Option<String>,
    },

    /// Undo workspace files created by exomonad init
    Revert {
        /// Also kill the configured tmux session
        #[arg(long)]
        kill_session: bool,
    },

    /// Reload WASM plugins (clears plugin cache, next call loads fresh from disk)
    Reload,

    /// Gracefully shut down the running server; this does not stop agent panes.
    Shutdown {
        /// Also stop the verified root/shared-TL controller pane. Independent worker panes are preserved.
        #[arg(long)]
        workspace: bool,
    },
}

#[derive(Subcommand)]
enum LogsCommands {
    /// Import explicit source paths without modifying the source files
    Import {
        /// Source file or directory. May be repeated.
        #[arg(long, value_name = "PATH", required = true)]
        source: Vec<PathBuf>,
        /// Input format: auto, jsonl, json, sqlite, or text.
        #[arg(long, default_value = "auto")]
        format: String,
        /// Inspect sources and report counts without writing atlas.db.
        #[arg(long)]
        dry_run: bool,
        /// Rebuild all derived rows from the selected sources.
        #[arg(long)]
        rebuild: bool,
        /// Import quarantined worktree residue, which is excluded by default.
        #[arg(long)]
        include_quarantined: bool,
    },
    /// Drop closed immutable ledger segments according to local retention.
    DropSegments {
        /// Drop segments older than this many seconds.
        #[arg(long, default_value_t = 2_592_000)]
        older_than_seconds: u64,
        /// Report fingerprints without deleting any segment.
        #[arg(long)]
        dry_run: bool,
    },
    /// Compile a shareable aggregate/sample artifact from the local L2 store.
    Export {
        /// Shareable export mode. Only aggregate is permitted.
        #[arg(long, default_value = "aggregate")]
        mode: String,
        /// Output directory for analysis.json, manifest.json, and privacy-report.json.
        #[arg(long, default_value = ".exo/analysis/export")]
        output: PathBuf,
    },
    /// Run local detectors, incidents, adjudication, and the measurement gate.
    Measure {
        /// Explicit preregistration manifest for a controlled contrast.
        #[arg(long)]
        preregistration: Option<PathBuf>,
        /// Output directory for local measurement artifacts.
        #[arg(long, default_value = ".exo/analysis/measurement")]
        output: PathBuf,
        /// Refuse success unless the measurement-ready gate passes.
        #[arg(long)]
        require_ready: bool,
        /// Local judge model/coder; repeat for independent judges.
        #[arg(long = "judge-model")]
        judge_models: Vec<String>,
        /// JSON file containing independent per-judge labels for the sampled signals.
        #[arg(long)]
        labels: Option<PathBuf>,
    },
}

// Main
// ============================================================================

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let config = config::Config::discover().unwrap_or_else(|e| {
        eprintln!("[exomonad] No config found, using defaults: {e}");
        config::Config::default()
    });

    let agent_id = std::env::var("EXOMONAD_AGENT_ID").unwrap_or_else(|_| "root".to_string());
    let service_name = format!("exomonad/{}", agent_id);
    let _guard = match &cli.command {
        Commands::McpStdio { role, name } => {
            logging::init_mcp_stdio(config.otlp_endpoint.as_deref(), &service_name, role, name)
        }
        _ => logging::init(config.otlp_endpoint.as_deref(), &service_name),
    };

    match cli.command {
        Commands::McpStdio { ref role, ref name } => {
            return mcp_stdio::run(role, name).await;
        }

        Commands::Recompile { ref role } => {
            let role_str = role.as_deref().unwrap_or(&config.wasm_name);
            let project_dir = if config.project_dir.is_absolute() {
                config.project_dir.clone()
            } else {
                std::env::current_dir()?.join(&config.project_dir)
            };
            return exomonad::recompile::run_recompile(
                role_str,
                &project_dir,
                config.flake_ref.as_deref(),
            )
            .await;
        }

        Commands::Logs {
            command:
                LogsCommands::Import {
                    source,
                    format,
                    dry_run,
                    rebuild,
                    include_quarantined,
                },
        } => {
            let project_dir = if config.project_dir.is_absolute() {
                config.project_dir.clone()
            } else {
                std::env::current_dir()?.join(&config.project_dir)
            };
            return logs::run(
                &project_dir,
                source,
                format,
                dry_run,
                rebuild,
                include_quarantined,
            );
        }

        Commands::Logs {
            command:
                LogsCommands::DropSegments {
                    older_than_seconds,
                    dry_run,
                },
        } => {
            let project_dir = if config.project_dir.is_absolute() {
                config.project_dir.clone()
            } else {
                std::env::current_dir()?.join(&config.project_dir)
            };
            return logs::drop_segments(&project_dir, older_than_seconds, dry_run);
        }

        Commands::Logs {
            command: LogsCommands::Export { mode, output },
        } => {
            let project_dir = if config.project_dir.is_absolute() {
                config.project_dir.clone()
            } else {
                std::env::current_dir()?.join(&config.project_dir)
            };
            return logs::export(&project_dir, mode, output);
        }

        Commands::Logs {
            command:
                LogsCommands::Measure {
                    preregistration,
                    output,
                    require_ready,
                    judge_models,
                    labels,
                },
        } => {
            let project_dir = if config.project_dir.is_absolute() {
                config.project_dir.clone()
            } else {
                std::env::current_dir()?.join(&config.project_dir)
            };
            return logs::measure(
                &project_dir,
                preregistration,
                output,
                require_ready,
                judge_models,
                labels,
            );
        }

        Commands::Serve {
            #[cfg(debug_assertions)]
            mock_watcher,
        } => {
            #[cfg(debug_assertions)]
            if mock_watcher {
                return experiment_harness::run(&config).await;
            }
            return serve::run(&config).await;
        }

        Commands::Watch { interval } => {
            return dashboard::run(&config, Duration::from_secs(interval.max(1))).await;
        }

        Commands::Hook { event, runtime } => {
            let fail_open_stdout = || match runtime {
                HookRuntime::Codex => codex_noop_envelope().stdout,
                _ => r#"{"continue":true}"#.to_string(),
            };

            let mut path = format!("/hook?event={}&runtime={}", event, runtime);
            if let Ok(agent_id) = std::env::var("EXOMONAD_AGENT_ID") {
                path.push_str(&format!("&agent_id={}", encode(&agent_id)));
            }
            if let Ok(session_id) = std::env::var("EXOMONAD_SESSION_ID") {
                path.push_str(&format!("&session_id={}", encode(&session_id)));
            }
            if let Ok(role) = std::env::var("EXOMONAD_ROLE") {
                path.push_str(&format!("&role={}", encode(&role)));
            }
            if let Ok(chainlink_db) = std::env::var("CHAINLINK_DB") {
                path.push_str(&format!("&chainlink_db={}", encode(&chainlink_db)));
            }

            let mut body = String::new();
            use std::io::Read;
            std::io::stdin().read_to_string(&mut body)?;

            let json_body: serde_json::Value = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = %e, body_len = body.len(), "Hook body is not valid JSON, using empty object");
                    serde_json::json!({})
                }
            };

            // Consume this invocation's harness-owned usage before any server
            // lookup, so a stop still records it while the server is down. The
            // env var names the invocation-owned file; it is absent for agents
            // that were not launched by this host.
            if event == HookEventType::Stop {
                if let Ok(usage_path) = std::env::var("EXOMONAD_INVOCATION_USAGE_FILE") {
                    if !usage_path.trim().is_empty() {
                        if let Err(error) =
                            exomonad_core::services::agent_control::record_hook_usage(
                                runtime,
                                &json_body,
                                std::path::Path::new(&usage_path),
                            )
                        {
                            warn!(%error, "Did not record per-invocation usage from hook payload");
                        }
                    }
                }
            }

            // Fail closed before looking for a server: an unknown OpenCode tool
            // id must never pass just because the guardrail server is absent.
            if runtime == HookRuntime::OpenCode {
                if let Some(deny) = opencode_unknown_tool_deny(event, &json_body) {
                    print!("{}", deny.stdout);
                    std::process::exit(deny.exit_code);
                }
            }

            let is_root_session_start =
                event == HookEventType::SessionStart && std::env::var("EXOMONAD_AGENT_ID").is_err();

            let socket = if is_root_session_start {
                let start = Instant::now();
                let timeout_dur = Duration::from_secs(5);
                let mut found = None;
                while start.elapsed() < timeout_dur {
                    if let Ok(s) = uds_client::find_server_socket() {
                        found = Some(s);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                match found {
                    Some(s) => s,
                    None => {
                        println!("{}", fail_open_stdout());
                        return Ok(());
                    }
                }
            } else {
                match uds_client::find_server_socket() {
                    Ok(s) => s,
                    Err(_) => {
                        println!("{}", fail_open_stdout());
                        return Ok(());
                    }
                }
            };

            let client = uds_client::ServerClient::new(socket);
            let json_body = match runtime {
                HookRuntime::Codex => normalize_codex_hook_payload(event, json_body),
                HookRuntime::OpenCode => normalize_opencode_hook_payload(event, json_body),
                _ => json_body,
            };

            match client
                .post_json::<serde_json::Value, HookEnvelope>(&path, &json_body)
                .await
            {
                Ok(mut resp) => {
                    if runtime == HookRuntime::Codex {
                        resp = format_codex_hook_response(event, resp);
                    }
                    print!("{}", resp.stdout);
                    if resp.exit_code != 0 {
                        std::process::exit(resp.exit_code);
                    }
                }
                Err(_) => println!("{}", fail_open_stdout()),
            }
        }

        Commands::Clean(args) => {
            return clean::run(args).await;
        }

        Commands::GitLock(args) => {
            return git_lock::run(args);
        }

        Commands::Plan(args) => {
            return plan::run(args).await;
        }

        Commands::Cleanup(args) => {
            return init::run_cleanup(args).await;
        }

        Commands::CodexPruneTrust(args) => {
            return codex_prune_trust::run(args);
        }

        Commands::Init {
            session,
            start,
            continue_,
            recreate,
            allow_pending_gate,
            confirm_recreate,
            force_recreate,
            recreate_dry_run,
            openrouter,
            worker,
            worker_model,
            worker_effort_level,
            reviewer_effort_level,
            reviewer,
            reviewer_model,
            reviewer_max_rounds,
            verbose,
            skip_preflight,
            set_git_remote,
            reset_inbox,
            import_legacy,
            import_legacy_dry_run,
            retire_stale_codex_root_config,
        } => {
            let mode = init::SessionMode::resolve(start, continue_, recreate)?;
            if let Err(e) = init::run(
                session,
                mode,
                allow_pending_gate,
                confirm_recreate,
                force_recreate,
                recreate_dry_run,
                openrouter,
                worker,
                worker_model,
                worker_effort_level,
                reviewer_effort_level,
                reviewer,
                reviewer_model,
                reviewer_max_rounds,
                verbose,
                skip_preflight,
                set_git_remote,
                reset_inbox,
                import_legacy,
                import_legacy_dry_run,
                retire_stale_codex_root_config,
            )
            .await
            {
                tracing::error!(error = %e, "exomonad init failed: {:#}", e);
                return Err(e);
            }
        }

        Commands::RecordPlanSnapshot {
            project_root,
            expected_digest,
        } => {
            return init::record_plan_snapshot_from_stdin(&project_root, &expected_digest);
        }

        Commands::New {
            name,
            reviewer_max_rounds,
            retire_stale_codex_root_config,
        } => {
            new::run(name, reviewer_max_rounds, retire_stale_codex_root_config).await?;
        }

        Commands::Reply {
            id,
            payload,
            cancel,
        } => {
            let socket_path = std::env::var("EXOMONAD_CONTROL_SOCKET")
                .unwrap_or_else(|_| ".exo/sockets/control.sock".to_string());
            let mut stream = UnixStream::connect(&socket_path).await?;

            let parsed_payload = match payload {
                Some(p) => Some(serde_json::from_str(&p).context("Invalid JSON in --payload")?),
                None => None,
            };
            let request = ServiceRequest::UserInteraction {
                request_id: id,
                payload: parsed_payload,
                cancel,
            };

            let mut json = serde_json::to_vec(&request)?;
            json.push(b'\n');
            stream.write_all(&json).await?;
        }

        Commands::Revert { kill_session } => {
            return revert::run(&config, kill_session).await;
        }

        Commands::Reload => {
            let socket = uds_client::find_server_socket().context("Cannot find server socket.")?;
            let client = uds_client::ServerClient::new(socket);
            let resp: serde_json::Value =
                client.post_json("/reload", &serde_json::json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }

        Commands::Models { harness, provider } => {
            return models::run(harness, provider).await;
        }

        Commands::Shutdown { workspace } => {
            let socket = uds_client::find_server_socket().context("Cannot find server socket.")?;
            println!("Socket: {}", socket.display());

            // Read and validate PID file
            let pid_path = socket.parent().unwrap().join("server.pid");
            match std::fs::read_to_string(&pid_path) {
                Ok(content) => {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) {
                        if let Some(pid) = parsed.get("pid").and_then(|v| v.as_u64()) {
                            use nix::sys::signal;
                            use nix::unistd::Pid;
                            let alive = signal::kill(Pid::from_raw(pid as i32), None).is_ok();
                            println!(
                                "PID: {} ({})",
                                pid,
                                if alive { "running" } else { "not running" }
                            );
                            if !alive {
                                eprintln!(
                                    "Warning: server process {} is not running. Stale socket?",
                                    pid
                                );
                            }
                        }
                    }
                }
                Err(_) => {
                    eprintln!("Warning: no server.pid found at {}", pid_path.display());
                }
            }

            let client = uds_client::ServerClient::new(socket);
            println!("Connecting...");
            let path = shutdown_endpoint_path(workspace);
            let response = client
                .post_json::<serde_json::Value, serde_json::Value>(path, &serde_json::json!({}))
                .await
                .with_context(|| format!("Shutdown request failed for {path}"))?;
            println!("Shutdown acknowledged: {}", response);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{shutdown_endpoint_path, Cli, Commands};
    use clap::Parser;

    #[test]
    fn shutdown_defaults_to_server_only_and_workspace_mode_is_explicit() {
        assert_eq!(shutdown_endpoint_path(false), "/shutdown");
        assert_eq!(shutdown_endpoint_path(true), "/shutdown/workspace");
    }

    #[test]
    fn shutdown_cli_flag_is_explicit_and_defaults_to_server_only() {
        let default = Cli::try_parse_from(["exomonad", "shutdown"]).unwrap();
        assert!(matches!(
            default.command,
            Commands::Shutdown { workspace: false }
        ));

        let workspace = Cli::try_parse_from(["exomonad", "shutdown", "--workspace"]).unwrap();
        assert!(matches!(
            workspace.command,
            Commands::Shutdown { workspace: true }
        ));
    }
}
