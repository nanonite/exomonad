//! Audited recovery of ordered controller invocations whose recorded process
//! is provably gone while the project's tmux server is provably absent.
//!
//! A `running` invocation record is not proof that its process still exists.
//! Recovery therefore requires all of the following independent evidence:
//!
//! * the project's tmux server is positively absent (not an inaccessible or
//!   permission-denied socket),
//! * the recorded process identity proves the PID is gone or now belongs to a
//!   different process (start-time ticks and boot id, so PID reuse and reboot
//!   are distinguished), and
//! * no independent worker or pane observation shows the invocation live.
//!
//! Recovery never rewrites the historical `invocation.json`. It appends one
//! immutable audit record containing the evidence and the before/after bytes
//! hash of the invocation record, and only then treats the invocation as not
//! live. Every unprovable case keeps the existing gate and names exactly what
//! was unprovable.

use anyhow::{Context, Result};
use exomonad_core::services::agent_control::invocation::{
    current_boot_id, InvocationProcessIdentity, InvocationRecord,
};
use exomonad_core::services::tmux_ipc::{
    probe_tmux_server_availability, read_process_start_ticks_if_present, TmuxServerAvailability,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tracing::info;

/// One tmux availability observation used by the decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TmuxObservation {
    Absent { detail: String },
    Running { detail: String },
    Inaccessible { detail: String },
}

/// One recorded-process observation used by the decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcessObservation {
    /// The recorded PID exists and its start time matches the record.
    Live { observed_start_ticks: u64 },
    /// The recorded PID no longer exists, or the machine rebooted since.
    Dead { detail: String },
    /// The PID exists but its start time differs: it is a different process.
    DifferentProcess { observed_start_ticks: u64 },
    /// The process cannot be inspected, so no death is inferred.
    Unprovable { detail: String },
}

/// Injectable observations. `system` probes `/proc` and the configured tmux
/// socket; tests substitute one or both observations so every branch is
/// deterministic and independent of any live tmux server.
#[derive(Debug, Clone, Default)]
pub(crate) struct LivenessProbe {
    pub tmux: Option<TmuxObservation>,
    pub process: Option<ProcessObservation>,
    pub independent_liveness: Option<String>,
}

impl LivenessProbe {
    pub(crate) fn system() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn stubbed(
        tmux: TmuxObservation,
        process: ProcessObservation,
        independent_liveness: Option<String>,
    ) -> Self {
        Self {
            tmux: Some(tmux),
            process: Some(process),
            independent_liveness,
        }
    }

    async fn observe_tmux(&self) -> TmuxObservation {
        if let Some(observation) = self.tmux.clone() {
            return observation;
        }
        match probe_tmux_server_availability().await {
            TmuxServerAvailability::Running { pid } => TmuxObservation::Running {
                detail: format!("tmux server PID {pid} is running"),
            },
            TmuxServerAvailability::Absent { detail } => TmuxObservation::Absent { detail },
            TmuxServerAvailability::Inaccessible { detail } => {
                TmuxObservation::Inaccessible { detail }
            }
        }
    }

    async fn observe_process(&self, identity: &InvocationProcessIdentity) -> ProcessObservation {
        if let Some(observation) = self.process.clone() {
            return observation;
        }
        probe_recorded_process(identity).await
    }
}

type StartTicksFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<u64>>> + Send>>;
type StartTicksReader = Box<dyn Fn(u32) -> StartTicksFuture + Send + Sync>;
type BootIdReader = Box<dyn Fn() -> Option<String> + Send + Sync>;

/// The two host facts that prove a recorded process identity. The production
/// instance reads `/proc`; tests inject them so the death-proof logic is
/// exercised without inspecting another process's real `/proc` entry. There is
/// no heuristic here: the decision below is unchanged.
struct ProcessEnvironment {
    boot_id: BootIdReader,
    start_ticks: StartTicksReader,
}

impl ProcessEnvironment {
    fn system() -> Self {
        Self {
            boot_id: Box::new(current_boot_id),
            start_ticks: Box::new(|pid| Box::pin(read_process_start_ticks_if_present(pid))),
        }
    }
}

#[cfg(test)]
impl ProcessEnvironment {
    fn stubbed<F>(boot_id: Option<String>, start_ticks: F) -> Self
    where
        F: Fn(u32) -> Result<Option<u64>> + Send + Sync + 'static,
    {
        Self {
            boot_id: Box::new(move || boot_id.clone()),
            start_ticks: Box::new(move |pid| {
                let observed = start_ticks(pid);
                Box::pin(async move { observed })
            }),
        }
    }
}

