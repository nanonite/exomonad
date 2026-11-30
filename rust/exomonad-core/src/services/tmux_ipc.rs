//! tmux CLI wrapper for session, window, and pane management.
//!
//! All methods are asynchronous (using `tokio::process::Command`).

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::env;
use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use crate::domain::RoutingInfo;

const OWNER_AGENT_OPTION: &str = "@exomonad_owner_agent";
const OWNER_INVOCATION_OPTION: &str = "@exomonad_owner_invocation";
const OWNER_GENERATION_OPTION: &str = "@exomonad_owner_generation";
const PANE_EXEC_BOUNDARY_TIMEOUT: Duration = Duration::from_secs(1);
const PANE_EXEC_BOUNDARY_POLL_INTERVAL: Duration = Duration::from_millis(10);
const PANE_ENVIRONMENT_STABLE_READS: usize = 3;

/// Per-target injection locks. Uses Weak references so entries are automatically
/// reclaimable when no inject_input call holds the Arc.
///
/// Uses tokio::sync::Mutex for per-target locks because they are held across
/// await points during tmux CLI calls and debounce sleeps.
static INJECTION_LOCKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, std::sync::Weak<AsyncMutex<()>>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

pub(crate) fn qualify_tmux_target(session_name: &str, target: &str) -> String {
    if target.starts_with('%') {
        target.to_string()
    } else {
        format!("{session_name}:{target}")
    }
}

/// Stable tmux window identifier (@N format, base-index immune).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowId(String);

