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
//!
//! A legacy record with no process identity is evidence-only. The collector
//! records tmux absence, the server socket, a `/proc` controller scan, and the
//! shipped controller lifecycle lock under
//! `.exo/tl-loop/invocation-evidence/`. Only an exclusively acquirable,
//! previously-owned controller lock is structural proof; finding no process by
//! a plain scan never turns unknown into dead.

use anyhow::{Context, Result};
use exomonad_core::services::agent_control::invocation::{
    current_boot_id, InvocationProcessIdentity, InvocationRecord,
};
use exomonad_core::services::tmux_ipc::{
    probe_tmux_server_availability, read_process_start_ticks_if_present, TmuxServerAvailability,
};
use nix::fcntl::{Flock, FlockArg};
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
    /// Structural controller-liveness evidence. Only an exclusively
    /// acquirable, previously-owned controller lifecycle lock proves that no
    /// controller still holds the project's run.
    pub controller_lock: Option<ControllerLockObservation>,
    /// The project server socket observation, evidence only.
    pub server_socket: Option<String>,
    /// Any `/proc` process structurally tied to this project's controller.
    pub controller_scan: Option<String>,
}

/// One observation of the shipped controller's project lifecycle lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerLockObservation {
    /// The lock exists, records a prior owner, and nothing holds it now.
    Acquired { path: String, owner: String },
    /// Something holds the lock, so a controller may still be alive.
    Held { path: String, detail: String },
    /// The lock does not exist or records no owner; absence proves nothing.
    Unproven { path: String, detail: String },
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
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn stubbed_legacy(
        tmux: TmuxObservation,
        controller_lock: ControllerLockObservation,
        controller_scan: impl Into<String>,
        server_socket: impl Into<String>,
    ) -> Self {
        Self {
            tmux: Some(tmux),
            process: None,
            independent_liveness: None,
            controller_lock: Some(controller_lock),
            server_socket: Some(server_socket.into()),
            controller_scan: Some(controller_scan.into()),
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

    fn observe_controller_lock(&self, project_dir: &Path) -> ControllerLockObservation {
        if let Some(observation) = self.controller_lock.clone() {
            return observation;
        }
        probe_controller_lifecycle_lock(project_dir)
    }

    fn observe_controller_scan(&self, project_dir: &Path) -> String {
        if let Some(observation) = self.controller_scan.clone() {
            return observation;
        }
        match scan_project_controller_processes(project_dir) {
            Ok(pids) if pids.is_empty() => {
                "no /proc process is tied to this project's tl_loop controller".to_owned()
            }
            Ok(pids) => format!(
                "project controller process(es) found: {}",
                pids.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(error) => format!("controller process scan is unprovable: {error}"),
        }
    }

    async fn observe_server_socket(&self, project_dir: &Path) -> String {
        if let Some(observation) = self.server_socket.clone() {
            return observation;
        }
        if crate::init::server_socket_is_healthy(project_dir).await {
            "project server socket answers /health".to_owned()
        } else {
            "project server socket is absent or refuses connections".to_owned()
        }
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

/// The shipped controller holds `.exo/tl-loop/controller-lifecycle.lock` with
/// `flock(LOCK_EX)` for its whole run (`tl_loop/__main__.py::_run`). A lock
/// that exists, records a prior owner, and can be acquired exclusively right
/// now therefore proves that no live controller holds it. Absence, an empty
/// file, or an unreadable path proves nothing and is never treated as death.
fn probe_controller_lifecycle_lock(project_dir: &Path) -> ControllerLockObservation {
    let path = project_dir.join(".exo/tl-loop/controller-lifecycle.lock");
    let display = path.display().to_string();
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ControllerLockObservation::Unproven {
                path: display,
                detail: "the controller lifecycle lock does not exist".to_owned(),
            }
        }
        Err(error) => {
            return ControllerLockObservation::Unproven {
                path: display,
                detail: format!("the controller lifecycle lock cannot be opened: {error}"),
            }
        }
    };
    let mut bytes = Vec::new();
    use std::io::Read as _;
    if let Err(error) = file.read_to_end(&mut bytes) {
        return ControllerLockObservation::Unproven {
            path: display,
            detail: format!("the controller lifecycle lock cannot be read: {error}"),
        };
    }
    let owner = String::from_utf8_lossy(&bytes).trim().to_owned();
    let owner_valid = serde_json::from_str::<serde_json::Value>(&owner)
        .ok()
        .and_then(|value| value.get("pid").and_then(serde_json::Value::as_u64))
        .is_some();
    if !owner_valid {
        return ControllerLockObservation::Unproven {
            path: display,
            detail: "the controller lifecycle lock records no prior owner".to_owned(),
        };
    }
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(_lock) => ControllerLockObservation::Acquired {
            path: display,
            owner,
        },
        Err((_file, nix::errno::Errno::EWOULDBLOCK)) => ControllerLockObservation::Held {
            path: display,
            detail: format!("the controller lifecycle lock is held (owner {owner})"),
        },
        Err((_file, error)) => ControllerLockObservation::Unproven {
            path: display,
            detail: format!("the controller lifecycle lock cannot be probed: {error}"),
        },
    }
}

/// Best-effort independent evidence only. A process whose command line or
/// working directory ties it to this project's `tl_loop` controller keeps the
/// gate; finding none is never proof by itself.
fn scan_project_controller_processes(project_dir: &Path) -> Result<Vec<u32>> {
    let project = project_dir.to_string_lossy();
    let entries = std::fs::read_dir("/proc").context("read /proc")?;
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let directory = entry.path();
        let command_line = match std::fs::read(directory.join("cmdline")) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).replace('\0', " "),
            Err(_) => continue,
        };
        if !command_line.contains("tl_loop") {
            continue;
        }
        let tied = command_line.contains(project.as_ref())
            || std::fs::read_link(directory.join("cwd"))
                .map(|cwd| cwd.to_string_lossy().contains(project.as_ref()))
                .unwrap_or(false);
        if tied {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    Ok(pids)
}