async fn probe_recorded_process(identity: &InvocationProcessIdentity) -> ProcessObservation {
    probe_recorded_process_with(identity, &ProcessEnvironment::system()).await
}

async fn probe_recorded_process_with(
    identity: &InvocationProcessIdentity,
    environment: &ProcessEnvironment,
) -> ProcessObservation {
    if identity.pid == 0 || identity.start_ticks == 0 {
        return ProcessObservation::Unprovable {
            detail: "recorded PID or start time is zero".to_owned(),
        };
    }
    let current_boot = (environment.boot_id)();
    let boot_scoped = match (identity.boot_id.as_deref(), current_boot.as_deref()) {
        (Some(recorded), Some(current)) if recorded != current => {
            // The recorded process cannot exist in this boot.
            return ProcessObservation::Dead {
                detail: format!(
                    "recorded process belongs to boot {recorded}, current boot is {current}"
                ),
            };
        }
        (Some(_), Some(_)) => true,
        _ => false,
    };
    match (environment.start_ticks)(identity.pid).await {
        Ok(Some(observed)) if observed == identity.start_ticks => ProcessObservation::Live {
            observed_start_ticks: observed,
        },
        Ok(Some(observed)) => ProcessObservation::DifferentProcess {
            observed_start_ticks: observed,
        },
        // A PID that is absent is proof only when the observation is scoped to
        // the same boot the record was written in. Without that scope, an
        // absent PID may be /proc visibility rather than a dead process.
        Ok(None) if boot_scoped => ProcessObservation::Dead {
            detail: format!(
                "PID {} is absent from /proc on the recorded boot",
                identity.pid
            ),
        },
        Ok(None) => ProcessObservation::Unprovable {
            detail: format!(
                "PID {} is absent but the record has no matching boot id to scope the absence",
                identity.pid
            ),
        },
        Err(error) => ProcessObservation::Unprovable {
            detail: format!("PID {} could not be inspected: {error}", identity.pid),
        },
    }
}

/// The result of reconciling one recorded-live invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvocationLiveness {
    /// The record is absent or terminal; it was never a gate.
    NotLive,
    /// Keep the existing gate. The reason names what was unprovable or live.
    Live { reason: String },
    /// Every required observation proves the invocation stale.
    Stale { evidence: StaleInvocationEvidence },
}

/// Everything the plan and the audit record need to describe one recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StaleInvocationEvidence {
    pub agent_name: String,
    pub invocation_id: String,
    pub generation: u64,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub invocation_sha256: String,
    pub tmux_detail: String,
    pub process_outcome: String,
    pub process_pid: u32,
    pub process_start_ticks: u64,
    pub process_boot_id: Option<String>,
    pub observed_start_ticks: Option<u64>,
    pub observed_boot_id: Option<String>,
    pub independent_liveness: String,
}

impl StaleInvocationEvidence {
    pub(crate) fn summary(&self) -> String {
        format!(
            "stale invocation {} recovered ({}, tmux server absent: {})",
            self.invocation_id, self.process_outcome, self.tmux_detail
        )
    }
}