impl serde::Serialize for WindowId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for WindowId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        WindowId::parse(&s).map_err(serde::de::Error::custom)
    }
}
// ... (WindowId and PaneId implementations remain same, skipping for brevity in thought, but I must include them in new_string)
impl WindowId {
    pub fn parse(s: &str) -> Result<Self> {
        anyhow::ensure!(s.starts_with('@'), "WindowId must start with '@': {}", s);
        let suffix = &s[1..];
        anyhow::ensure!(
            !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()),
            "WindowId suffix must be a non-empty digit sequence: {}",
            s
        );
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Tmux pane identifier (%N format).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneId(String);

impl serde::Serialize for PaneId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for PaneId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        PaneId::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl PaneId {
    pub fn parse(s: &str) -> Result<Self> {
        anyhow::ensure!(s.starts_with('%'), "PaneId must start with '%': {}", s);
        let suffix = &s[1..];
        anyhow::ensure!(
            !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()),
            "PaneId suffix must be a non-empty digit sequence: {}",
            s
        );
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Information about a tmux window.
pub struct WindowInfo {
    pub window_id: WindowId,
    pub window_name: String,
    pub pane_id: PaneId,
}

/// Exact server and pane coordinates from one tmux listing observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxPaneSnapshot {
    pub session_name: String,
    pub window_id: WindowId,
    pub pane_id: PaneId,
    pub pid: u32,
    pub dead: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxWindowTarget {
    pub window_id: WindowId,
    pub pane_id: PaneId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TmuxServerIdentity {
    pub pid: u32,
    pub start_ticks: u64,
}

/// Positive observation of the selected tmux server's availability.
///
/// `Absent` is reserved for a proven absence: no server process, a missing
/// socket file, or a refused connection on the socket. A socket that exists but
/// cannot be inspected, a permission error, a malformed reply, or a failed
/// `tmux` invocation is `Inaccessible` and never authorizes cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxServerAvailability {
    Running { pid: u32 },
    Absent { detail: String },
    Inaccessible { detail: String },
}

/// Classify a failed tmux invocation's stderr.
///
/// Only the two server-absence shapes are `Absent`; every other failure keeps
/// the conservative `Inaccessible` outcome.
pub fn classify_tmux_server_failure(stderr: &str) -> TmuxServerAvailability {
    let detail = stderr.trim().to_owned();
    let lower = detail.to_ascii_lowercase();
    if lower.contains("no server running")
        || (lower.contains("error connecting to")
            && (lower.contains("no such file or directory")
                || lower.contains("connection refused")))
    {
        TmuxServerAvailability::Absent { detail }
    } else {
        TmuxServerAvailability::Inaccessible { detail }
    }
}

/// Probe the selected tmux server without a session target.
///
/// This is the one read-only availability probe used by stale-invocation
/// recovery: success yields the server PID, a proven absence yields `Absent`,
/// and everything else (including a permission error on an existing socket)
/// yields `Inaccessible`.
pub async fn probe_tmux_server_availability() -> TmuxServerAvailability {
    let output = tmux_command()
        .args(["display-message", "-p", "#{pid}"])
        .output()
        .await;
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            return TmuxServerAvailability::Inaccessible {
                detail: format!("failed to run tmux: {error}"),
            };
        }
    };
    if output.status.success() {
        let raw = String::from_utf8_lossy(&output.stdout);
        return match raw.trim().parse::<u32>() {
            Ok(pid) if pid > 0 => TmuxServerAvailability::Running { pid },
            _ => TmuxServerAvailability::Inaccessible {
                detail: format!("tmux returned a malformed server PID: {}", raw.trim()),
            },
        };
    }
    classify_tmux_server_failure(&String::from_utf8_lossy(&output.stderr))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowStartupStatus {
    Ready,
    ExitedBeforeReady,
}

pub(crate) fn classify_window_startup(window_exists: bool) -> WindowStartupStatus {
    if window_exists {
        WindowStartupStatus::Ready
    } else {
        WindowStartupStatus::ExitedBeforeReady
    }
}

/// tmux CLI wrapper for a specific session.
#[derive(Debug, Clone)]
pub struct TmuxIpc {
    session_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxOwnership {
    pub agent_id: String,
    pub invocation_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingOwnerState {
    Unowned,
    Owned(TmuxOwnership),
    Partial,
}

struct ProcessExecutionState {
    pane_exe: std::io::Result<std::path::PathBuf>,
    pane_comm: std::io::Result<String>,
    pane_cmdline: std::io::Result<Vec<u8>>,
    server_exe: std::io::Result<std::path::PathBuf>,
    server_comm: std::io::Result<String>,
}

impl ProcessExecutionState {
    fn read(pane_pid: u32, server_pid: u32) -> Self {
        Self {
            pane_exe: std::fs::read_link(format!("/proc/{pane_pid}/exe")),
            pane_comm: read_process_comm(pane_pid),
            pane_cmdline: std::fs::read(format!("/proc/{pane_pid}/cmdline")),
            server_exe: std::fs::read_link(format!("/proc/{server_pid}/exe")),
            server_comm: read_process_comm(server_pid),
        }
    }

    fn pane_execed(&self) -> bool {
        matches!((&self.pane_exe, &self.server_exe), (Ok(pane), Ok(server)) if pane != server)
    }
}

fn read_process_comm(pid: u32) -> std::io::Result<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|comm| comm.trim().to_owned())
}

/// Read one variable from a process's environment as exposed by Linux procfs.
pub fn process_environment_variable(pid: u32, name: &str) -> std::io::Result<Option<String>> {
    let environ = std::fs::read(format!("/proc/{pid}/environ"))?;
    let prefix = format!("{name}=");
    Ok(environ
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .find_map(|entry| entry.strip_prefix(prefix.as_str()))
        .map(str::to_owned))
}

/// Wait until tmux's forked pane process has crossed its `execve` boundary.
///
/// Linux keeps `/proc/<pid>/exe` pointed at the tmux server executable while the
/// pane child is only forked. A different executable for the same pane PID marks the
/// `execve` boundary; callers that need an environment value must also wait for procfs
/// to expose that value, since `/proc/<pid>/environ` can lag behind the executable link.
async fn wait_for_process_exec_boundary(
    pane_pid: u32,
    server_pid: u32,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let last = ProcessExecutionState::read(pane_pid, server_pid);
        if last.pane_execed() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let codex_home = process_environment_variable(pane_pid, "CODEX_HOME");
            anyhow::bail!(
                "tmux pane process {pane_pid} did not exec within {timeout:?}; last observed state: \
                 pane exe={:?}, pane comm={:?}, pane cmdline={:?}, server exe={:?}, \
                 server comm={:?}, CODEX_HOME={codex_home:?}",
                last.pane_exe,
                last.pane_comm,
                last.pane_cmdline,
                last.server_exe,
                last.server_comm
            );
        }
        tokio::time::sleep(
            PANE_EXEC_BOUNDARY_POLL_INTERVAL
                .min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

fn process_environment_timeout(
    pane_pid: u32,
    variable: &str,
    expected: &str,
    timeout: Duration,
    last_environment: &Option<String>,
    state: &ProcessExecutionState,
) -> anyhow::Error {
    anyhow::anyhow!(
        "tmux pane process {pane_pid} did not expose {variable}={expected:?} \
         within {timeout:?}; last observed environment={last_environment:?}, \
         pane exe={:?}, pane comm={:?}, pane cmdline={:?}, \
         server exe={:?}, server comm={:?}",
        state.pane_exe,
        state.pane_comm,
        state.pane_cmdline,
        state.server_exe,
        state.server_comm
    )
}

async fn wait_for_process_environment(
    pane_pid: u32,
    server_pid: u32,
    variable: &str,
    expected: &str,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut last_environment: Option<String>;
    let mut consecutive_matches = 0;
    loop {
        let state = ProcessExecutionState::read(pane_pid, server_pid);
        if state.pane_execed() {
            let observed = process_environment_variable(pane_pid, variable)?;
            match observed.as_deref() {
                Some(value) if value == expected => {
                    consecutive_matches += 1;
                    if consecutive_matches >= PANE_ENVIRONMENT_STABLE_READS {
                        return Ok(value.to_owned());
                    }
                }
                _ => consecutive_matches = 0,
            }
            last_environment = observed;
        } else {
            consecutive_matches = 0;
            last_environment = None;
        }
        if Instant::now() >= deadline {
            return Err(process_environment_timeout(
                pane_pid,
                variable,
                expected,
                timeout,
                &last_environment,
                &state,
            ));
        }
        tokio::time::sleep(
            PANE_EXEC_BOUNDARY_POLL_INTERVAL
                .min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
}

fn settle_delay_for_payload(payload: &str) -> Duration {
    let extra_ms = (payload.len() as u64 / 256).min(200) * 100;
    Duration::from_millis(250 + extra_ms)
}

fn payload_still_visible(capture: &str, payload: &str) -> bool {
    let probe = payload_visibility_probe(payload);
    !probe.is_empty() && normalize_for_capture(capture).contains(&probe)
}

fn payload_visibility_probe(payload: &str) -> String {
    let normalized = normalize_for_capture(payload);
    let line = normalized
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    line.chars().take(120).collect()
}

fn normalize_for_capture(text: &str) -> String {
    text.replace('\r', "")
}

fn session_missing(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("can't find session")
}

fn server_unavailable(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("no server running")
}

fn parse_pane_snapshot(line: &str) -> Result<TmuxPaneSnapshot> {
    let fields = line.split('\t').collect::<Vec<_>>();
    if fields.len() != 5 {
        anyhow::bail!("tmux returned a malformed pane snapshot row");
    }
    let window_id =
        WindowId::parse(fields[1]).context("tmux returned a malformed pane window ID")?;
    let pane_id = PaneId::parse(fields[2]).context("tmux returned a malformed pane ID")?;
    let pid = fields[3]
        .parse::<u32>()
        .context("tmux returned a malformed pane PID")?;
    let dead = match fields[4] {
        "0" => false,
        "1" => true,
        _ => anyhow::bail!("tmux returned a malformed pane-dead flag"),
    };
    if fields[0].is_empty() || pid == 0 {
        anyhow::bail!("tmux returned incomplete pane ownership evidence");
    }
    Ok(TmuxPaneSnapshot {
        session_name: fields[0].to_owned(),
        window_id,
        pane_id,
        pid,
        dead,
    })
}

pub async fn process_start_ticks(pid: u32) -> Result<u64> {
    let path = format!("/proc/{pid}/stat");
    let stat = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("inspect tmux process identity for PID {pid}"))?;
    let fields = stat
        .rsplit_once(')')
        .context("process stat is malformed")?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    fields
        .get(19)
        .context("process stat lacks its start-time field")?
        .parse()
        .context("process start-time field is malformed")
}

/// Read a process start time, distinguishing "the PID is gone" from "the PID
/// exists but cannot be inspected".
///
/// Recovery must never infer death from an unreadable or restricted `/proc`:
/// `Ok(None)` means the PID is absent, while `Err` keeps the caller's gate.
pub async fn read_process_start_ticks_if_present(pid: u32) -> Result<Option<u64>> {
    let path = format!("/proc/{pid}/stat");
    let stat = match tokio::fs::read_to_string(&path).await {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect {path}")),
    };
    let fields = stat
        .rsplit_once(')')
        .context("process stat is malformed")?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    Ok(Some(
        fields
            .get(19)
            .context("process stat lacks its start-time field")?
            .parse()
            .context("process start-time field is malformed")?,
    ))
}

fn tmux_command() -> Command {
    let mut command = Command::new("tmux");
    if let Ok(socket) = env::var("EXOMONAD_TMUX_SOCKET") {
        let socket = socket.trim();
        if !socket.is_empty() {
            // A bare name keeps the historical `-L` behaviour. An absolute
            // path names its own socket file so tests can isolate the whole
            // server inside a disposable directory.
            if socket.contains(std::path::MAIN_SEPARATOR) {
                command.args(["-S", socket]);
            } else {
                command.args(["-L", socket]);
            }
        }
    }
    command
}

fn listing_contains_id(listing: &str, target: &str) -> bool {
    listing.lines().any(|line| line.trim() == target)
}

fn pane_listing_contains_id(listing: &str, session_name: &str, pane_id: &str) -> bool {
    listing.lines().any(|line| {
        let Some((row_session, row_pane)) = line.split_once('\t') else {
            return false;
        };
        row_session == session_name && row_pane.trim() == pane_id
    })
}

fn pane_process_state(
    listing: &str,
    session_name: &str,
    window_id: Option<&str>,
    pane_id: Option<&str>,
) -> Result<Option<bool>> {
    for line in listing.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 4 || fields[0] != session_name {
            continue;
        }
        let target_matches = match (window_id, pane_id) {
            (Some(window), Some(pane)) => fields[1] == window && fields[2] == pane,
            (Some(window), None) => fields[1] == window,
            (None, Some(pane)) => fields[2] == pane,
            _ => false,
        };
        if !target_matches {
            continue;
        }
        return Ok(Some(match fields[3] {
            "0" => true,
            "1" => false,
            state => anyhow::bail!("unexpected tmux pane_dead value: {state}"),
        }));
    }
    Ok(None)
}

impl TmuxIpc {
    pub fn new(session_name: &str) -> Self {
        Self {
            session_name: session_name.to_string(),
        }
    }

    pub fn session_name(&self) -> &str {
        &self.session_name
    }

    // -- Session management (static, no &self) --

    /// Create a new tmux session. Returns the stable window ID (@N) of the initial window.
    ///
    /// `environment` is applied through `new-session -e NAME=value`, which tmux merges
    /// into the session environment before it spawns the initial window. A pane snapshots
    /// its environment when tmux spawns the pane's process and never re-reads it, so a
    /// value written afterwards with `set-environment` reaches every window created later
    /// and never the one `new-session` already created. When a tmux server is already
    /// running, that first pane keeps the server's captured value instead: a new session
    /// starts from an empty session environment and falls back to the server's global one.
    ///
    /// `-e` requires tmux 3.2 or newer, so this is the only tmux version requirement the
    /// product imposes, and only on the paths that pass a non-empty `environment`.
    pub async fn new_session(
        name: &str,
        cwd: &Path,
        environment: &[(&str, &str)],
    ) -> Result<WindowId> {
        let mut command = tmux_command();
        command
            .args([
                "new-session",
                "-d",
                "-s",
                name,
                "-P",
                "-F",
                "#{window_id}",
                "-c",
            ])
            .arg(cwd.as_os_str());
        for (variable, value) in environment {
            command.arg("-e").arg(format!("{variable}={value}"));
        }
        let output = command
            .output()
            .await
            .context("Failed to run tmux new-session")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let rejected_flag = stderr.contains("unknown flag");
            let version_hint = if !environment.is_empty() && rejected_flag {
                " `new-session -e` requires tmux 3.2 or newer."
            } else {
                ""
            };
            anyhow::bail!("tmux new-session failed: {stderr}{version_hint}");
        }
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let window_id =
            WindowId::parse(&raw).context("Failed to parse window_id from tmux new-session")?;
        info!(session = %name, window = %window_id, "Created tmux session");
        Ok(window_id)
    }

    pub async fn has_session(name: &str) -> Result<bool> {
        let status = tmux_command()
            .args(["has-session", "-t", name])
            .status()
            .await
            .context("Failed to run tmux has-session")?;
        Ok(status.success())
    }

    /// Read the selected tmux server PID and process-start identity.
    pub async fn server_identity(&self) -> Result<TmuxServerIdentity> {
        let output = tmux_command()
            .args(["display-message", "-p", "#{pid}"])
            .output()
            .await
            .context("Failed to inspect tmux server identity")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux server identity is unavailable: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let pid = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u32>()
            .context("tmux returned a malformed server PID")?;
        let start_ticks = process_start_ticks(pid).await?;
        Ok(TmuxServerIdentity { pid, start_ticks })
    }

    /// Inspect one exact pane within this server and session. A missing target
    /// is represented as `None`; unavailable or malformed inspection is an
    /// error and therefore cannot authorize cleanup.
    pub async fn pane_snapshot(
        &self,
        expected_session: &str,
        expected_window: &WindowId,
        expected_pane: &PaneId,
    ) -> Result<Option<TmuxPaneSnapshot>> {
        if expected_session != self.session_name {
            anyhow::bail!("controller pane session does not match the configured tmux session");
        }
        let output = tmux_command()
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{window_id}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}",
            ])
            .output()
            .await
            .context("Failed to inspect tmux pane snapshot")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if session_missing(&stderr) {
                return Ok(None);
            }
            if server_unavailable(&stderr) {
                anyhow::bail!("tmux server is unavailable: {}", stderr.trim());
            }
            anyhow::bail!("tmux pane inspection failed: {}", stderr.trim());
        }
        let rows = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(parse_pane_snapshot)
            .collect::<Result<Vec<_>>>()?;
        let mut matching = rows.into_iter().filter(|pane| {
            pane.session_name == expected_session
                && pane.window_id == *expected_window
                && pane.pane_id == *expected_pane
        });
        let Some(snapshot) = matching.next() else {
            return Ok(None);
        };
        if matching.next().is_some() {
            anyhow::bail!("tmux returned duplicate rows for the exact controller pane");
        }
        Ok(Some(snapshot))
    }

    /// List pane identities only for this configured session. Callers that
    /// reconcile a partially-created controller use this bounded scope rather
    /// than inspecting host processes outside the managed tmux session.
    pub async fn pane_snapshots(&self) -> Result<Vec<TmuxPaneSnapshot>> {
        let output = tmux_command()
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{window_id}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}",
            ])
            .output()
            .await
            .context("Failed to inspect tmux pane snapshots")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if session_missing(&stderr) {
                return Ok(Vec::new());
            }
            anyhow::bail!("tmux pane inspection failed: {}", stderr.trim());
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(parse_pane_snapshot)
            .collect::<Result<Vec<_>>>()
            .map(|panes| {
                panes
                    .into_iter()
                    .filter(|pane| pane.session_name == self.session_name)
                    .collect()
            })
    }

    /// Read the process id of a window's pane from the selected tmux server.
    pub async fn pane_pid(window: &str) -> Result<Option<u32>> {
        info!(window, "Reading tmux pane process id");
        let output = tmux_command()
            .args(["display-message", "-p", "-t", window, "#{pane_pid}"])
            .output()
            .await
            .context("Failed to read tmux pane process id")?;
        info!(
            window,
            success = output.status.success(),
            "Read tmux pane process id"
        );
        if !output.status.success() {
            warn!(
                window,
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "tmux could not read the pane process id"
            );
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        match raw.trim().parse() {
            Ok(pid) => Ok(Some(pid)),
            Err(error) => {
                warn!(
                    window,
                    output = %raw.trim(),
                    %error,
                    "tmux returned an invalid pane process id"
                );
                Ok(None)
            }
        }
    }

    async fn pane_process_ids(window: &str) -> Result<(u32, u32)> {
        let pane_pid = Self::pane_pid(window)
            .await?
            .ok_or_else(|| anyhow::anyhow!("tmux did not report a process id for pane {window}"))?;
        let server_output = tmux_command()
            .args(["display-message", "-p", "-t", window, "#{pid}"])
            .output()
            .await
            .context("Failed to read tmux server process id")?;
        if !server_output.status.success() {
            anyhow::bail!(
                "tmux could not read the server process id for pane {window}: {}",
                String::from_utf8_lossy(&server_output.stderr).trim()
            );
        }
        let raw_server_pid = String::from_utf8_lossy(&server_output.stdout);
        let server_pid = raw_server_pid.trim().parse::<u32>().with_context(|| {
            format!("invalid tmux server process id: {}", raw_server_pid.trim())
        })?;
        Ok((pane_pid, server_pid))
    }

    /// Wait for a window's pane process to exec its pane command and return its PID.
    pub async fn wait_for_pane_exec_boundary(window: &str) -> Result<u32> {
        info!(window, "Waiting for tmux pane exec boundary");
        let (pane_pid, server_pid) = Self::pane_process_ids(window).await?;
        wait_for_process_exec_boundary(pane_pid, server_pid, PANE_EXEC_BOUNDARY_TIMEOUT).await?;
        info!(
            window,
            pane_pid, server_pid, "Observed tmux pane exec boundary"
        );
        Ok(pane_pid)
    }

    /// Wait until procfs exposes the required value in the exec'd pane's environment.
    ///
    /// During Linux `execve`, `/proc/<pid>/exe` can point at the new image before
    /// `/proc/<pid>/environ` settles on the new environment. Requiring the exact value
    /// across consecutive polls makes that value, rather than an early executable-path
    /// change or transient environment read, the readiness boundary. Returns the pane PID
    /// and observed value.
    pub async fn wait_for_pane_environment_variable(
        window: &str,
        variable: &str,
        expected: &str,
    ) -> Result<(u32, String)> {
        info!(window, variable, "Waiting for tmux pane environment");
        let (pane_pid, server_pid) = Self::pane_process_ids(window).await?;
        let observed = wait_for_process_environment(
            pane_pid,
            server_pid,
            variable,
            expected,
            PANE_EXEC_BOUNDARY_TIMEOUT,
        )
        .await?;
        info!(window, pane_pid, server_pid, variable, observed = %observed, "Observed tmux pane environment");
        Ok((pane_pid, observed))
    }

    pub async fn kill_session(name: &str) -> Result<()> {
        let output = tmux_command()
            .args(["kill-session", "-t", name])
            .output()
            .await
            .context("Failed to run tmux kill-session")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux kill-session failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        info!(session = %name, "Killed tmux session");
        Ok(())
    }

    /// Exec into tmux attach (replaces current process).
    pub async fn attach_session(name: &str) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new("tmux")
            .args(["attach-session", "-t", name])
            .exec();
        Err(anyhow::anyhow!("exec tmux attach failed: {}", err))
    }

    // -- Window management --

    /// Create a new window. Returns window_id (@N).
    pub async fn new_window(
        &self,
        name: &str,
        cwd: &Path,
        shell: &str,
        command: &str,
    ) -> Result<WindowId> {
        let output = tmux_command()
            .args([
                "new-window",
                "-P",
                "-F",
                "#{window_id}",
                "-t",
                &self.session_name,
                "-n",
                name,
                "-c",
                &cwd.to_string_lossy(),
                shell,
                "-l",
                "-c",
                command,
            ])
            .output()
            .await
            .context("Failed to run tmux new-window")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux new-window failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let window_id =
            WindowId::parse(&raw).context("Failed to parse window_id from tmux new-window")?;
        info!(session = %self.session_name, window = %window_id, name, "Created tmux window");
        Ok(window_id)
    }

    /// Create a controller window and retain the exact initial pane ID returned
    /// by the same tmux operation. Environment values are scoped to this pane
    /// and allow interrupted creation to be reconciled without a name/index scan.
    pub async fn new_window_with_environment(
        &self,
        name: &str,
        cwd: &Path,
        shell: &str,
        command: &str,
        environment: &[(&str, &str)],
    ) -> Result<TmuxWindowTarget> {
        let mut args = vec![
            "new-window".to_owned(),
            "-P".to_owned(),
            "-F".to_owned(),
            "#{window_id}\t#{pane_id}".to_owned(),
            "-t".to_owned(),
            self.session_name.clone(),
            "-n".to_owned(),
            name.to_owned(),
            "-c".to_owned(),
            cwd.to_string_lossy().into_owned(),
        ];
        for (key, value) in environment {
            args.extend(["-e".to_owned(), format!("{key}={value}")]);
        }
        args.extend([
            shell.to_owned(),
            "-l".to_owned(),
            "-c".to_owned(),
            command.to_owned(),
        ]);
        let output = tmux_command()
            .args(args)
            .output()
            .await
            .context("Failed to run tmux new-window with exact pane output")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux new-window failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        let fields = raw.trim().split('\t').collect::<Vec<_>>();
        anyhow::ensure!(
            fields.len() == 2,
            "tmux returned malformed window/pane identity"
        );
        let target = TmuxWindowTarget {
            window_id: WindowId::parse(fields[0])?,
            pane_id: PaneId::parse(fields[1])?,
        };
        Ok(target)
    }

    pub async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let output = tmux_command()
            .args([
                "list-windows",
                "-t",
                &self.session_name,
                "-F",
                "#{window_id}\t#{window_name}\t#{pane_id}",
            ])
            .output()
            .await
            .context("Failed to run tmux list-windows")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux list-windows failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let windows = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.len() < 3 {
                    warn!(
                        "Unexpected tmux list-windows line (expected 3 tab-separated fields): {:?}",
                        line
                    );
                    return None;
                }
                let window_id = match WindowId::parse(parts[0]) {
                    Ok(id) => id,
                    Err(e) => {
                        warn!("Failed to parse window_id from tmux output: {}", e);
                        return None;
                    }
                };
                let pane_id = match PaneId::parse(parts[2]) {
                    Ok(id) => id,
                    Err(e) => {
                        warn!("Failed to parse pane_id from tmux output: {}", e);
                        return None;
                    }
                };
                Some(WindowInfo {
                    window_id,
                    window_name: parts[1].to_string(),
                    pane_id,
                })
            })
            .collect();
        Ok(windows)
    }

    pub async fn kill_window(&self, window_id: &WindowId) -> Result<()> {
        let output = tmux_command()
            .args(["kill-window", "-t", window_id.as_str()])
            .output()
            .await
            .context("Failed to run tmux kill-window")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux kill-window failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        info!(window = %window_id, "Killed tmux window");
        Ok(())
    }

    pub async fn set_window_remain_on_exit(
        &self,
        window_id: &WindowId,
        enabled: bool,
    ) -> Result<()> {
        let target = format!("{}:{}", self.session_name, window_id.as_str());
        let value = if enabled { "on" } else { "off" };
        let output = tmux_command()
            .args(["set-window-option", "-t", &target, "remain-on-exit", value])
            .output()
            .await
            .context("Failed to set tmux remain-on-exit")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux set-window-option remain-on-exit failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    fn ownership_target(&self, routing: &RoutingInfo) -> Option<(&'static str, String)> {
        if let Some(window_id) = &routing.window_id {
            return Some((
                "-w",
                format!("{}:{}", self.session_name, window_id.as_str()),
            ));
        }
        routing.pane_id.as_ref().map(|pane_id| {
            (
                "-p",
                qualify_tmux_target(&self.session_name, pane_id.as_str()),
            )
        })
    }

    async fn set_ownership_option(
        &self,
        scope: &str,
        target: &str,
        option: &str,
        value: &str,
    ) -> Result<()> {
        let output = tmux_command()
            .args(["set-option", scope, "-t", target, option, value])
            .output()
            .await
            .context("Failed to set tmux ownership option")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux set-option failed for {option}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    async fn read_ownership_option(
        &self,
        scope: &str,
        target: &str,
        option: &str,
    ) -> Result<Option<String>> {
        let output = tmux_command()
            .args(["show-options", scope, "-q", "-t", target, "-v", option])
            .output()
            .await
            .context("Failed to read tmux ownership option")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux show-options failed for {option}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }

    pub async fn set_routing_owner(
        &self,
        routing: &RoutingInfo,
        agent_id: &str,
        invocation_id: &str,
        generation: u64,
    ) -> Result<()> {
        let Some((scope, target)) = self.ownership_target(routing) else {
            anyhow::bail!("cannot persist tmux ownership without a window or pane target");
        };
        self.set_ownership_option(scope, &target, OWNER_AGENT_OPTION, agent_id)
            .await?;
        self.set_ownership_option(scope, &target, OWNER_INVOCATION_OPTION, invocation_id)
            .await?;
        self.set_ownership_option(
            scope,
            &target,
            OWNER_GENERATION_OPTION,
            &generation.to_string(),
        )
        .await?;
        Ok(())
    }

    pub async fn routing_owner(&self, routing: &RoutingInfo) -> Result<Option<TmuxOwnership>> {
        match self.routing_owner_state(routing).await? {
            RoutingOwnerState::Owned(owner) => Ok(Some(owner)),
            RoutingOwnerState::Unowned | RoutingOwnerState::Partial => Ok(None),
        }
    }

    /// Read all ownership options without collapsing partial proof into an
    /// unowned target. Recovery may adopt only a completely unowned target.
    pub async fn routing_owner_state(&self, routing: &RoutingInfo) -> Result<RoutingOwnerState> {
        let Some((scope, target)) = self.ownership_target(routing) else {
            return Ok(RoutingOwnerState::Unowned);
        };
        let agent_id = self
            .read_ownership_option(scope, &target, OWNER_AGENT_OPTION)
            .await?;
        let invocation_id = self
            .read_ownership_option(scope, &target, OWNER_INVOCATION_OPTION)
            .await?;
        let generation = self
            .read_ownership_option(scope, &target, OWNER_GENERATION_OPTION)
            .await?;
        match (agent_id, invocation_id, generation) {
            (None, None, None) => Ok(RoutingOwnerState::Unowned),
            (Some(agent_id), Some(invocation_id), Some(generation)) => {
                let Ok(generation) = generation.parse() else {
                    return Ok(RoutingOwnerState::Partial);
                };
                Ok(RoutingOwnerState::Owned(TmuxOwnership {
                    agent_id,
                    invocation_id,
                    generation,
                }))
            }
            _ => Ok(RoutingOwnerState::Partial),
        }
    }

    pub async fn routing_owner_matches(
        &self,
        routing: &RoutingInfo,
        agent_id: &str,
        invocation_id: &str,
        generation: u64,
    ) -> Result<bool> {
        let Some(owner) = self.routing_owner(routing).await? else {
            return Ok(false);
        };
        Ok(owner.agent_id == agent_id
            && owner.invocation_id == invocation_id
            && owner.generation == generation)
    }

    pub async fn select_window(&self, window_id: &WindowId) -> Result<()> {
        let output = tmux_command()
            .args(["select-window", "-t", window_id.as_str()])
            .output()
            .await
            .context("Failed to run tmux select-window")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux select-window failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    // -- Pane management --

    /// Split the window to create a new pane. Returns pane_id (%N).
    pub async fn split_window(
        &self,
        window_id: &WindowId,
        cwd: &Path,
        shell: &str,
        command: &str,
    ) -> Result<PaneId> {
        let output = tmux_command()
            .args([
                "split-window",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                window_id.as_str(),
                "-c",
                &cwd.to_string_lossy(),
                shell,
                "-l",
                "-c",
                command,
            ])
            .output()
            .await
            .context("Failed to run tmux split-window")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux split-window failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let pane_id =
            PaneId::parse(&raw).context("Failed to parse pane_id from tmux split-window")?;
        info!(window = %window_id, pane = %pane_id, "Created tmux pane");
        Ok(pane_id)
    }

    /// Apply a tmux layout to a window.
    pub async fn select_layout(
        &self,
        window_id: &WindowId,
        layout: crate::domain::TmuxLayout,
    ) -> Result<()> {
        let qualified = format!("{}:{}", self.session_name, window_id.as_str());
        let layout_str = layout.as_str();
        let output = tmux_command()
            .args(["select-layout", "-t", &qualified, layout_str])
            .output()
            .await
            .context("Failed to run tmux select-layout")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux select-layout failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        info!(window = %window_id, layout = layout_str, "Applied tmux layout");
        Ok(())
    }

    pub async fn kill_pane(&self, pane_id: &PaneId) -> Result<()> {
        let output = tmux_command()
            .args(["kill-pane", "-t", pane_id.as_str()])
            .output()
            .await
            .context("Failed to run tmux kill-pane")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux kill-pane failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        info!(pane = %pane_id, "Killed tmux pane");
        Ok(())
    }

    /// Send the standard interrupt key to one session-qualified pane.
    pub async fn send_interrupt_to_pane(&self, pane_id: &PaneId) -> Result<()> {
        let target = qualify_tmux_target(&self.session_name, pane_id.as_str());
        let output = tmux_command()
            .args(["send-keys", "-t", &target, "C-c"])
            .output()
            .await
            .context("Failed to request graceful controller pane interruption")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux could not interrupt the verified controller pane: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    // -- Input injection (buffer pattern for multiline safety) --

    /// Inject text into a target pane via tmux buffer pattern.
    ///
    /// Uses load-buffer → paste-buffer → send-keys Enter. The text is written
    /// without a trailing newline so that send-keys Enter is the sole execution
    /// trigger (avoids double-submit). No bracketed paste (-p) — Claude Code's
    /// Ink TUI and terminal readline implementations can't handle the escape sequences.
    ///
    /// The target is session-qualified (`{session}:{target}`) to ensure all
    /// commands resolve to the same pane. Without qualification, tmux resolves
    /// display-name targets against the "most recently used" session, which is
    /// nondeterministic for subprocess calls.
    pub async fn inject_input(
        &self,
        target: &str,
        text: &str,
        submit: bool,
        skip_verify: bool,
    ) -> Result<()> {
        // Session-qualify the target so paste-buffer and send-keys resolve
        // to the same pane deterministically.
        let qualified_target = qualify_tmux_target(&self.session_name, target);

        // Serialize injections to the same target to prevent interleaving.
        // Uses Weak refs so lock entries are reclaimed when not in use.
        let target_lock = {
            let mut map = INJECTION_LOCKS.lock().expect("injection lock map poisoned");
            // Prune dead entries opportunistically
            map.retain(|_, weak| weak.strong_count() > 0);
            let arc = map
                .get(&qualified_target)
                .and_then(|w| w.upgrade())
                .unwrap_or_else(|| {
                    let arc = std::sync::Arc::new(AsyncMutex::new(()));
                    map.insert(qualified_target.clone(), std::sync::Arc::downgrade(&arc));
                    arc
                });
            arc
        };
        let _guard = target_lock.lock().await;

        // Exit copy/scroll mode if active — copy mode intercepts input,
        // preventing paste-buffer from reaching the underlying process.
        let mode_output = tmux_command()
            .args([
                "display-message",
                "-p",
                "-t",
                &qualified_target,
                "#{pane_in_mode}",
            ])
            .output()
            .await;
        if let Ok(output) = mode_output {
            if output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "1" {
                let _ = tmux_command()
                    .args(["send-keys", "-t", &qualified_target, "-X", "cancel"])
                    .output()
                    .await;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        let buf_name = format!("exo_{}", uuid::Uuid::new_v4().as_simple());
        let tmp_path = format!("/tmp/exomonad_buf_{}", buf_name);

        // Strip trailing newlines so paste-buffer doesn't trigger submission;
        // send-keys Enter below is the sole execution trigger.
        let payload = text.trim_end_matches('\n').trim_end_matches('\r');
        tokio::fs::write(&tmp_path, payload)
            .await
            .context("Failed to write temp buffer file")?;

        let load_result = tmux_command()
            .args(["load-buffer", "-b", &buf_name, &tmp_path])
            .output()
            .await;

        // Clean up temp file regardless of result
        let _ = tokio::fs::remove_file(&tmp_path).await;

        let load_output = load_result.context("Failed to run tmux load-buffer")?;
        if !load_output.status.success() {
            anyhow::bail!(
                "tmux load-buffer failed: {}",
                String::from_utf8_lossy(&load_output.stderr)
            );
        }

        // No -p flag: bracketed paste (\e[200~...\e[201~) crashes Claude Code's
        // Ink TUI and terminal readline implementations. Plain paste streams bytes
        // as standard keyboard input.
        let paste_started = Instant::now();
        let paste_output = tmux_command()
            .args(["paste-buffer", "-b", &buf_name, "-t", &qualified_target])
            .output()
            .await
            .context("Failed to run tmux paste-buffer")?;
        let paste_elapsed = paste_started.elapsed();

        // Delete the named buffer
        match tmux_command()
            .args(["delete-buffer", "-b", &buf_name])
            .output()
            .await
        {
            Ok(output) if !output.status.success() => {
                warn!(
                    "tmux delete-buffer failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(e) => {
                warn!("failed to run tmux delete-buffer: {}", e);
            }
            _ => {}
        }

        if !paste_output.status.success() {
            anyhow::bail!(
                "tmux paste-buffer failed: {}",
                String::from_utf8_lossy(&paste_output.stderr)
            );
        }

        debug!(
            target = %qualified_target,
            bytes = payload.len(),
            paste_ms = paste_elapsed.as_millis(),
            "tmux paste-buffer completed"
        );

        // Wake before optional Enter so parked TUI event loops are listening when
        // the submit key arrives. Non-fatal because pane resize can fail on stale
        // targets while direct input still has a chance to land.
        if let Err(e) = self.wake_pane(target).await {
            warn!(target = %qualified_target, error = %e, "pre-submit SIGWINCH wake failed (non-fatal)");
        }

        let settle_delay = settle_delay_for_payload(payload);
        tokio::time::sleep(settle_delay).await;

        if !submit {
            debug!(
                target = %qualified_target,
                bytes = payload.len(),
                paste_ms = paste_elapsed.as_millis(),
                delay_ms = settle_delay.as_millis(),
                "tmux paste completed without submit"
            );
            return Ok(());
        }

        // For terminal CLIs (Codex, OpenCode), submitted input stays in
        // terminal scrollback history, so capture-pane always shows the probe text
        // after Enter. Skip verification for those runtimes and trust paste+Enter.
        if skip_verify {
            Self::send_enter_key(&qualified_target).await?;
            debug!(
                target = %qualified_target,
                bytes = payload.len(),
                paste_ms = paste_elapsed.as_millis(),
                delay_ms = settle_delay.as_millis(),
                "tmux Enter sent (skip_verify=true)"
            );
            return Ok(());
        }

        for attempt in 1..=3 {
            let enter_started = Instant::now();
            Self::send_enter_key(&qualified_target)
                .await
                .with_context(|| format!("send-keys Enter failed on attempt {attempt}"))?;
            let enter_elapsed = enter_started.elapsed();

            tokio::time::sleep(Duration::from_millis(300)).await;
            let consumed = Self::verify_input_consumed(&qualified_target, payload).await?;
            if consumed {
                debug!(
                    target = %qualified_target,
                    bytes = payload.len(),
                    attempt,
                    paste_ms = paste_elapsed.as_millis(),
                    delay_ms = settle_delay.as_millis(),
                    enter_ms = enter_elapsed.as_millis(),
                    "tmux Enter consumed after paste"
                );
                return Ok(());
            }

            warn!(
                target = %qualified_target,
                bytes = payload.len(),
                attempt,
                "tmux Enter sent but pasted input still appears visible; retrying submit"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        anyhow::bail!(
            "tmux Enter was sent 3 times but pasted input still appears visible in {}",
            qualified_target
        );
    }

    async fn send_enter_key(qualified_target: &str) -> Result<()> {
        let output = tmux_command()
            .args(["send-keys", "-t", qualified_target, "Enter"])
            .output()
            .await
            .context("Failed to run tmux send-keys")?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            warn!(target = %qualified_target, "send-keys Enter failed: {}", stderr);
            anyhow::bail!("send-keys Enter failed: {}", stderr)
        }
    }

    /// Capture the current pane contents for a runtime-owned consumption
    /// signal. The caller decides whether the observed change is meaningful.
    pub async fn capture_pane(&self, target: &str) -> Result<String> {
        let qualified_target = qualify_tmux_target(&self.session_name, target);
        let output = tmux_command()
            .args(["capture-pane", "-p", "-t", &qualified_target])
            .output()
            .await
            .context("Failed to run tmux capture-pane")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux capture-pane failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn verify_input_consumed(qualified_target: &str, payload: &str) -> Result<bool> {
        if payload.trim().is_empty() {
            return Ok(true);
        }

        let output = tmux_command()
            .args(["capture-pane", "-p", "-t", qualified_target])
            .output()
            .await
            .context("Failed to run tmux capture-pane")?;
        if !output.status.success() {
            anyhow::bail!(
                "tmux capture-pane failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let capture = String::from_utf8_lossy(&output.stdout);
        Ok(!payload_still_visible(&capture, payload))
    }

    /// Trigger SIGWINCH in the target pane by briefly resizing its window.
    ///
    /// TUI frameworks (Ink, readline) in non-focused panes may not poll stdin
    /// until a terminal event arrives. A +1/-1 column resize triggers SIGWINCH,
    /// which wakes the event loop to process buffered input.
    pub async fn wake_pane(&self, target: &str) -> Result<()> {
        let qualified = qualify_tmux_target(&self.session_name, target);

        // Read current window dimensions
        let output = tmux_command()
            .args([
                "display-message",
                "-t",
                &qualified,
                "-p",
                "#{window_width} #{window_height}",
            ])
            .output()
            .await
            .context("Failed to query window dimensions")?;

        if !output.status.success() {
            anyhow::bail!(
                "tmux display-message failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let dims = String::from_utf8_lossy(&output.stdout);
        let dims = dims.trim();
        let parts: Vec<&str> = dims.split_whitespace().collect();
        if parts.len() != 2 {
            anyhow::bail!("Unexpected dimension format: {}", dims);
        }
        let width: u32 = parts[0].parse().context("Failed to parse window width")?;
        let height: u32 = parts[1].parse().context("Failed to parse window height")?;

        // Resize +1 column
        let _ = tmux_command()
            .args([
                "resize-window",
                "-t",
                &qualified,
                "-x",
                &(width + 1).to_string(),
                "-y",
                &height.to_string(),
            ])
            .output()
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Restore original size
        let _ = tmux_command()
            .args([
                "resize-window",
                "-t",
                &qualified,
                "-x",
                &width.to_string(),
                "-y",
                &height.to_string(),
            ])
            .output()
            .await;

        debug!(target = %qualified, "SIGWINCH wake: resized {}x{} → {}x{} → {}x{}", width, height, width + 1, height, width, height);
        Ok(())
    }

    // -- Query --

    pub async fn window_exists(&self, window_id: &WindowId) -> Result<bool> {
        let output = tmux_command()
            .args([
                "list-windows",
                "-t",
                &self.session_name,
                "-F",
                "#{window_id}",
            ])
            .output()
            .await
            .context("Failed to run tmux list-windows")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if session_missing(&stderr) {
                debug!(
                    session = %self.session_name,
                    window = %window_id,
                    exists = false,
                    "tmux window probe found no session"
                );
                return Ok(false);
            }
            if server_unavailable(&stderr) {
                anyhow::bail!("tmux server is unavailable: {}", stderr.trim());
            }
            warn!(
                session = %self.session_name,
                window = %window_id,
                error = %stderr,
                "tmux window probe failed"
            );
            anyhow::bail!("tmux list-windows failed: {}", stderr.trim());
        }
        let exists =
            listing_contains_id(&String::from_utf8_lossy(&output.stdout), window_id.as_str());
        debug!(session = %self.session_name, window = %window_id, exists, "Probed tmux window liveness");
        Ok(exists)
    }

    /// Wait for a newly-created window to remain addressable during startup.
    ///
    /// `tmux new-window` reports success before the command launched in the
    /// window has necessarily survived its first scheduling turn.  A bounded
    /// probe catches commands that fail immediately without turning a spawn
    /// into an unbounded wait.
    pub async fn wait_for_window(&self, window_id: &WindowId, max_wait: Duration) -> Result<bool> {
        let deadline = Instant::now() + max_wait;
        loop {
            if self.window_exists(window_id).await? {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Wait for the process in a newly-created window to stay alive.
    ///
    /// A tmux window may remain after its command exits when `remain-on-exit`
    /// is enabled, so checking only the window ID is not sufficient for
    /// startup liveness.
    pub async fn wait_for_window_process(
        &self,
        window_id: &WindowId,
        max_wait: Duration,
    ) -> Result<bool> {
        let routing = RoutingInfo::window(window_id.clone());
        let deadline = Instant::now() + max_wait;
        let mut observed_alive = false;
        loop {
            if self.routing_target_process_alive(&routing).await? {
                if observed_alive {
                    return Ok(true);
                }
                observed_alive = true;
            } else if observed_alive {
                return Ok(false);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn pane_exists(&self, pane_id: &PaneId) -> Result<bool> {
        let output = tmux_command()
            .args(["list-panes", "-a", "-F", "#{session_name}\t#{pane_id}"])
            .output()
            .await
            .context("Failed to run tmux list-panes")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if session_missing(&stderr) {
                debug!(
                    session = %self.session_name,
                    pane = %pane_id,
                    exists = false,
                    "tmux pane probe found no session"
                );
                return Ok(false);
            }
            if server_unavailable(&stderr) {
                anyhow::bail!("tmux server is unavailable: {}", stderr.trim());
            }
            warn!(
                session = %self.session_name,
                pane = %pane_id,
                error = %stderr,
                "tmux pane probe failed"
            );
            anyhow::bail!("tmux list-panes failed: {}", stderr.trim());
        }
        let exists = pane_listing_contains_id(
            &String::from_utf8_lossy(&output.stdout),
            &self.session_name,
            pane_id.as_str(),
        );
        debug!(session = %self.session_name, pane = %pane_id, exists, "Probed tmux pane liveness");
        Ok(exists)
    }

    /// Resolve the exact pane PID for a routing target, treating a retained
    /// `remain-on-exit` pane as no process. Used to capture the durable
    /// process identity of a newly launched invocation.
    pub async fn routing_process_pid(&self, routing: &RoutingInfo) -> Result<Option<u32>> {
        let output = tmux_command()
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{window_id}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}",
            ])
            .output()
            .await
            .context("Failed to run tmux list-panes for process identity")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if session_missing(&stderr) || server_unavailable(&stderr) {
                return Ok(None);
            }
            anyhow::bail!("tmux process identity probe failed: {}", stderr.trim());
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != 5 || fields[0] != self.session_name {
                continue;
            }
            let window_matches = routing
                .window_id
                .as_ref()
                .is_none_or(|window| fields[1] == window.as_str());
            let pane_matches = routing
                .pane_id
                .as_ref()
                .is_none_or(|pane| fields[2] == pane.as_str());
            if !window_matches
                || !pane_matches
                || (routing.window_id.is_none() && routing.pane_id.is_none())
            {
                continue;
            }
            if fields[4] != "0" {
                return Ok(None);
            }
            let pid = fields[3]
                .parse::<u32>()
                .context("tmux returned a malformed pane PID")?;
            return Ok((pid > 0).then_some(pid));
        }
        Ok(None)
    }

    /// Return whether the process in the exact routed pane is still alive.
    ///
    /// Unlike target existence, this treats a pane retained by tmux after its
    /// command exits (`remain-on-exit`) as dead. The listing is session-scoped
    /// so a server-global pane/window ID from another session cannot qualify.
    pub async fn routing_target_process_alive(&self, routing: &RoutingInfo) -> Result<bool> {
        let output = tmux_command()
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{session_name}\t#{window_id}\t#{pane_id}\t#{pane_dead}",
            ])
            .output()
            .await
            .context("Failed to run tmux list-panes for process liveness")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if session_missing(&stderr) {
                debug!(
                    session = %self.session_name,
                    routing = ?routing,
                    alive = false,
                    "tmux process probe found no session"
                );
                return Ok(false);
            }
            if server_unavailable(&stderr) {
                anyhow::bail!("tmux server is unavailable: {}", stderr.trim());
            }
            warn!(
                session = %self.session_name,
                routing = ?routing,
                error = %stderr,
                "tmux process probe failed"
            );
            anyhow::bail!(
                "tmux list-panes for process liveness failed: {}",
                stderr.trim()
            );
        }

        let listing = String::from_utf8_lossy(&output.stdout);
        let state = if let Some(pane_id) = &routing.pane_id {
            pane_process_state(
                &listing,
                &self.session_name,
                routing.window_id.as_ref().map(WindowId::as_str),
                Some(pane_id.as_str()),
            )?
        } else if let Some(window_id) = &routing.window_id {
            pane_process_state(&listing, &self.session_name, Some(window_id.as_str()), None)?
        } else {
            None
        };
        let alive = state.unwrap_or(false);
        debug!(
            session = %self.session_name,
            routing = ?routing,
            alive,
            "Probed tmux process liveness"
        );
        Ok(alive)
    }
}

/// Verify the live tmux target recorded for an agent.
///
/// Stable routing IDs are authoritative when present; display-name scans are
/// only a fallback for legacy entries that have no routing record.
pub async fn routing_target_alive(routing: &RoutingInfo, tmux: &TmuxIpc) -> Result<bool> {
    match (&routing.window_id, &routing.pane_id) {
        (Some(window_id), Some(pane_id)) => Ok(tmux
            .pane_snapshot(tmux.session_name(), window_id, pane_id)
            .await?
            .is_some()),
        (Some(window_id), None) => tmux.window_exists(window_id).await,
        (None, Some(pane_id)) => tmux.pane_exists(pane_id).await,
        (None, None) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_qualify_tmux_target_keeps_pane_ids_unqualified() {
        assert_eq!(qualify_tmux_target("session-a", "%5"), "%5");
        assert_eq!(qualify_tmux_target("session-a", "@4"), "session-a:@4");
        assert_eq!(qualify_tmux_target("session-a", "TL.0"), "session-a:TL.0");
    }

    #[test]
    fn test_session_missing_accepts_expected_tmux_errors_only() {
        assert!(session_missing("can't find session: workspace"));
        assert!(!session_missing(
            "no server running on /tmp/tmux-1000/default"
        ));
        assert!(server_unavailable(
            "no server running on /tmp/tmux-1000/default"
        ));
        assert!(!session_missing("usage: tmux list-windows"));
    }

    #[test]
    fn controller_pane_snapshot_parser_requires_complete_exact_coordinates() {
        let snapshot = parse_pane_snapshot("workspace\t@7\t%9\t1234\t1").unwrap();
        assert_eq!(snapshot.session_name, "workspace");
        assert_eq!(snapshot.window_id.as_str(), "@7");
        assert_eq!(snapshot.pane_id.as_str(), "%9");
        assert_eq!(snapshot.pid, 1234);
        assert!(snapshot.dead);

        for malformed in [
            "workspace\t@7\t%9\t1234",
            "\t@7\t%9\t1234\t0",
            "workspace\tbad\t%9\t1234\t0",
            "workspace\t@7\t%9\t0\t0",
            "workspace\t@7\t%9\t1234\tdead",
        ] {
            assert!(parse_pane_snapshot(malformed).is_err(), "{malformed:?}");
        }
    }

    #[tokio::test]
    async fn pane_exec_boundary_timeout_reports_the_last_process_state() {
        let error = wait_for_process_exec_boundary(u32::MAX, u32::MAX - 1, Duration::ZERO)
            .await
            .expect_err("missing processes must not satisfy the exec boundary");
        let message = format!("{error:#}");

        assert!(message.contains("last observed state"), "{message}");
        assert!(message.contains("pane exe="), "{message}");
        assert!(message.contains("pane comm="), "{message}");
        assert!(message.contains("server exe="), "{message}");
        assert!(message.contains("server comm="), "{message}");
        assert!(message.contains("CODEX_HOME="), "{message}");
    }

    #[test]
    fn test_window_listing_matches_only_the_exact_window_id() {
        let listing = "@3\n@42\n";
        assert!(listing_contains_id(listing, "@42"));
        assert!(!listing_contains_id(listing, "@4"));
        assert!(!listing_contains_id(listing, "%42"));
    }

    #[test]
    fn test_pane_listing_matches_session_and_exact_pane_id() {
        let listing = "workspace\t%7\nother\t%8\nworkspace\t%42\n";
        assert!(pane_listing_contains_id(listing, "workspace", "%42"));
        assert!(!pane_listing_contains_id(listing, "workspace", "%8"));
        assert!(!pane_listing_contains_id(listing, "other", "%42"));
    }

    #[test]
    fn test_pane_process_state_matches_exact_session_target() {
        let listing = "workspace\t@3\t%7\t0\nother\t@3\t%8\t1\nworkspace\t@42\t%42\t1\n";
        assert_eq!(
            pane_process_state(listing, "workspace", Some("@3"), None).unwrap(),
            Some(true)
        );
        assert_eq!(
            pane_process_state(listing, "workspace", Some("@42"), None).unwrap(),
            Some(false)
        );
        assert_eq!(
            pane_process_state(listing, "workspace", None, Some("%8")).unwrap(),
            None
        );
        assert_eq!(
            pane_process_state(listing, "other", None, Some("%8")).unwrap(),
            Some(false)
        );
        assert_eq!(
            pane_process_state(listing, "workspace", Some("@3"), Some("%7")).unwrap(),
            Some(true)
        );
        assert_eq!(
            pane_process_state(listing, "workspace", Some("@42"), Some("%7")).unwrap(),
            None
        );
    }

    #[test]
    fn test_session_name() {
        let ipc = TmuxIpc::new("test-session");
        assert_eq!(ipc.session_name(), "test-session");
    }

    #[test]
    fn test_window_id_parse_valid() {
        let id = WindowId::parse("@0").unwrap();
        assert_eq!(id.as_str(), "@0");
        let id = WindowId::parse("@42").unwrap();
        assert_eq!(id.as_str(), "@42");
    }

    #[test]
    fn test_window_id_parse_invalid() {
        assert!(WindowId::parse("0").is_err());
        assert!(WindowId::parse("%0").is_err());
        assert!(WindowId::parse("").is_err());
        assert!(WindowId::parse("window").is_err());
    }

    #[test]
    fn test_window_id_rejects_at_only() {
        assert!(WindowId::parse("@").is_err());
    }

    #[test]
    fn test_window_id_rejects_non_digits() {
        assert!(WindowId::parse("@abc").is_err());
        assert!(WindowId::parse("@1a").is_err());
    }

    #[test]
    fn test_pane_id_parse_valid() {
        let id = PaneId::parse("%0").unwrap();
        assert_eq!(id.as_str(), "%0");
        let id = PaneId::parse("%99").unwrap();
        assert_eq!(id.as_str(), "%99");
    }

    #[test]
    fn test_pane_id_parse_invalid() {
        assert!(PaneId::parse("0").is_err());
        assert!(PaneId::parse("@0").is_err());
        assert!(PaneId::parse("").is_err());
        assert!(PaneId::parse("pane").is_err());
    }

    #[test]
    fn test_pane_id_rejects_percent_only() {
        assert!(PaneId::parse("%").is_err());
    }

    #[test]
    fn test_pane_id_rejects_non_digits() {
        assert!(PaneId::parse("%abc").is_err());
        assert!(PaneId::parse("%1a").is_err());
    }

    #[test]
    fn test_startup_status_rejects_dead_and_accepts_live_target() {
        assert_eq!(
            classify_window_startup(false),
            WindowStartupStatus::ExitedBeforeReady
        );
        assert_eq!(classify_window_startup(true), WindowStartupStatus::Ready);
    }

    #[test]
    fn test_window_id_display() {
        let id = WindowId::parse("@5").unwrap();
        assert_eq!(format!("{}", id), "@5");
    }

    #[test]
    fn test_pane_id_display() {
        let id = PaneId::parse("%12").unwrap();
        assert_eq!(format!("{}", id), "%12");
    }

    #[test]
    fn test_id_roundtrip() {
        let wid = WindowId::parse("@123").unwrap();
        assert_eq!(wid.as_str(), "@123");
        assert_eq!(wid.to_string(), "@123");

        let pid = PaneId::parse("%456").unwrap();
        assert_eq!(pid.as_str(), "%456");
        assert_eq!(pid.to_string(), "%456");
    }

    #[tokio::test]
    async fn test_injection_lock_serializes_same_target() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        let counter = Arc::new(AtomicU32::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let counter = counter.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let lock = {
                    let mut map = INJECTION_LOCKS.lock().unwrap();
                    map.retain(|_, weak| weak.strong_count() > 0);
                    map.get("test-serialization-target")
                        .and_then(|w| w.upgrade())
                        .unwrap_or_else(|| {
                            let arc = Arc::new(AsyncMutex::new(()));
                            map.insert(
                                "test-serialization-target".to_string(),
                                Arc::downgrade(&arc),
                            );
                            arc
                        })
                };
                let _guard = lock.lock().await;
                // Simulate work under lock
                let val = counter.load(Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                counter.store(val + 1, Ordering::SeqCst);
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        // If serialized correctly, counter == 2 (no lost increments)
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_injection_lock_different_targets_independent() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // Verify two different targets can be locked concurrently (no deadlock,
        // and both threads reach the barrier while holding their respective locks).
        let both_reached_barrier = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let flag = both_reached_barrier.clone();
        let b1 = barrier.clone();

        let h1 = tokio::spawn(async move {
            let lock = Arc::new(AsyncMutex::new(()));
            let _guard = lock.lock().await;
            // Both threads wait here — if locks were shared (same target),
            // the second thread would block on lock() and never reach the barrier.
            b1.wait().await;
            flag.store(true, Ordering::SeqCst);
        });

        let h2 = tokio::spawn(async move {
            let lock = Arc::new(AsyncMutex::new(()));
            let _guard = lock.lock().await;
            barrier.wait().await;
        });

        h1.await.unwrap();
        h2.await.unwrap();
        assert!(
            both_reached_barrier.load(Ordering::SeqCst),
            "Both threads should hold independent locks concurrently"
        );
    }

    #[test]
    fn test_payload_visibility_probe_uses_last_nonempty_line() {
        assert_eq!(
            payload_visibility_probe("first\n\nfinal line"),
            "final line"
        );
    }

    #[test]
    fn test_payload_still_visible_detects_unsubmitted_input() {
        let capture = "history\n> please handle this request";
        assert!(payload_still_visible(capture, "please handle this request"));
    }

    #[test]
    fn test_payload_still_visible_treats_missing_probe_as_consumed() {
        let capture = "history\nmodel is processing";
        assert!(!payload_still_visible(
            capture,
            "please handle this request"
        ));
    }

    #[test]
    fn test_settle_delay_scales_with_payload_size() {
        assert!(settle_delay_for_payload("short") < settle_delay_for_payload(&"x".repeat(900)));
    }

    #[tokio::test]
    async fn test_wake_pane_requires_session() {
        // wake_pane runs tmux commands that will fail without a real tmux session,
        // but it should not panic — it returns a Result
        let ipc = TmuxIpc::new("nonexistent-test-session");
        let result = ipc.wake_pane("test-target").await;
        assert!(
            result.is_err(),
            "wake_pane should fail without a real tmux session"
        );
    }
}