/// Evidence-only record for an invocation with no process identity. It never
/// reclassifies the invocation by itself; the caller decides from the
/// structural controller-lock proof recorded here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LegacyInvocationEvidence {
    pub invocation_id: String,
    pub generation: u64,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub invocation_sha256: String,
    pub tmux_detail: String,
    pub server_socket: String,
    pub controller_lock_path: String,
    pub controller_lock_state: String,
    pub controller_process_scan: String,
    pub structural_proof: Option<String>,
    pub decision: String,
    pub missing_evidence: Option<String>,
}

impl LegacyInvocationEvidence {
    pub(crate) fn summary(&self) -> String {
        match self.structural_proof.as_deref() {
            Some(proof) => format!(
                "legacy invocation {} proven stale by structural evidence: {proof}",
                self.invocation_id
            ),
            None => format!(
                "legacy invocation {} has no process identity and stays gated: {}",
                self.invocation_id,
                self.missing_evidence
                    .as_deref()
                    .unwrap_or("no structural proof is available")
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvocationLiveness {
    /// The record is absent or terminal; it was never a gate.
    NotLive,
    /// Keep the existing gate. The reason names what was unprovable or live.
    Live { reason: String },
    /// Every required observation proves the invocation stale.
    Stale { evidence: StaleInvocationEvidence },
    /// A no-process-identity invocation whose structural controller-lock
    /// evidence proves no live controller holds this project's run. The
    /// evidence is audited separately and never rewrites the invocation.
    LegacyStale { evidence: LegacyInvocationEvidence },
    /// A no-process-identity invocation that stays gated. The collected
    /// evidence is retained for the operator, but absence alone is not death.
    LegacyGated {
        evidence: LegacyInvocationEvidence,
        reason: String,
    },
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

fn controller_scan_is_clear(scan: &str) -> bool {
    scan.starts_with("no /proc process")
}

fn server_socket_is_clear(observation: &str) -> bool {
    observation.contains("absent or refuses connections")
}

/// Classify a legacy invocation with no recorded process identity. The only
/// admissible proof is an exclusively acquirable controller lifecycle lock
/// that still records a prior owner, combined with the positive absence
/// observations. A plain scan that finds nothing is never sufficient.
async fn classify_legacy_invocation(
    project_dir: &Path,
    agent_dir: &Path,
    agent_name: &str,
    record: &InvocationRecord,
    probe: &LivenessProbe,
) -> Result<InvocationLiveness> {
    let _ = agent_name;
    let invocation_id = record.invocation_id.as_str();
    let invocation_sha256 = invocation_file_sha256(agent_dir)?;
    let tmux = probe.observe_tmux().await;
    let tmux_detail = match &tmux {
        TmuxObservation::Absent { detail }
        | TmuxObservation::Running { detail }
        | TmuxObservation::Inaccessible { detail } => detail.clone(),
    };
    let lock = probe.observe_controller_lock(project_dir);
    let (lock_path, lock_state, structural_proof) = match &lock {
        ControllerLockObservation::Acquired { path, owner } => (
            path.clone(),
            "acquired exclusively; no live controller holds it".to_owned(),
            Some(format!(
                "controller lifecycle lock {path} was acquirable with its prior owner {owner}"
            )),
        ),
        ControllerLockObservation::Held { path, detail } => (path.clone(), detail.clone(), None),
        ControllerLockObservation::Unproven { path, detail } => {
            (path.clone(), detail.clone(), None)
        }
    };
    let scan = probe.observe_controller_scan(project_dir);
    let socket = probe.observe_server_socket(project_dir).await;
    let tmux_absent = matches!(tmux, TmuxObservation::Absent { .. });
    let scan_clear = controller_scan_is_clear(&scan);
    let socket_clear = server_socket_is_clear(&socket);
    let independent = probe.independent_liveness.clone();

    let mut missing = Vec::new();
    if !tmux_absent {
        missing.push(format!(
            "tmux server absence is not established ({tmux_detail})"
        ));
    }
    if !scan_clear {
        missing.push(format!("a project controller process may be live ({scan})"));
    }
    if !socket_clear {
        missing.push(format!(
            "project server socket is not proven absent ({socket})"
        ));
    }
    if structural_proof.is_none() {
        missing.push(format!(
            "no structural controller-liveness proof: {lock_state} at {lock_path}"
        ));
    }
    if let Some(evidence) = independent.as_deref() {
        missing.push(format!("independent worker/pane evidence: {evidence}"));
    }

    let missing_text = format!(
        "no recorded process identity (pid/start ticks absent); {}",
        missing.join("; ")
    );
    let decision = if missing.is_empty() {
        "stale".to_owned()
    } else {
        "gated".to_owned()
    };
    let evidence = LegacyInvocationEvidence {
        invocation_id: record.invocation_id.clone(),
        generation: record.generation,
        branch: record.branch.clone(),
        worktree: record.worktree.clone(),
        invocation_sha256,
        tmux_detail,
        server_socket: socket,
        controller_lock_path: lock_path,
        controller_lock_state: lock_state,
        controller_process_scan: scan,
        structural_proof: structural_proof.clone(),
        decision,
        missing_evidence: (!missing.is_empty()).then(|| missing_text.clone()),
    };
    if missing.is_empty() {
        return Ok(InvocationLiveness::LegacyStale { evidence });
    }
    Ok(InvocationLiveness::LegacyGated {
        evidence,
        reason: format!(
            "live ordered controller invocation {invocation_id} is gated: {missing_text}. \
             Supply the recorded process identity (pid, /proc start ticks, boot id), or let the \
             shipped controller hold .exo/tl-loop/controller-lifecycle.lock for a run so its \
             exclusive acquirability is structural proof."
        ),
    })
}

/// Classify one recorded-live invocation. Never mutates the record.
pub(crate) async fn classify_live_invocation(
    project_dir: &Path,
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
        return classify_legacy_invocation(project_dir, agent_dir, agent_name, record, probe).await;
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LegacyInvocationEvidenceRecord {
    schema_version: u32,
    recorded_at: u64,
    actor: String,
    action: String,
    agent: String,
    evidence: LegacyInvocationEvidence,
}

/// Publish the collected legacy-invocation evidence with the same immutable
/// hard-link discipline as the stale-invocation recovery record. This records
/// evidence only: it never changes the invocation or its gate decision.
pub(crate) fn append_legacy_invocation_evidence(
    project_dir: &Path,
    agent_name: &str,
    evidence: &LegacyInvocationEvidence,
    actor: &str,
) -> Result<RecoveryAppend> {
    use std::io::Write as _;

    let directory = project_dir.join(".exo/tl-loop/invocation-evidence");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("create {}", directory.display()))?;
    let final_path = directory.join(format!(
        "{}-{}.json",
        safe_component(agent_name),
        safe_component(&evidence.invocation_id)
    ));
    let record = LegacyInvocationEvidenceRecord {
        schema_version: 1,
        recorded_at: unix_timestamp(),
        actor: actor.to_owned(),
        action: "collected_legacy_invocation_evidence".to_owned(),
        agent: agent_name.to_owned(),
        evidence: evidence.clone(),
    };
    let json = serde_json::to_vec_pretty(&record)?;
    if final_path.exists() {
        return reconcile_existing_legacy_evidence(&final_path, evidence);
    }
    let temporary = directory.join(format!(
        ".{}-{}.tmp",
        safe_component(agent_name),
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
                agent = %agent_name,
                invocation_id = %evidence.invocation_id,
                record = %final_path.display(),
                "Recorded legacy invocation evidence"
            );
            Ok(RecoveryAppend::Appended)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&temporary);
            reconcile_existing_legacy_evidence(&final_path, evidence)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error).with_context(|| format!("publish {}", final_path.display()))
        }
    }
}

fn reconcile_existing_legacy_evidence(
    path: &Path,
    evidence: &LegacyInvocationEvidence,
) -> Result<RecoveryAppend> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let record: LegacyInvocationEvidenceRecord = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse existing evidence record {}", path.display()))?;
    if record.evidence.invocation_id == evidence.invocation_id
        && record.evidence.invocation_sha256 == evidence.invocation_sha256
        && record.evidence.decision == evidence.decision
    {
        return Ok(RecoveryAppend::AlreadyRecorded);
    }
    anyhow::bail!(
        "a different legacy-invocation evidence record already exists at {}",
        path.display()
    )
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

    async fn legacy_record(project: &Path) -> InvocationRecord {
        use exomonad_core::domain::RoutingInfo;
        use exomonad_core::services::agent_control::{start_invocation, InvocationTrigger};
        use exomonad_core::services::tmux_ipc::WindowId;
        let directory = project.join(".exo/agents/stage");
        std::fs::create_dir_all(&directory).unwrap();
        let record = start_invocation(
            &directory,
            exomonad_core::services::AgentType::Codex,
            InvocationTrigger::Spawn,
            RoutingInfo::window(WindowId::parse("@42").unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
        let mut value = serde_json::to_value(record).unwrap();
        value["invocation_id"] = serde_json::json!("legacy-invocation-1");
        value["branch"] = serde_json::json!("main.stage");
        value["slice_id"] = serde_json::json!("stage");
        value.as_object_mut().unwrap().remove("process");
        std::fs::write(
            directory.join("invocation.json"),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
        serde_json::from_value(value).unwrap()
    }

    fn legacy_lock(state: &str) -> ControllerLockObservation {
        match state {
            "acquired" => ControllerLockObservation::Acquired {
                path: ".exo/tl-loop/controller-lifecycle.lock".to_owned(),
                owner: "{\"pid\": 77, \"acquired_at\": 1}".to_owned(),
            },
            "held" => ControllerLockObservation::Held {
                path: ".exo/tl-loop/controller-lifecycle.lock".to_owned(),
                detail: "the controller lifecycle lock is held (owner pid 88)".to_owned(),
            },
            _ => ControllerLockObservation::Unproven {
                path: ".exo/tl-loop/controller-lifecycle.lock".to_owned(),
                detail: "the controller lifecycle lock does not exist".to_owned(),
            },
        }
    }

    #[tokio::test]
    async fn stale_invocation_without_process_identity_stays_gated_without_structural_proof() {
        let temp = tempfile::tempdir().unwrap();
        let record = legacy_record(temp.path()).await;
        let probe = LivenessProbe::stubbed_legacy(
            TmuxObservation::Absent {
                detail: "no socket".to_owned(),
            },
            legacy_lock("absent"),
            "no /proc process is tied to this project's tl_loop controller",
            "project server socket is absent or refuses connections",
        );

        match classify_live_invocation(
            temp.path(),
            &temp.path().join(".exo/agents/stage"),
            "stage",
            &record,
            &probe,
        )
        .await
        .unwrap()
        {
            InvocationLiveness::LegacyGated { evidence, reason } => {
                assert_eq!(evidence.decision, "gated");
                assert!(reason.contains("no structural controller-liveness proof"));
                assert!(reason.contains("controller-lifecycle.lock"));
                assert!(evidence
                    .missing_evidence
                    .unwrap()
                    .contains("controller-lifecycle.lock"));
            }
            other => panic!("an unprovable legacy invocation must stay gated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_invocation_without_process_identity_requires_the_structural_lock_proof() {
        let temp = tempfile::tempdir().unwrap();
        let record = legacy_record(temp.path()).await;
        let absent = TmuxObservation::Absent {
            detail: "no socket".to_owned(),
        };
        let clear = "no /proc process is tied to this project's tl_loop controller";
        let socket = "project server socket is absent or refuses connections";

        let held =
            LivenessProbe::stubbed_legacy(absent.clone(), legacy_lock("held"), clear, socket);
        match classify_live_invocation(
            temp.path(),
            &temp.path().join(".exo/agents/stage"),
            "stage",
            &record,
            &held,
        )
        .await
        .unwrap()
        {
            InvocationLiveness::LegacyGated { reason, .. } => {
                assert!(reason.contains("is held"), "{reason}");
            }
            other => panic!("a held controller lock must gate, got {other:?}"),
        }

        let found_process = LivenessProbe::stubbed_legacy(
            absent.clone(),
            legacy_lock("acquired"),
            "project controller process(es) found: 1234",
            socket,
        );
        match classify_live_invocation(
            temp.path(),
            &temp.path().join(".exo/agents/stage"),
            "stage",
            &record,
            &found_process,
        )
        .await
        .unwrap()
        {
            InvocationLiveness::LegacyGated { reason, .. } => {
                assert!(reason.contains("may be live"), "{reason}");
            }
            other => panic!("a found controller process must gate, got {other:?}"),
        }

        let proven = LivenessProbe::stubbed_legacy(absent, legacy_lock("acquired"), clear, socket);
        match classify_live_invocation(
            temp.path(),
            &temp.path().join(".exo/agents/stage"),
            "stage",
            &record,
            &proven,
        )
        .await
        .unwrap()
        {
            InvocationLiveness::LegacyStale { evidence } => {
                assert_eq!(evidence.decision, "stale");
                assert!(evidence.structural_proof.is_some());
            }
            other => panic!("an acquirable owned controller lock must prove stale, got {other:?}"),
        }
    }

    #[test]
    fn legacy_invocation_evidence_record_is_immutable_and_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let evidence = LegacyInvocationEvidence {
            invocation_id: "legacy-invocation-1".to_owned(),
            generation: 1,
            branch: Some("main.stage".to_owned()),
            worktree: None,
            invocation_sha256: "a".repeat(64),
            tmux_detail: "no socket".to_owned(),
            server_socket: "refused".to_owned(),
            controller_lock_path: ".exo/tl-loop/controller-lifecycle.lock".to_owned(),
            controller_lock_state: "absent".to_owned(),
            controller_process_scan: "none".to_owned(),
            structural_proof: None,
            decision: "gated".to_owned(),
            missing_evidence: Some("no structural proof".to_owned()),
        };
        assert_eq!(
            append_legacy_invocation_evidence(temp.path(), "stage", &evidence, "test").unwrap(),
            RecoveryAppend::Appended
        );
        let path = temp
            .path()
            .join(".exo/tl-loop/invocation-evidence/stage-legacy-invocation-1.json");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            append_legacy_invocation_evidence(temp.path(), "stage", &evidence, "test").unwrap(),
            RecoveryAppend::AlreadyRecorded
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let mut changed = evidence.clone();
        changed.decision = "stale".to_owned();
        assert!(append_legacy_invocation_evidence(temp.path(), "stage", &changed, "test").is_err());
    }
}