/// Classify one recorded-live invocation. Never mutates the record.
pub(crate) async fn classify_live_invocation(
    agent_dir: &Path,
    agent_name: &str,
    record: &InvocationRecord,
    probe: &LivenessProbe,
) -> Result<InvocationLiveness> {
    if !record.is_live() {
        return Ok(InvocationLiveness::NotLive);
    }
    let invocation_id = record.invocation_id.as_str();
    let Some(process) = record.process.as_ref() else {
        return Ok(InvocationLiveness::Live {
            reason: format!(
                "live ordered controller invocation {invocation_id} has no recorded process \
                 identity (pid/start ticks absent); liveness is unprovable"
            ),
        });
    };
    if let Some(evidence) = probe.independent_liveness.as_deref() {
        return Ok(InvocationLiveness::Live {
            reason: format!(
                "live ordered controller invocation {invocation_id} is still supported by \
                 independent worker/pane evidence: {evidence}"
            ),
        });
    }
    let tmux = probe.observe_tmux().await;
    let tmux_detail = match tmux {
        TmuxObservation::Absent { detail } => detail,
        TmuxObservation::Running { detail } => {
            return Ok(InvocationLiveness::Live {
                reason: format!(
                    "live ordered controller invocation {invocation_id} gated: tmux server is \
                     running ({detail}), so absence is not established"
                ),
            });
        }
        TmuxObservation::Inaccessible { detail } => {
            return Ok(InvocationLiveness::Live {
                reason: format!(
                    "live ordered controller invocation {invocation_id} gated: tmux server \
                     absence is unprovable ({detail})"
                ),
            });
        }
    };
    let observation = probe.observe_process(process).await;
    let (process_outcome, observed_start_ticks) = match observation {
        ProcessObservation::Live {
            observed_start_ticks,
        } => {
            return Ok(InvocationLiveness::Live {
                reason: format!(
                    "live ordered controller invocation {invocation_id} gated: recorded process \
                     PID {} (start ticks {observed_start_ticks}) is still running",
                    process.pid
                ),
            });
        }
        ProcessObservation::Unprovable { detail } => {
            return Ok(InvocationLiveness::Live {
                reason: format!(
                    "live ordered controller invocation {invocation_id} gated: recorded process \
                     PID {} liveness is unprovable ({detail})",
                    process.pid
                ),
            });
        }
        ProcessObservation::Dead { detail } => (
            format!("process PID {} is dead: {detail}", process.pid),
            None,
        ),
        ProcessObservation::DifferentProcess {
            observed_start_ticks,
        } => (
            format!(
                "recorded PID {} now belongs to a different process (start ticks \
                 {} != {})",
                process.pid, observed_start_ticks, process.start_ticks
            ),
            Some(observed_start_ticks),
        ),
    };
    let invocation_sha256 = invocation_file_sha256(agent_dir)?;
    let evidence = StaleInvocationEvidence {
        agent_name: agent_name.to_owned(),
        invocation_id: record.invocation_id.clone(),
        generation: record.generation,
        branch: record.branch.clone(),
        worktree: record.worktree.clone(),
        invocation_sha256,
        tmux_detail,
        process_outcome,
        process_pid: process.pid,
        process_start_ticks: process.start_ticks,
        process_boot_id: process.boot_id.clone(),
        observed_start_ticks,
        observed_boot_id: current_boot_id(),
        independent_liveness: "none".to_owned(),
    };
    Ok(InvocationLiveness::Stale { evidence })
}

/// Hash the durable invocation bytes. Recovery never changes them; the hash
/// proves that across the plan/apply boundary.
pub(crate) fn invocation_file_sha256(agent_dir: &Path) -> Result<String> {
    let path = agent_dir.join("invocation.json");
    let bytes = std::fs::read(&path)
        .with_context(|| format!("read invocation bytes {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn recovery_directory(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/invocation-recovery")
}

fn safe_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn recovery_record_path(project_dir: &Path, evidence: &StaleInvocationEvidence) -> PathBuf {
    recovery_directory(project_dir).join(format!(
        "{}-{}.json",
        safe_component(&evidence.agent_name),
        safe_component(&evidence.invocation_id)
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StaleInvocationRecoveryRecord {
    schema_version: u32,
    recorded_at: u64,
    actor: String,
    action: String,
    agent: String,
    invocation_id: String,
    generation: u64,
    branch: Option<String>,
    worktree: Option<String>,
    recovered_status_before: String,
    recovered_status_after: String,
    evidence: StaleInvocationRecoveryEvidence,
    invocation_before_sha256: String,
    invocation_after_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StaleInvocationRecoveryEvidence {
    tmux_server: String,
    recorded_process_pid: u32,
    recorded_process_start_ticks: u64,
    recorded_process_boot_id: Option<String>,
    process_outcome: String,
    observed_process_start_ticks: Option<u64>,
    observed_boot_id: Option<String>,
    independent_liveness: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecoveryAppend {
    Appended,
    AlreadyRecorded,
}

/// Append one immutable recovery record. Idempotent for the same invocation
/// and evidence; a conflicting existing record fails closed.
pub(crate) async fn append_stale_invocation_recovery(
    project_dir: &Path,
    evidence: &StaleInvocationEvidence,
) -> Result<RecoveryAppend> {
    append_stale_invocation_recovery_as(
        project_dir,
        evidence,
        &format!("exomonad init --recreate (pid {})", std::process::id()),
    )
    .await
}

/// Append one immutable recovery record with an explicit audit actor. The
/// caller owns the operation that justified the recovery, so the record names
/// it instead of pretending every recovery came from recreate.
pub(crate) async fn append_stale_invocation_recovery_as(
    project_dir: &Path,
    evidence: &StaleInvocationEvidence,
    actor: &str,
) -> Result<RecoveryAppend> {
    use std::io::Write as _;

    let agent_dir = project_dir.join(".exo/agents").join(&evidence.agent_name);
    let before = std::fs::read(agent_dir.join("invocation.json"))
        .with_context(|| format!("read {} invocation bytes", evidence.agent_name))?;
    let before_sha256 = sha256_hex(&before);
    if !evidence.invocation_sha256.is_empty() && before_sha256 != evidence.invocation_sha256 {
        anyhow::bail!(
            "the invocation record for {} changed after the stale decision was made",
            evidence.agent_name
        );
    }
    let again = std::fs::read(agent_dir.join("invocation.json"))
        .with_context(|| format!("re-read {} invocation bytes", evidence.agent_name))?;
    let after_sha256 = sha256_hex(&again);
    if after_sha256 != before_sha256 {
        anyhow::bail!(
            "the invocation record for {} changed while its recovery was being recorded",
            evidence.agent_name
        );
    }

    let directory = recovery_directory(project_dir);
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let final_path = recovery_record_path(project_dir, evidence);
    if final_path.exists() {
        return reconcile_existing_record(&final_path, evidence);
    }

    let record = StaleInvocationRecoveryRecord {
        schema_version: 1,
        recorded_at: unix_timestamp(),
        actor: actor.to_owned(),
        action: "reclassified_stale_invocation".to_owned(),
        agent: evidence.agent_name.clone(),
        invocation_id: evidence.invocation_id.clone(),
        generation: evidence.generation,
        branch: evidence.branch.clone(),
        worktree: evidence.worktree.clone(),
        recovered_status_before: "running".to_owned(),
        recovered_status_after: "stale".to_owned(),
        evidence: StaleInvocationRecoveryEvidence {
            tmux_server: evidence.tmux_detail.clone(),
            recorded_process_pid: evidence.process_pid,
            recorded_process_start_ticks: evidence.process_start_ticks,
            recorded_process_boot_id: evidence.process_boot_id.clone(),
            process_outcome: evidence.process_outcome.clone(),
            observed_process_start_ticks: evidence.observed_start_ticks,
            observed_boot_id: evidence.observed_boot_id.clone(),
            independent_liveness: evidence.independent_liveness.clone(),
        },
        invocation_before_sha256: before_sha256,
        invocation_after_sha256: after_sha256,
    };
    let json = serde_json::to_vec_pretty(&record)?;
    let temporary = directory.join(format!(
        ".{}-{}.tmp",
        safe_component(&evidence.agent_name),
        uuid::Uuid::new_v4()
    ));
    {
        let mut file = std::fs::File::create(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        file.write_all(&json)
            .with_context(|| format!("write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", temporary.display()))?;
    }
    match std::fs::hard_link(&temporary, &final_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&temporary);
            info!(
                agent = %evidence.agent_name,
                invocation_id = %evidence.invocation_id,
                record = %final_path.display(),
                "Recorded audited stale invocation recovery"
            );
            Ok(RecoveryAppend::Appended)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&temporary);
            reconcile_existing_record(&final_path, evidence)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error).with_context(|| format!("publish {}", final_path.display()))
        }
    }
}

fn reconcile_existing_record(
    path: &Path,
    evidence: &StaleInvocationEvidence,
) -> Result<RecoveryAppend> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let record: StaleInvocationRecoveryRecord = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse existing recovery record {}", path.display()))?;
    if record.invocation_id == evidence.invocation_id
        && record.invocation_before_sha256 == evidence.invocation_sha256
    {
        return Ok(RecoveryAppend::AlreadyRecorded);
    }
    anyhow::bail!(
        "a different stale-invocation recovery record already exists at {}",
        path.display()
    )
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use exomonad_core::services::agent_control::invocation::current_boot_id;
    use exomonad_core::services::tmux_ipc::read_process_start_ticks_if_present;

    fn identity(pid: u32, start_ticks: u64, boot_id: Option<&str>) -> InvocationProcessIdentity {
        InvocationProcessIdentity {
            pid,
            start_ticks,
            boot_id: boot_id.map(str::to_owned),
        }
    }

    fn stubbed_environment(
        boot_id: Option<&str>,
        observed: Result<Option<u64>, &'static str>,
    ) -> ProcessEnvironment {
        ProcessEnvironment::stubbed(boot_id.map(str::to_owned), move |_pid| match &observed {
            Ok(value) => Ok(*value),
            Err(message) => Err(anyhow::anyhow!(*message)),
        })
    }

    #[tokio::test]
    async fn stale_invocation_probe_same_pid_same_start_ticks_is_live() {
        let environment = stubbed_environment(Some("boot-a"), Ok(Some(77)));

        let observation =
            probe_recorded_process_with(&identity(4242, 77, Some("boot-a")), &environment).await;

        assert_eq!(
            observation,
            ProcessObservation::Live {
                observed_start_ticks: 77,
            }
        );
    }

    #[tokio::test]
    async fn stale_invocation_probe_same_pid_different_start_ticks_is_different_process() {
        let environment = stubbed_environment(Some("boot-a"), Ok(Some(99)));

        let observation =
            probe_recorded_process_with(&identity(4242, 77, Some("boot-a")), &environment).await;

        assert_eq!(
            observation,
            ProcessObservation::DifferentProcess {
                observed_start_ticks: 99,
            }
        );
    }

    #[tokio::test]
    async fn stale_invocation_probe_absent_pid_on_recorded_boot_is_dead() {
        let environment = stubbed_environment(Some("boot-a"), Ok(None));

        let observation =
            probe_recorded_process_with(&identity(4242, 77, Some("boot-a")), &environment).await;

        match observation {
            ProcessObservation::Dead { detail } => {
                assert!(detail.contains("absent from /proc"), "{detail}");
            }
            other => panic!("an absent PID on the recorded boot must be dead, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_invocation_probe_absent_pid_without_boot_scope_is_unprovable() {
        let recorded_without_boot = stubbed_environment(Some("boot-a"), Ok(None));
        let observation =
            probe_recorded_process_with(&identity(4242, 77, None), &recorded_without_boot).await;
        assert!(
            matches!(observation, ProcessObservation::Unprovable { .. }),
            "a record with no boot id cannot scope an absent PID, got {observation:?}"
        );

        let current_boot_unknown = stubbed_environment(None, Ok(None));
        let observation =
            probe_recorded_process_with(&identity(4242, 77, Some("boot-a")), &current_boot_unknown)
                .await;
        assert!(
            matches!(observation, ProcessObservation::Unprovable { .. }),
            "an unknown current boot cannot scope an absent PID, got {observation:?}"
        );
    }

    #[tokio::test]
    async fn stale_invocation_probe_different_boot_is_dead() {
        let environment = stubbed_environment(Some("boot-b"), Ok(Some(77)));

        let observation =
            probe_recorded_process_with(&identity(4242, 77, Some("boot-a")), &environment).await;

        match observation {
            ProcessObservation::Dead { detail } => {
                assert!(detail.contains("belongs to boot boot-a"), "{detail}");
                assert!(detail.contains("current boot is boot-b"), "{detail}");
            }
            other => panic!("a process from another boot cannot exist, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_invocation_probe_reader_error_is_unprovable_not_dead() {
        let environment =
            stubbed_environment(Some("boot-a"), Err("Permission denied (os error 13)"));

        let observation =
            probe_recorded_process_with(&identity(4242, 77, Some("boot-a")), &environment).await;

        match observation {
            ProcessObservation::Unprovable { detail } => {
                assert!(detail.contains("could not be inspected"), "{detail}");
                assert!(detail.contains("Permission denied"), "{detail}");
            }
            other => panic!("an unreadable process must never infer death, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_invocation_probe_zero_identity_is_unprovable() {
        let environment = stubbed_environment(Some("boot-a"), Ok(Some(77)));
        for zeroed in [
            identity(0, 77, Some("boot-a")),
            identity(4242, 0, Some("boot-a")),
        ] {
            let observation = probe_recorded_process_with(&zeroed, &environment).await;
            assert!(
                matches!(observation, ProcessObservation::Unprovable { .. }),
                "a zeroed identity is unprovable, got {observation:?}"
            );
        }
    }

    #[tokio::test]
    async fn stale_invocation_probe_real_reader_self_pid_is_live() {
        let pid = std::process::id();
        let start_ticks = read_process_start_ticks_if_present(pid)
            .await
            .expect("read this process's /proc stat")
            .expect("this process exists");
        let identity = identity(pid, start_ticks, current_boot_id().as_deref());

        assert_eq!(
            probe_recorded_process(&identity).await,
            ProcessObservation::Live {
                observed_start_ticks: start_ticks,
            }
        );
    }

    #[tokio::test]
    async fn stale_invocation_probe_real_reader_exited_child_is_dead() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn a short-lived child");
        let pid = child.id();
        assert!(child.wait().expect("reap the child").success());
        let identity = identity(pid, 1, current_boot_id().as_deref());

        match probe_recorded_process(&identity).await {
            ProcessObservation::Dead { detail } => {
                assert!(detail.contains("absent from /proc"), "{detail}");
            }
            other => panic!("a reaped child must be dead on the recorded boot, got {other:?}"),
        }
    }
}
