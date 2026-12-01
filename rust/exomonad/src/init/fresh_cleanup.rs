//! Supported, audited cleanup of obsolete branch evidence that blocks a fresh
//! plan.
//!
//! The command has two phases and both fail closed:
//!
//! 1. `inventory` is read-only. It derives every candidate from the same
//!    observation and gate code `init --recreate` uses, then records the exact
//!    observed evidence, a stable target id, and one evidence hash per target.
//! 2. `apply` names exact target ids, the inventory fingerprint, and a reason.
//!    Under the init lifecycle lock it re-inventories and compares evidence
//!    before changing anything. It archives the recoverable records, writes a
//!    backup ref at the actual head, journals every phase, and only then removes
//!    the worktree and local branch ref. Remote refs, identities, publication
//!    records, and history are never rewritten by the default PRESERVE-REMOTE
//!    mode; it records the exact remote head so a completed operation can
//!    retire the branch while the remote is retained. DELETE-REMOTE is a
//!    separate opt-in that deletes only the exact verified remote ref under a
//!    lease.

use super::{
    append_stale_invocation_recovery_as, build_recreate_plan_with_probe, classify_live_invocation,
    current_time_millis, delete_remote_branch_with_lease, durable_leaf_slice_state,
    git_branch_exists, git_ref_sha, read_invocation_conservatively, read_published_heads,
    recreate_forgejo_client, recreate_remote_name, recreate_root_branch, recreate_worktree_paths,
    remote_branch_sha, remote_is_configured, same_path, server_socket_is_healthy,
    worktree_is_dirty, Config, DurableSliceState, GateKind, GitWorktreeService, InvocationLiveness,
    LeafBranchCleanup, LivenessProbe, OrderedBranchCleanup, PublishedHead, StaleInvocationEvidence,
};
use anyhow::{bail, Context, Result};
use exomonad_core::domain::BranchName;
use exomonad_core::services::repo::get_repo_info;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::info;

const CLEANUP_SCHEMA_VERSION: u32 = 1;
const CLEANUP_ROOT: &str = ".exo/tl-loop/fresh-cleanup";
const BACKUP_REF_ROOT: &str = "refs/exo-cleanup";

/// CLI surface: `exomonad cleanup inventory|apply`.
#[derive(Debug, clap::Args)]
pub(crate) struct CleanupArgs {
    #[command(subcommand)]
    command: CleanupCommand,
}

#[derive(Debug, clap::Subcommand)]
enum CleanupCommand {
    /// List every candidate with its evidence hash and blocking reasons.
    Inventory {
        /// Project root (defaults to the current directory).
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        /// Write the inventory JSON here instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Apply one inventory authorization to the exact named targets.
    Apply {
        /// Project root (defaults to the current directory).
        #[arg(long, default_value = ".")]
        project_root: PathBuf,
        /// Inventory JSON produced by `cleanup inventory --out`.
        #[arg(long)]
        inventory: PathBuf,
        /// The exact fingerprint printed by that inventory.
        #[arg(long)]
        inventory_fingerprint: String,
        /// Exact target id to clean. Repeat for each target; unnamed targets
        /// are never touched.
        #[arg(long = "target", required = true)]
        targets: Vec<String>,
        /// Operator reason recorded in the immutable operation record.
        #[arg(long)]
        reason: String,
        /// Separate opt-in: delete the exact verified remote refs for the
        /// named targets after preserving their heads. Without this flag a
        /// remote ref is never deleted.
        #[arg(long)]
        delete_remote: bool,
    },
}

pub(crate) async fn run(args: CleanupArgs) -> Result<()> {
    match args.command {
        CleanupCommand::Inventory { project_root, out } => {
            let project_root = absolute_project_root(project_root)?;
            let config = Config::discover_from(&project_root, &|_| None)?;
            let inventory =
                build_inventory_with_probe(&project_root, &config, &CleanupProbe::default())
                    .await?;
            let rendered = serde_json::to_string_pretty(&inventory)?;
            match out {
                Some(path) => {
                    if let Some(parent) = path
                        .parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                    {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&path, format!("{rendered}\n"))?;
                    println!("{}", inventory.fingerprint);
                }
                None => println!("{rendered}"),
            }
        }
        CleanupCommand::Apply {
            project_root,
            inventory,
            inventory_fingerprint,
            targets,
            reason,
            delete_remote,
        } => {
            let bytes = std::fs::read(&inventory)
                .with_context(|| format!("read inventory {}", inventory.display()))?;
            let project_root = absolute_project_root(project_root)?;
            let observed: CleanupInventory = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse inventory {}", inventory.display()))?;
            if observed.fingerprint != inventory_fingerprint {
                bail!(
                    "inventory fingerprint {} does not match the supplied --inventory-fingerprint {}",
                    observed.fingerprint,
                    inventory_fingerprint
                );
            }
            let mut authorized = Vec::new();
            for id in &targets {
                let target = observed
                    .targets
                    .iter()
                    .find(|target| &target.id == id)
                    .with_context(|| format!("unknown cleanup target {id}"))?;
                authorized.push(AuthorizedTarget {
                    id: target.id.clone(),
                    evidence_sha256: target.evidence_sha256.clone(),
                });
            }
            let authorization = CleanupAuthorization {
                schema_version: CLEANUP_SCHEMA_VERSION,
                inventory_fingerprint: observed.fingerprint,
                reason,
                remote_mode: if delete_remote {
                    RemoteMode::DeleteRemote
                } else {
                    RemoteMode::PreserveRemote
                },
                targets: authorized,
            };
            let config = Config::discover_from(&project_root, &|_| None)?;
            let outcome = apply_with_probe(
                &project_root,
                &config,
                &authorization,
                &CleanupProbe::default(),
            )
            .await?;
            println!("{outcome}");
        }
    }
    Ok(())
}

/// PR state as observed by the caller. Tests inject it; production reads it
/// from Forgejo. A target that needs PR state is refused when it is
/// inaccessible, never guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PrLookup {
    Observed {
        state: PrState,
        head_sha: Option<String>,
        detail: String,
    },
    Inaccessible {
        detail: String,
    },
}

/// Injectable observations for deterministic tests. Production uses the
/// system tmux/process probe and queries Forgejo for PR state.
#[derive(Debug, Clone, Default)]
pub(crate) struct CleanupProbe {
    pub(crate) liveness: LivenessProbe,
    pub(crate) pr_lookups: Option<HashMap<u64, PrLookup>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HeadSource {
    #[default]
    Local,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RemoteMode {
    /// The default: preserve every remote ref and record the exact head.
    #[default]
    PreserveRemote,
    /// A separate opt-in that deletes the exact verified remote ref with a
    /// lease after its head is preserved in a backup ref.
    DeleteRemote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TargetKind {
    OrderedBranch,
    LeafBranch,
    BranchRef,
    Worktree,
    /// A branch that exists only on the remote. Its actual head is the remote
    /// head and it is preserved by fetching that object into a backup ref.
    RemoteBranch,
    /// A branch already retired by a completed cleanup operation. It is
    /// listed so the new inventory recognizes the prior operation instead of
    /// re-enumerating it as fresh residue.
    RetiredBranch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CleanupTarget {
    pub(crate) id: String,
    pub(crate) kind: TargetKind,
    pub(crate) branch: Option<String>,
    pub(crate) agent: Option<String>,
    pub(crate) worktree: Option<String>,
    pub(crate) actual_head: Option<String>,
    pub(crate) recorded_head: Option<String>,
    #[serde(default)]
    pub(crate) head_source: HeadSource,
    #[serde(default)]
    pub(crate) remote_name: Option<String>,
    #[serde(default)]
    pub(crate) remote_head: Option<String>,
    #[serde(default)]
    pub(crate) retired_by: Option<String>,
    pub(crate) pr_numbers: Vec<u64>,
    pub(crate) pr_state: Option<String>,
    pub(crate) pr_head: Option<String>,
    pub(crate) identity: String,
    pub(crate) durable_slice: String,
    pub(crate) invocation: String,
    pub(crate) dirty: bool,
    pub(crate) main_branch: bool,
    pub(crate) cleanable: bool,
    pub(crate) blocking_reasons: Vec<String>,
    pub(crate) evidence_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stale_invocation: Option<StaleInvocationEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CleanupInventory {
    pub(crate) schema_version: u32,
    pub(crate) fingerprint: String,
    pub(crate) targets: Vec<CleanupTarget>,
    #[serde(default)]
    pub(crate) global_blockers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthorizedTarget {
    pub(crate) id: String,
    pub(crate) evidence_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CleanupAuthorization {
    pub(crate) schema_version: u32,
    pub(crate) inventory_fingerprint: String,
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) remote_mode: RemoteMode,
    pub(crate) targets: Vec<AuthorizedTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CleanupApplyOutcome {
    Completed { operation_id: String },
    Resumed { operation_id: String },
    AlreadyComplete { operation_id: String },
}

impl std::fmt::Display for CleanupApplyOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed { operation_id } => {
                write!(formatter, "fresh cleanup completed: {operation_id}")
            }
            Self::Resumed { operation_id } => {
                write!(
                    formatter,
                    "fresh cleanup resumed and completed: {operation_id}"
                )
            }
            Self::AlreadyComplete { operation_id } => {
                write!(formatter, "fresh cleanup already complete: {operation_id}")
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OperationSnapshot {
    schema_version: u32,
    operation_id: String,
    authorization_sha256: String,
    authorization: CleanupAuthorization,
    targets: Vec<CleanupTarget>,
    created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEvent {
    at: u64,
    phase: String,
    target: Option<String>,
    detail: Option<String>,
    data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OperationTargetRecord {
    id: String,
    kind: TargetKind,
    branch: Option<String>,
    agent: Option<String>,
    worktree: Option<String>,
    actual_head: Option<String>,
    recorded_head: Option<String>,
    #[serde(default)]
    head_source: HeadSource,
    #[serde(default)]
    remote_name: Option<String>,
    #[serde(default)]
    remote_head: Option<String>,
    #[serde(default)]
    remote_mode: RemoteMode,
    pr_numbers: Vec<u64>,
    pr_state: Option<String>,
    pr_head: Option<String>,
    identity: String,
    identity_note: String,
    durable_slice: String,
    invocation: String,
    stale_invocation: Option<StaleInvocationEvidence>,
    backup_ref: Option<String>,
    archive_dir: Option<String>,
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
    phases: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OperationRecord {
    schema_version: u32,
    operation_id: String,
    authorization_sha256: String,
    inventory_fingerprint: String,
    reason: String,
    actor: String,
    started_at: u64,
    completed_at: Option<u64>,
    targets: Vec<OperationTargetRecord>,
}

impl std::fmt::Display for OperationRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "operation {} ({} target(s))",
            self.operation_id,
            self.targets.len()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Retirement {
    pub(crate) operation_id: String,
    pub(crate) actual_head: String,
    pub(crate) backup_ref: String,
    pub(crate) remote_mode: RemoteMode,
    pub(crate) remote_name: Option<String>,
    pub(crate) remote_head: Option<String>,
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

fn durable_slice_label(state: DurableSliceState) -> &'static str {
    match state {
        DurableSliceState::Unknown => "unknown",
        DurableSliceState::Skipped => "skipped",
        DurableSliceState::Merged => "merged",
        DurableSliceState::Other => "other",
    }
}

fn target_evidence_hash(target: &CleanupTarget) -> String {
    let mut copy = target.clone();
    copy.evidence_sha256.clear();
    sha256_hex(&serde_json::to_vec(&copy).expect("cleanup target serializes"))
}

fn inventory_fingerprint(targets: &[CleanupTarget], global_blockers: &[String]) -> String {
    let mut canonical = targets.to_vec();
    canonical.sort_by(|left, right| left.id.cmp(&right.id));
    let document = serde_json::json!({
        "schema_version": CLEANUP_SCHEMA_VERSION,
        "targets": canonical
            .iter()
            .map(|target| serde_json::json!({
                "id": target.id,
                "evidence_sha256": target.evidence_sha256,
            }))
            .collect::<Vec<_>>(),
        "global_blockers": global_blockers,
    });
    sha256_hex(&serde_json::to_vec(&document).expect("inventory fingerprint serializes"))
}

fn authorization_sha256(authorization: &CleanupAuthorization) -> Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(authorization)?))
}

fn operation_id_from_authorization(authorization: &CleanupAuthorization) -> Result<String> {
    let digest = authorization_sha256(authorization)?;
    Ok(digest[..32].to_owned())
}

fn cleanup_root(project_dir: &Path) -> PathBuf {
    project_dir.join(CLEANUP_ROOT)
}

/// Resolve the CLI's `--project-root` (default `.`) before any path is
/// compared. Ordered identities record an absolute `working_dir`, so a
/// relative root would make every ordered target look like a mismatched
/// identity and every absolute leaf worktree look like it is outside the
/// project. Resolving the root keeps the documented `exomonad cleanup ...`
/// invocation working from the repository root without changing any gate.
fn absolute_project_root(project_root: PathBuf) -> Result<PathBuf> {
    let absolute = if project_root.is_absolute() {
        project_root
    } else {
        std::env::current_dir()?.join(project_root)
    };
    // `Path` equality and `starts_with` compare `.` components literally, so a
    // root of `.` would still make `/repo/./.exo/...` differ from the absolute
    // `/repo/.exo/...` identity paths. Drop them while preserving `..` and the
    // absolute prefix.
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        if matches!(component, std::path::Component::CurDir) {
            continue;
        }
        normalized.push(component.as_os_str());
    }
    Ok(normalized)
}

fn operation_dir(project_dir: &Path, operation_id: &str) -> PathBuf {
    cleanup_root(project_dir).join(operation_id)
}

fn authorization_path(project_dir: &Path, operation_id: &str) -> PathBuf {
    operation_dir(project_dir, operation_id).join("authorization.json")
}

fn journal_path(project_dir: &Path, operation_id: &str) -> PathBuf {
    operation_dir(project_dir, operation_id).join("journal.jsonl")
}

fn operation_record_path(project_dir: &Path, operation_id: &str) -> PathBuf {
    operation_dir(project_dir, operation_id).join("operation.json")
}

fn archive_target_dir(project_dir: &Path, operation_id: &str, target_id: &str) -> PathBuf {
    let digest = sha256_hex(target_id.as_bytes());
    operation_dir(project_dir, operation_id)
        .join("targets")
        .join(format!("{}-{}", safe_component(target_id), &digest[..8]))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("atomic write target has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("fresh-cleanup"),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&temporary, bytes).with_context(|| format!("write {}", temporary.display()))?;
    std::fs::rename(&temporary, path).with_context(|| format!("publish {}", path.display()))?;
    Ok(())
}

fn append_journal(
    project_dir: &Path,
    operation_id: &str,
    phase: &str,
    target: Option<&str>,
    detail: Option<String>,
    data: Option<serde_json::Value>,
) -> Result<()> {
    use std::io::Write as _;
    let path = journal_path(project_dir, operation_id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let event = JournalEvent {
        at: current_time_millis() as u64,
        phase: phase.to_owned(),
        target: target.map(str::to_owned),
        detail,
        data,
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(&event)?)?;
    file.sync_all()?;
    Ok(())
}

fn read_journal(project_dir: &Path, operation_id: &str) -> Result<Vec<JournalEvent>> {
    let path = journal_path(project_dir, operation_id);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let event: JournalEvent = serde_json::from_str(line)
            .with_context(|| format!("parse {} line {}", path.display(), index + 1))?;
        events.push(event);
    }
    Ok(events)
}

fn journal_has(events: &[JournalEvent], phase: &str, target: Option<&str>) -> bool {
    events
        .iter()
        .any(|event| event.phase == phase && event.target.as_deref() == target)
}

fn read_operation_snapshot(
    project_dir: &Path,
    operation_id: &str,
) -> Result<Option<OperationSnapshot>> {
    let path = authorization_path(project_dir, operation_id);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(Some(
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?,
    ))
}

fn read_operation_record(
    project_dir: &Path,
    operation_id: &str,
) -> Result<Option<OperationRecord>> {
    let path = operation_record_path(project_dir, operation_id);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(Some(
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?,
    ))
}

fn incomplete_operations(project_dir: &Path) -> Result<Vec<OperationSnapshot>> {
    let root = cleanup_root(project_dir);
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", root.display())),
    };
    let mut snapshots = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let operation_id = entry.file_name().to_string_lossy().to_string();
        if operation_record_path(project_dir, &operation_id).exists() {
            continue;
        }
        if let Ok(Some(snapshot)) = read_operation_snapshot(project_dir, &operation_id) {
            snapshots.push(snapshot);
        }
    }
    Ok(snapshots)
}

fn git_update_ref(project_dir: &Path, reference: &str, head: &str) -> Result<()> {
    let output = std::process::Command::new("git")
        .args(["update-ref", reference, head])
        .current_dir(project_dir)
        .output()
        .context("failed to write cleanup backup ref")?;
    if !output.status.success() {
        bail!(
            "failed to write cleanup backup ref {reference} at {head}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn local_branches(project_dir: &Path) -> Result<Vec<String>> {
    let output = std::process::Command::new("git")
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .current_dir(project_dir)
        .output()
        .context("failed to list local branches")?;
    if !output.status.success() {
        bail!(
            "failed to list local branches: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn worktree_branch(path: &Path) -> Option<String> {
    std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|branch| !branch.is_empty())
}

async fn system_pr_lookups(
    project_dir: &Path,
    config: &Config,
    numbers: &BTreeSet<u64>,
) -> HashMap<u64, PrLookup> {
    let mut lookups = HashMap::new();
    if numbers.is_empty() {
        return lookups;
    }
    let client = match recreate_forgejo_client(project_dir, config) {
        Ok(Some(client)) => client,
        Ok(None) => {
            for number in numbers {
                lookups.insert(
                    *number,
                    PrLookup::Inaccessible {
                        detail: "no Forgejo client is configured for this project".to_owned(),
                    },
                );
            }
            return lookups;
        }
        Err(error) => {
            for number in numbers {
                lookups.insert(
                    *number,
                    PrLookup::Inaccessible {
                        detail: format!("cannot create a Forgejo client: {error:#}"),
                    },
                );
            }
            return lookups;
        }
    };
    let repo = match get_repo_info(project_dir).await {
        Ok(repo) => repo,
        Err(error) => {
            for number in numbers {
                lookups.insert(
                    *number,
                    PrLookup::Inaccessible {
                        detail: format!("cannot resolve the Forgejo repository: {error:#}"),
                    },
                );
            }
            return lookups;
        }
    };
    for number in numbers {
        let lookup = match client
            .get_pull_request(
                &repo.owner,
                &repo.repo,
                exomonad_core::domain::PRNumber::new(*number),
            )
            .await
        {
            Ok(pr) => {
                let state = if pr.merged {
                    PrState::Merged
                } else if pr.state == "open" {
                    PrState::Open
                } else {
                    PrState::Closed
                };
                PrLookup::Observed {
                    state,
                    head_sha: pr.head_sha,
                    detail: format!("Forgejo PR #{number} is {}", pr.state),
                }
            }
            Err(error) => PrLookup::Inaccessible {
                detail: format!("cannot read Forgejo PR #{number}: {error:#}"),
            },
        };
        lookups.insert(*number, lookup);
    }
    lookups
}

fn prs_allow_cleanup(numbers: &[u64], lookups: &HashMap<u64, PrLookup>) -> bool {
    !numbers.is_empty()
        && numbers.iter().all(|number| {
            matches!(
                lookups.get(number),
                Some(PrLookup::Observed {
                    state: PrState::Closed | PrState::Merged,
                    ..
                })
            )
        })
}

fn pr_blockers(numbers: &[u64], lookups: &HashMap<u64, PrLookup>) -> Vec<String> {
    let mut blockers = Vec::new();
    for number in numbers {
        match lookups.get(number) {
            Some(PrLookup::Observed {
                state: PrState::Open,
                ..
            }) => blockers.push(format!(
                "PR #{number} is open; fresh cleanup never removes an open publication"
            )),
            Some(PrLookup::Observed {
                state: PrState::Closed | PrState::Merged,
                ..
            }) => {}
            Some(PrLookup::Inaccessible { detail }) => {
                blockers.push(format!("PR #{number} state is inaccessible: {detail}"))
            }
            None => blockers.push(format!("PR #{number} state was not observed")),
        }
    }
    blockers
}

fn pr_summary(
    numbers: &[u64],
    lookups: &HashMap<u64, PrLookup>,
) -> (Option<String>, Option<String>) {
    let mut states = Vec::new();
    let mut heads = Vec::new();
    for number in numbers {
        match lookups.get(number) {
            Some(PrLookup::Observed {
                state, head_sha, ..
            }) => {
                states.push(match state {
                    PrState::Open => "open",
                    PrState::Closed => "closed",
                    PrState::Merged => "merged",
                });
                if let Some(head) = head_sha {
                    heads.push(head.clone());
                }
            }
            Some(PrLookup::Inaccessible { .. }) => states.push("inaccessible"),
            None => states.push("unobserved"),
        }
    }
    states.sort();
    states.dedup();
    heads.sort();
    heads.dedup();
    (
        (!states.is_empty()).then(|| states.join(",")),
        (!heads.is_empty()).then(|| heads.join(",")),
    )
}

fn gate_allows_explicit_cleanup(
    gate: GateKind,
    observation: &CleanupTarget,
    prs_allow: bool,
    stale_invocation: bool,
) -> bool {
    if observation.main_branch || observation.dirty {
        return false;
    }
    // The gate message is display-only. This decision matches the closed gate
    // kind; `Other` (an unclassified reason) is never overridable.
    match gate {
        GateKind::LiveInvocation => stale_invocation,
        GateKind::MissingIdentity => true,
        GateKind::HeadDrift | GateKind::PublicationEvidence => prs_allow,
        GateKind::WorktreeShape | GateKind::Dirty | GateKind::Other => false,
    }
}

async fn ordered_target(
    project_dir: &Path,
    cleanup: &OrderedBranchCleanup,
    publications: &[PublishedHead],
    lookups: &HashMap<u64, PrLookup>,
    root_branch: &str,
) -> Result<CleanupTarget> {
    let branch = cleanup.spec.branch.clone();
    let actual_head = git_ref_sha(project_dir, &format!("refs/heads/{branch}"))?;
    let remote = recreate_remote_name(project_dir);
    let remote_head = if remote_is_configured(project_dir, &remote) {
        remote_branch_sha(project_dir, &remote, &branch)
            .ok()
            .flatten()
    } else {
        None
    };
    let recorded_head = publications
        .iter()
        .find(|publication| publication.head_branch == branch)
        .map(|publication| publication.head_sha.clone());
    let pr_numbers = cleanup.observation.publications.clone();
    let prs_allow = prs_allow_cleanup(&pr_numbers, lookups);
    let (pr_state, pr_head) = pr_summary(&pr_numbers, lookups);
    let stale_invocation = cleanup.observation.stale_invocation.clone();
    let invocation = if let Some(evidence) = stale_invocation.as_ref() {
        format!("stale: {}", evidence.summary())
    } else if cleanup.observation.live_invocation {
        cleanup
            .observation
            .invocation_note
            .clone()
            .unwrap_or_else(|| "live".to_owned())
    } else {
        "none".to_owned()
    };
    let identity = cleanup.observation.identity.label().to_owned();
    let mut blocking_reasons = Vec::new();
    let main_branch = branch == root_branch || branch == "main" || branch == "master";
    if main_branch {
        blocking_reasons.push("main/default branch is never cleaned".to_owned());
    }
    if let Some(gate_kind) = cleanup.gate_kind() {
        let gate = cleanup
            .gate()
            .expect("a gated ordered branch has a gate message");
        if !gate_allows_explicit_cleanup(
            gate_kind,
            &CleanupTarget {
                id: String::new(),
                kind: TargetKind::OrderedBranch,
                branch: Some(branch.clone()),
                agent: Some(cleanup.spec.agent_name.clone()),
                worktree: Some(cleanup.spec.worktree.display().to_string()),
                actual_head: actual_head.clone(),
                recorded_head: recorded_head.clone(),
                head_source: HeadSource::Local,
                remote_name: Some(remote.clone()),
                remote_head: remote_head.clone(),
                retired_by: None,
                pr_numbers: pr_numbers.clone(),
                pr_state: None,
                pr_head: None,
                identity: identity.clone(),
                durable_slice: durable_slice_label(cleanup.observation.durable_slice).to_owned(),
                invocation: invocation.clone(),
                dirty: cleanup.observation.dirty_worktree,
                main_branch,
                cleanable: false,
                blocking_reasons: Vec::new(),
                evidence_sha256: String::new(),
                stale_invocation: stale_invocation.clone(),
            },
            prs_allow,
            stale_invocation.is_some(),
        ) {
            blocking_reasons.push(gate.to_owned());
        }
    }
    blocking_reasons.extend(pr_blockers(&pr_numbers, lookups));
    if actual_head.is_none() {
        blocking_reasons
            .push("no actual branch head exists to preserve under the backup ref".to_owned());
    }
    if !cleanup.observation.branch_exists && !cleanup.observation.worktree_exists {
        blocking_reasons.push(
            "no local branch or worktree remains; fresh cleanup does not remove records or identities"
                .to_owned(),
        );
    }
    blocking_reasons.sort();
    blocking_reasons.dedup();
    Ok(CleanupTarget {
        id: format!("ordered:{branch}"),
        kind: TargetKind::OrderedBranch,
        branch: Some(branch),
        agent: Some(cleanup.spec.agent_name.clone()),
        worktree: Some(cleanup.spec.worktree.display().to_string()),
        actual_head,
        recorded_head,
        head_source: HeadSource::Local,
        remote_name: Some(remote),
        remote_head,
        retired_by: None,
        pr_numbers,
        pr_state,
        pr_head,
        identity,
        durable_slice: durable_slice_label(cleanup.observation.durable_slice).to_owned(),
        invocation,
        dirty: cleanup.observation.dirty_worktree,
        main_branch,
        cleanable: blocking_reasons.is_empty(),
        blocking_reasons,
        evidence_sha256: String::new(),
        stale_invocation,
    })
}

async fn leaf_target(
    project_dir: &Path,
    cleanup: &LeafBranchCleanup,
    publication: Option<&PublishedHead>,
    lookups: &HashMap<u64, PrLookup>,
    root_branch: &str,
    probe: &LivenessProbe,
) -> Result<CleanupTarget> {
    let branch = cleanup.branch.clone();
    let local_head = git_ref_sha(project_dir, &format!("refs/heads/{branch}"))?;
    let remote = cleanup.remote_name.clone();
    let remote_head = cleanup.remote_head.clone();
    // A remote-only branch (interrupted cleanup, or a closed/merged PR whose
    // local ref is already gone) is preserved from the actual remote head.
    // The local head still wins when both exist; the plan has already proved
    // that any surviving refs agree before this target is cleanable.
    let (actual_head, head_source) = match (local_head, remote_head.clone()) {
        (Some(local), _) => (Some(local), HeadSource::Local),
        (None, Some(remote_head)) => (Some(remote_head), HeadSource::Remote),
        (None, None) => (None, HeadSource::Local),
    };
    let recorded_head = Some(cleanup.head_sha.clone());
    let pr_numbers = vec![cleanup.pr_number];
    let prs_allow = prs_allow_cleanup(&pr_numbers, lookups);
    let (pr_state, pr_head) = pr_summary(&pr_numbers, lookups);
    let agent = cleanup.agent.clone();
    let identity_path = agent.as_deref().map(|agent| {
        project_dir
            .join(".exo/agents")
            .join(agent)
            .join("identity.json")
    });
    let identity = match identity_path.as_deref() {
        Some(path) if path.exists() => "present",
        Some(_) => "missing",
        None => "absent",
    }
    .to_owned();
    let durable_slice = publication
        .map(|publication| durable_leaf_slice_state(project_dir, publication))
        .unwrap_or(DurableSliceState::Unknown);
    let mut stale_invocation = None;
    let mut invocation = "none".to_owned();
    if let Some(agent) = agent.as_deref() {
        let agent_dir = project_dir.join(".exo/agents").join(agent);
        if let Some(record) = read_invocation_conservatively(&agent_dir).await {
            if record.is_live() {
                match classify_live_invocation(project_dir, &agent_dir, agent, &record, probe)
                    .await?
                {
                    InvocationLiveness::NotLive => {}
                    InvocationLiveness::Live { reason } => invocation = reason,
                    InvocationLiveness::Stale { evidence } => {
                        invocation = evidence.summary();
                        stale_invocation = Some(evidence);
                    }
                    InvocationLiveness::LegacyStale { evidence } => {
                        invocation = evidence.summary();
                    }
                    InvocationLiveness::LegacyGated { evidence, reason } => {
                        invocation = reason;
                        let _ = evidence;
                    }
                }
            }
        }
    }
    let mut blocking_reasons = Vec::new();
    let main_branch = branch == root_branch || branch == "main" || branch == "master";
    if main_branch {
        blocking_reasons.push("main/default branch is never cleaned".to_owned());
    }
    if let Some(gate_kind) = cleanup.gate_kind() {
        let gate = cleanup
            .gate()
            .expect("a gated leaf branch has a gate message");
        let target_for_gate = CleanupTarget {
            id: String::new(),
            kind: TargetKind::LeafBranch,
            branch: Some(branch.clone()),
            agent: agent.clone(),
            worktree: cleanup
                .worktree
                .as_ref()
                .map(|path| path.display().to_string()),
            actual_head: actual_head.clone(),
            recorded_head: recorded_head.clone(),
            head_source,
            remote_name: Some(remote.clone()),
            remote_head: remote_head.clone(),
            retired_by: None,
            pr_numbers: pr_numbers.clone(),
            pr_state: None,
            pr_head: None,
            identity: identity.clone(),
            durable_slice: durable_slice_label(durable_slice).to_owned(),
            invocation: invocation.clone(),
            dirty: cleanup.dirty,
            main_branch,
            cleanable: false,
            blocking_reasons: Vec::new(),
            evidence_sha256: String::new(),
            stale_invocation: stale_invocation.clone(),
        };
        if !gate_allows_explicit_cleanup(
            gate_kind,
            &target_for_gate,
            prs_allow,
            stale_invocation.is_some(),
        ) {
            blocking_reasons.push(gate.to_owned());
        }
    }
    blocking_reasons.extend(pr_blockers(&pr_numbers, lookups));
    if actual_head.is_none() {
        blocking_reasons
            .push("no actual branch head exists to preserve under the backup ref".to_owned());
    }
    if !cleanup.dirty && cleanup.live && stale_invocation.is_none() {
        blocking_reasons.push("live leaf invocation".to_owned());
    }
    if !cleanup.live && stale_invocation.is_some() {
        // A proven-stale leaf invocation is acceptable only when the plan did
        // not already gate it for another reason.
    }
    if cleanup.worktree.is_none() && actual_head.is_none() {
        blocking_reasons.push(
            "no local branch or worktree remains; fresh cleanup does not remove records or identities"
                .to_owned(),
        );
    }
    blocking_reasons.sort();
    blocking_reasons.dedup();
    Ok(CleanupTarget {
        id: format!("leaf:{branch}"),
        kind: TargetKind::LeafBranch,
        branch: Some(branch),
        agent,
        worktree: cleanup
            .worktree
            .as_ref()
            .map(|path| path.display().to_string()),
        actual_head,
        recorded_head,
        head_source,
        remote_name: Some(remote),
        remote_head,
        retired_by: None,
        pr_numbers,
        pr_state,
        pr_head,
        identity,
        durable_slice: durable_slice_label(durable_slice).to_owned(),
        invocation,
        dirty: cleanup.dirty,
        main_branch,
        cleanable: blocking_reasons.is_empty(),
        blocking_reasons,
        evidence_sha256: String::new(),
        stale_invocation,
    })
}

fn orphan_worktree_target(project_dir: &Path, path: &Path) -> CleanupTarget {
    let branch = worktree_branch(path);
    let actual_head = branch
        .as_deref()
        .and_then(|branch| git_ref_sha(project_dir, &format!("refs/heads/{branch}")).ok())
        .flatten();
    let main_branch = branch
        .as_deref()
        .is_some_and(|branch| branch == "main" || branch == "master");
    let mut blocking_reasons = vec![
        "worktree is not owned by a recorded run or publication; no cleanup authority".to_owned(),
    ];
    if main_branch {
        blocking_reasons.push("main/default branch is never cleaned".to_owned());
    }
    CleanupTarget {
        id: format!("worktree:{}", path.display()),
        kind: TargetKind::Worktree,
        branch,
        agent: path
            .file_name()
            .map(|name| name.to_string_lossy().to_string()),
        worktree: Some(path.display().to_string()),
        actual_head,
        recorded_head: None,
        head_source: HeadSource::Local,
        remote_name: None,
        remote_head: None,
        retired_by: None,
        pr_numbers: Vec::new(),
        pr_state: None,
        pr_head: None,
        identity: "unknown".to_owned(),
        durable_slice: "unknown".to_owned(),
        invocation: "unknown".to_owned(),
        dirty: worktree_is_dirty(path),
        main_branch,
        cleanable: false,
        blocking_reasons,
        evidence_sha256: String::new(),
        stale_invocation: None,
    }
}

fn orphan_branch_target(project_dir: &Path, branch: &str, root_branch: &str) -> CleanupTarget {
    let main_branch = branch == root_branch || branch == "main" || branch == "master";
    let mut blocking_reasons = vec![
        "branch is not owned by a recorded run or publication; no cleanup authority".to_owned(),
    ];
    if main_branch {
        blocking_reasons.push("main/default branch is never cleaned".to_owned());
    }
    CleanupTarget {
        id: format!("branch:{branch}"),
        kind: TargetKind::BranchRef,
        branch: Some(branch.to_owned()),
        agent: None,
        worktree: None,
        actual_head: git_ref_sha(project_dir, &format!("refs/heads/{branch}"))
            .ok()
            .flatten(),
        recorded_head: None,
        head_source: HeadSource::Local,
        remote_name: None,
        remote_head: None,
        retired_by: None,
        pr_numbers: Vec::new(),
        pr_state: None,
        pr_head: None,
        identity: "unknown".to_owned(),
        durable_slice: "unknown".to_owned(),
        invocation: "unknown".to_owned(),
        dirty: false,
        main_branch,
        cleanable: false,
        blocking_reasons,
        evidence_sha256: String::new(),
        stale_invocation: None,
    }
}

/// A recognized prior retirement: the branch is gone locally, its backup ref
/// proves the preserved head, and a completed operation recorded the exact
/// remote head. It is listed so inventory covers the whole old run without
/// presenting it as fresh residue.
fn retired_target(
    project_dir: &Path,
    publication: &PublishedHead,
    retirement: &Retirement,
    remote: &str,
    lookups: &HashMap<u64, PrLookup>,
    root_branch: &str,
) -> CleanupTarget {
    let branch = publication.head_branch.clone();
    let pr_numbers = vec![publication.pr_number];
    let (pr_state, pr_head) = pr_summary(&pr_numbers, lookups);
    let main_branch = branch == root_branch || branch == "main" || branch == "master";
    let mut blocking_reasons = vec![format!(
        "already retired by cleanup operation {}; its backup ref {} preserves the head and the remote is retained under {:?}",
        retirement.operation_id, retirement.backup_ref, retirement.remote_mode
    )];
    if main_branch {
        blocking_reasons.push("main/default branch is never cleaned".to_owned());
    }
    let agent = publication.author_agent.clone();
    let identity = agent
        .as_deref()
        .map(|agent| {
            project_dir
                .join(".exo/agents")
                .join(agent)
                .join("identity.json")
                .exists()
        })
        .map(|present| if present { "present" } else { "missing" })
        .unwrap_or("absent")
        .to_owned();
    let durable_slice = durable_leaf_slice_state(project_dir, publication);
    CleanupTarget {
        id: format!("retired:{branch}"),
        kind: TargetKind::RetiredBranch,
        branch: Some(branch.clone()),
        agent,
        worktree: None,
        actual_head: Some(retirement.actual_head.clone()),
        recorded_head: Some(publication.head_sha.clone()),
        head_source: HeadSource::Local,
        remote_name: Some(remote.to_owned()),
        remote_head: retirement.remote_head.clone(),
        retired_by: Some(retirement.operation_id.clone()),
        pr_numbers,
        pr_state,
        pr_head,
        identity,
        durable_slice: durable_slice_label(durable_slice).to_owned(),
        invocation: "already retired".to_owned(),
        dirty: false,
        main_branch,
        cleanable: false,
        blocking_reasons,
        evidence_sha256: String::new(),
        stale_invocation: None,
    }
}

/// Build a remote-only target for a publication whose local branch and
/// worktree are already gone. The actual head is the remote head; applying it
/// fetches that exact object into the operation's backup ref before any
/// removal, and never deletes the remote without the separate opt-in.
fn remote_only_target(
    project_dir: &Path,
    publication: &PublishedHead,
    remote: &str,
    remote_head: Option<String>,
    lookups: &HashMap<u64, PrLookup>,
    root_branch: &str,
) -> CleanupTarget {
    let branch = publication.head_branch.clone();
    let pr_numbers = vec![publication.pr_number];
    let prs_allow = prs_allow_cleanup(&pr_numbers, lookups);
    let (pr_state, pr_head) = pr_summary(&pr_numbers, lookups);
    let agent = publication.author_agent.clone();
    let identity = agent
        .as_deref()
        .map(|agent| {
            project_dir
                .join(".exo/agents")
                .join(agent)
                .join("identity.json")
                .exists()
        })
        .map(|present| if present { "present" } else { "missing" })
        .unwrap_or("absent")
        .to_owned();
    let durable_slice = durable_leaf_slice_state(project_dir, publication);
    let main_branch = branch == root_branch || branch == "main" || branch == "master";
    let mut blocking_reasons = Vec::new();
    if main_branch {
        blocking_reasons.push("main/default branch is never cleaned".to_owned());
    }
    if remote_head.is_none() {
        blocking_reasons.push("remote branch head is absent or cannot be inspected".to_owned());
    }
    blocking_reasons.extend(pr_blockers(&pr_numbers, lookups));
    if publication.author_agent.as_deref().is_some_and(|agent| {
        project_dir
            .join(".exo/agents")
            .join(agent)
            .join("invocation.json")
            .exists()
    }) {
        blocking_reasons.push(
            "a recorded invocation exists; use the ordered/leaf target so evidence is collected"
                .to_owned(),
        );
    }
    if !prs_allow {
        blocking_reasons
            .push("no closed or merged publication authorizes leaving the remote only".to_owned());
    }
    blocking_reasons.sort();
    blocking_reasons.dedup();
    CleanupTarget {
        id: format!("remote:{branch}"),
        kind: TargetKind::RemoteBranch,
        branch: Some(branch),
        agent,
        worktree: None,
        actual_head: remote_head.clone(),
        recorded_head: Some(publication.head_sha.clone()),
        head_source: HeadSource::Remote,
        remote_name: Some(remote.to_owned()),
        remote_head,
        retired_by: None,
        pr_numbers,
        pr_state,
        pr_head,
        identity,
        durable_slice: durable_slice_label(durable_slice).to_owned(),
        invocation: "none".to_owned(),
        dirty: false,
        main_branch,
        cleanable: blocking_reasons.is_empty(),
        blocking_reasons,
        evidence_sha256: String::new(),
        stale_invocation: None,
    }
}

/// Build the read-only inventory. The candidate list and its gates come from
/// the same plan builder `init --recreate` uses; this function adds the
/// audited evidence, stable ids, remote-only targets, recognized prior
/// retirements, and hashes.
pub(crate) async fn build_inventory_with_probe(
    project_dir: &Path,
    config: &Config,
    probe: &CleanupProbe,
) -> Result<CleanupInventory> {
    let plan = build_recreate_plan_with_probe(project_dir, config, false, &probe.liveness).await?;
    let publications = read_published_heads(project_dir).await?;
    let root_branch = recreate_root_branch(project_dir);
    let mut numbers = BTreeSet::new();
    for branch in &plan.ordered_branches {
        numbers.extend(branch.observation.publications.iter().copied());
    }
    for branch in &plan.leaf_branches {
        numbers.insert(branch.pr_number);
    }
    for publication in &publications {
        if !publication.head_branch.trim().is_empty() {
            numbers.insert(publication.pr_number);
        }
    }
    let lookups = match &probe.pr_lookups {
        Some(lookups) => lookups.clone(),
        None => system_pr_lookups(project_dir, config, &numbers).await,
    };
    let mut targets = Vec::new();
    for branch in &plan.ordered_branches {
        targets.push(
            ordered_target(project_dir, branch, &publications, &lookups, &root_branch).await?,
        );
    }
    for branch in &plan.leaf_branches {
        let publication = publications
            .iter()
            .find(|publication| publication.head_branch == branch.branch);
        targets.push(
            leaf_target(
                project_dir,
                branch,
                publication,
                &lookups,
                &root_branch,
                &probe.liveness,
            )
            .await?,
        );
    }
    let mut covered_worktrees = plan
        .ordered_branches
        .iter()
        .map(|branch| branch.spec.worktree.clone())
        .collect::<Vec<_>>();
    covered_worktrees.extend(
        plan.leaf_branches
            .iter()
            .filter_map(|branch| branch.worktree.clone()),
    );
    for path in recreate_worktree_paths(project_dir)? {
        if covered_worktrees
            .iter()
            .any(|covered| same_path(covered, &path))
        {
            continue;
        }
        targets.push(orphan_worktree_target(project_dir, &path));
    }
    let mut covered_branches = plan
        .ordered_branches
        .iter()
        .map(|branch| branch.spec.branch.clone())
        .collect::<HashSet<_>>();
    covered_branches.extend(
        plan.leaf_branches
            .iter()
            .map(|branch| branch.branch.clone()),
    );
    for branch in local_branches(project_dir)? {
        if covered_branches.contains(&branch) {
            continue;
        }
        targets.push(orphan_branch_target(project_dir, &branch, &root_branch));
    }
    let remote = recreate_remote_name(project_dir);
    let remote_configured = remote_is_configured(project_dir, &remote);
    for publication in &publications {
        let branch = publication.head_branch.trim();
        if branch.is_empty() || branch == "main" || branch == "master" {
            continue;
        }
        let local_head = git_ref_sha(project_dir, &format!("refs/heads/{branch}"))?;
        let worktree_present = publication
            .author_agent
            .as_deref()
            .map(|agent| project_dir.join(".exo/worktrees").join(agent).exists())
            .unwrap_or(false);
        let already_cleanable = targets
            .iter()
            .any(|target| target.branch.as_deref() == Some(branch) && target.cleanable);
        let already_retired = targets
            .iter()
            .any(|target| target.branch.as_deref() == Some(branch) && target.retired_by.is_some());
        if already_retired {
            continue;
        }
        if let Some(retirement) = cleanup_retirement_honored(project_dir, branch)? {
            if !already_cleanable {
                targets.push(retired_target(
                    project_dir,
                    publication,
                    &retirement,
                    &remote,
                    &lookups,
                    &root_branch,
                ));
            }
            continue;
        }
        if local_head.is_some() || worktree_present || already_cleanable {
            continue;
        }
        let remote_head = if remote_configured {
            remote_branch_sha(project_dir, &remote, branch)
                .ok()
                .flatten()
        } else {
            None
        };
        if remote_head.is_some() {
            targets.push(remote_only_target(
                project_dir,
                publication,
                &remote,
                remote_head,
                &lookups,
                &root_branch,
            ));
        }
    }
    targets.sort_by(|left, right| left.id.cmp(&right.id));
    targets.dedup_by(|left, right| left.id == right.id);
    let server_live = server_socket_is_healthy(project_dir).await;
    for target in &mut targets {
        if server_live {
            target
                .blocking_reasons
                .push("project server socket is live; stop the server before cleanup".to_owned());
            target.blocking_reasons.sort();
            target.blocking_reasons.dedup();
            target.cleanable = false;
        }
        target.evidence_sha256 = target_evidence_hash(target);
    }
    let global_blockers = Vec::new();
    let fingerprint = inventory_fingerprint(&targets, &global_blockers);
    Ok(CleanupInventory {
        schema_version: CLEANUP_SCHEMA_VERSION,
        fingerprint,
        targets,
        global_blockers,
    })
}

async fn create_operation_snapshot(
    project_dir: &Path,
    authorization: &CleanupAuthorization,
    targets: Vec<CleanupTarget>,
    authorization_sha256: &str,
    operation_id: &str,
) -> Result<OperationSnapshot> {
    if let Some(existing) = read_operation_snapshot(project_dir, operation_id)? {
        if existing.authorization_sha256 != authorization_sha256 {
            bail!("a different authorization already owns operation {operation_id}");
        }
        return Ok(existing);
    }
    let snapshot = OperationSnapshot {
        schema_version: CLEANUP_SCHEMA_VERSION,
        operation_id: operation_id.to_owned(),
        authorization_sha256: authorization_sha256.to_owned(),
        authorization: authorization.clone(),
        targets,
        created_at: current_time_millis() as u64,
    };
    write_atomic(
        &authorization_path(project_dir, operation_id),
        &serde_json::to_vec_pretty(&snapshot)?,
    )?;
    append_journal(
        project_dir,
        operation_id,
        "authorized",
        None,
        Some(format!(
            "{} target(s) explicitly authorized: {}",
            snapshot.targets.len(),
            snapshot
                .targets
                .iter()
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        None,
    )?;
    Ok(snapshot)
}

fn archive_target_records(
    project_dir: &Path,
    operation_id: &str,
    target: &CleanupTarget,
) -> Result<BTreeMap<String, String>> {
    let directory = archive_target_dir(project_dir, operation_id, &target.id);
    std::fs::create_dir_all(&directory)?;
    let mut hashes = BTreeMap::new();
    let mut copy = |source: &Path, name: &str| -> Result<()> {
        if !source.exists() {
            return Ok(());
        }
        let bytes = std::fs::read(source)
            .with_context(|| format!("read cleanup archive source {}", source.display()))?;
        let destination = directory.join(name);
        if destination.exists() {
            let existing = std::fs::read(&destination)
                .with_context(|| format!("read {}", destination.display()))?;
            if existing != bytes {
                bail!(
                    "archived record {} changed after the operation was authorized",
                    destination.display()
                );
            }
        } else {
            std::fs::write(&destination, &bytes)
                .with_context(|| format!("write {}", destination.display()))?;
        }
        hashes.insert(name.to_owned(), sha256_hex(&bytes));
        Ok(())
    };
    if let Some(agent) = target.agent.as_deref() {
        let agent_dir = project_dir.join(".exo/agents").join(agent);
        copy(&agent_dir.join("identity.json"), "identity.json")?;
        copy(&agent_dir.join("invocation.json"), "invocation.json")?;
    }
    if !target.pr_numbers.is_empty() {
        copy(
            &project_dir.join(".exo/published-heads.json"),
            "published-heads.json",
        )?;
        let observation = serde_json::json!({
            "pr_numbers": target.pr_numbers,
            "pr_state": target.pr_state,
            "pr_head": target.pr_head,
            "recorded_head": target.recorded_head,
            "actual_head": target.actual_head,
        });
        let bytes = serde_json::to_vec_pretty(&observation)?;
        let destination = directory.join("pr-observation.json");
        if destination.exists() {
            let existing = std::fs::read(&destination)?;
            if existing != bytes {
                bail!(
                    "archived PR observation {} changed after the operation was authorized",
                    destination.display()
                );
            }
        } else {
            std::fs::write(&destination, &bytes)?;
        }
        hashes.insert("pr-observation.json".to_owned(), sha256_hex(&bytes));
    }
    Ok(hashes)
}

fn git_object_exists(project_dir: &Path, head: &str) -> bool {
    std::process::Command::new("git")
        .args(["cat-file", "-e", &format!("{head}^{{commit}}")])
        .current_dir(project_dir)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn fetch_remote_head(project_dir: &Path, remote: &str, branch: &str, expected: &str) -> Result<()> {
    let output = std::process::Command::new("git")
        .args([
            "fetch",
            "--no-tags",
            remote,
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(project_dir)
        .output()
        .with_context(|| format!("failed to fetch remote branch {remote}/{branch}"))?;
    if !output.status.success() {
        bail!(
            "failed to fetch remote branch {remote}/{branch}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let fetched = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "FETCH_HEAD"])
        .current_dir(project_dir)
        .output()
        .context("failed to resolve the fetched remote head")?;
    if !fetched.status.success() {
        bail!("the fetched remote branch {remote}/{branch} has no resolvable head");
    }
    let observed = String::from_utf8_lossy(&fetched.stdout).trim().to_owned();
    if observed != expected {
        bail!(
            "remote branch {remote}/{branch} head changed from the authorized {expected} to {observed}; refusing to preserve a different object"
        );
    }
    Ok(())
}

fn ensure_backup_ref(
    project_dir: &Path,
    operation_id: &str,
    target: &CleanupTarget,
) -> Result<String> {
    let branch = target
        .branch
        .as_deref()
        .context("a cleanable target must name a branch")?;
    let actual = target
        .actual_head
        .as_deref()
        .context("a cleanable target must have an actual head")?;
    let reference = format!("{BACKUP_REF_ROOT}/{operation_id}/{branch}");
    if target.head_source == HeadSource::Remote {
        let remote = target
            .remote_name
            .as_deref()
            .context("a remote-only target must name its remote")?;
        match git_ref_sha(project_dir, &reference)? {
            Some(existing) if existing == actual => {}
            Some(existing) => bail!(
                "cleanup backup ref {reference} already points at {existing}, not the authorized head {actual}"
            ),
            None => {
                fetch_remote_head(project_dir, remote, branch, actual)?;
                if !git_object_exists(project_dir, actual) {
                    bail!(
                        "remote head {actual} for {remote}/{branch} is not present locally after fetch; refusing to write an unverifiable backup ref"
                    );
                }
                git_update_ref(project_dir, &reference, actual)?;
            }
        }
        if !git_object_exists(project_dir, actual) {
            bail!(
                "cleanup backup ref {reference} names {actual}, but that object is not present; refusing"
            );
        }
    } else {
        match git_ref_sha(project_dir, &reference)? {
            Some(existing) if existing == actual => {}
            Some(existing) => bail!(
                "cleanup backup ref {reference} already points at {existing}, not the authorized head {actual}"
            ),
            None => git_update_ref(project_dir, &reference, actual)?,
        }
    }
    let observed = git_ref_sha(project_dir, &reference)?
        .with_context(|| format!("cleanup backup ref {reference} was not written"))?;
    if observed != actual {
        bail!(
            "cleanup backup ref {reference} points at {observed}, not the authorized head {actual}"
        );
    }
    Ok(reference)
}

async fn remove_target_worktree(project_dir: &Path, target: &CleanupTarget) -> Result<()> {
    let Some(worktree) = target.worktree.as_deref() else {
        return Ok(());
    };
    let path = PathBuf::from(worktree);
    if !path.exists() {
        return Ok(());
    }
    if !path.starts_with(project_dir) {
        bail!(
            "refusing to remove worktree {} because it is outside the project",
            path.display()
        );
    }
    match (worktree_branch(&path), target.branch.as_deref()) {
        (Some(current), Some(expected)) if current == expected => {}
        (current, expected) => bail!(
            "refusing to remove worktree {} because it is on branch {:?}, not the authorized {:?}",
            path.display(),
            current,
            expected
        ),
    }
    if worktree_is_dirty(&path) {
        bail!(
            "refusing to remove worktree {} because it is dirty; commit or discard manually",
            path.display()
        );
    }
    let service = GitWorktreeService::new(project_dir.to_path_buf());
    let removal_path = path.clone();
    tokio::task::spawn_blocking(move || service.remove_workspace(&removal_path))
        .await
        .context("fresh cleanup worktree removal task failed")??;
    if path.exists() {
        bail!("worktree {} still exists after removal", path.display());
    }
    Ok(())
}

async fn remove_target_branch(project_dir: &Path, target: &CleanupTarget) -> Result<()> {
    let Some(branch) = target.branch.as_deref() else {
        return Ok(());
    };
    if !git_branch_exists(project_dir, branch)? {
        return Ok(());
    }
    if let Some(expected) = target.actual_head.as_deref() {
        let observed = git_ref_sha(project_dir, &format!("refs/heads/{branch}"))?
            .with_context(|| format!("branch {branch} disappeared during cleanup"))?;
        if observed != expected {
            bail!(
                "branch {branch} head changed from the authorized {expected} to {observed}; refusing"
            );
        }
    }
    let name = BranchName::try_from_str(branch)?;
    let service = GitWorktreeService::new(project_dir.to_path_buf());
    tokio::task::spawn_blocking(move || service.delete_bookmark(&name))
        .await
        .context("fresh cleanup branch removal task failed")??;
    Ok(())
}

fn target_before_hashes(
    project_dir: &Path,
    operation_id: &str,
    target: &CleanupTarget,
) -> BTreeMap<String, String> {
    let mut hashes = BTreeMap::new();
    if let Some(head) = target.actual_head.as_deref() {
        hashes.insert("branch_head".to_owned(), head.to_owned());
    }
    if let Some(head) = target.recorded_head.as_deref() {
        hashes.insert("recorded_head".to_owned(), head.to_owned());
    }
    let directory = archive_target_dir(project_dir, operation_id, &target.id);
    if let Ok(entries) = std::fs::read_dir(&directory) {
        for entry in entries.flatten() {
            if !entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
            {
                continue;
            }
            if let Ok(bytes) = std::fs::read(entry.path()) {
                hashes.insert(
                    format!("archive/{}", entry.file_name().to_string_lossy()),
                    sha256_hex(&bytes),
                );
            }
        }
    }
    hashes
}

fn target_after_hashes(
    project_dir: &Path,
    target: &CleanupTarget,
    backup_ref: Option<&str>,
) -> BTreeMap<String, String> {
    let mut hashes = BTreeMap::new();
    if let Some(reference) = backup_ref {
        if let Ok(Some(head)) = git_ref_sha(project_dir, reference) {
            hashes.insert("backup_ref_head".to_owned(), head);
        }
    }
    if let Some(branch) = target.branch.as_deref() {
        let present = git_branch_exists(project_dir, branch).unwrap_or(true);
        hashes.insert(
            "local_branch".to_owned(),
            if present { "present" } else { "absent" }.to_owned(),
        );
    }
    if let Some(worktree) = target.worktree.as_deref() {
        hashes.insert(
            "worktree".to_owned(),
            if Path::new(worktree).exists() {
                "present"
            } else {
                "absent"
            }
            .to_owned(),
        );
    }
    if let (Some(remote), Some(branch)) = (target.remote_name.as_deref(), target.branch.as_deref())
    {
        if let Ok(observed) = remote_branch_sha(project_dir, remote, branch) {
            hashes.insert(
                "remote_head".to_owned(),
                observed.unwrap_or_else(|| "absent".to_owned()),
            );
        }
    }
    hashes
}

fn build_operation_record(
    snapshot: &OperationSnapshot,
    events: &[JournalEvent],
    project_dir: &Path,
) -> OperationRecord {
    let mut targets = Vec::new();
    for target in &snapshot.targets {
        let backup_ref = target
            .branch
            .as_deref()
            .map(|branch| format!("{BACKUP_REF_ROOT}/{}/{}", snapshot.operation_id, branch));
        let phases = events
            .iter()
            .filter(|event| event.target.as_deref() == Some(target.id.as_str()))
            .map(|event| event.phase.clone())
            .collect::<Vec<_>>();
        let archive_dir = archive_target_dir(project_dir, &snapshot.operation_id, &target.id);
        targets.push(OperationTargetRecord {
            id: target.id.clone(),
            kind: target.kind,
            branch: target.branch.clone(),
            agent: target.agent.clone(),
            worktree: target.worktree.clone(),
            actual_head: target.actual_head.clone(),
            recorded_head: target.recorded_head.clone(),
            head_source: target.head_source,
            remote_name: target.remote_name.clone(),
            remote_head: target.remote_head.clone(),
            remote_mode: snapshot.authorization.remote_mode,
            pr_numbers: target.pr_numbers.clone(),
            pr_state: target.pr_state.clone(),
            pr_head: target.pr_head.clone(),
            identity: target.identity.clone(),
            identity_note: if target.identity == "missing" || target.identity == "absent" {
                "no durable identity".to_owned()
            } else {
                format!("durable identity {}", target.identity)
            },
            durable_slice: target.durable_slice.clone(),
            invocation: target.invocation.clone(),
            stale_invocation: target.stale_invocation.clone(),
            backup_ref: backup_ref.clone(),
            archive_dir: Some(archive_dir.display().to_string()),
            before: target_before_hashes(project_dir, &snapshot.operation_id, target),
            after: target_after_hashes(project_dir, target, backup_ref.as_deref()),
            phases,
        });
    }
    OperationRecord {
        schema_version: CLEANUP_SCHEMA_VERSION,
        operation_id: snapshot.operation_id.clone(),
        authorization_sha256: snapshot.authorization_sha256.clone(),
        inventory_fingerprint: snapshot.authorization.inventory_fingerprint.clone(),
        reason: snapshot.authorization.reason.clone(),
        actor: format!("exomonad cleanup apply (pid {})", std::process::id()),
        started_at: snapshot.created_at,
        completed_at: Some(current_time_millis() as u64),
        targets,
    }
}

/// Apply an exact authorization. The init lifecycle lock is held for the whole
/// compare-and-set plus archive plus removal sequence.
pub(crate) async fn apply_with_probe(
    project_dir: &Path,
    config: &Config,
    authorization: &CleanupAuthorization,
    probe: &CleanupProbe,
) -> Result<CleanupApplyOutcome> {
    if authorization.schema_version != CLEANUP_SCHEMA_VERSION {
        bail!(
            "unsupported cleanup authorization schema {}",
            authorization.schema_version
        );
    }
    if authorization.reason.trim().is_empty() {
        bail!("cleanup authorization requires a non-empty reason");
    }
    if authorization.targets.is_empty() {
        bail!("cleanup authorization names no targets");
    }
    let mut ids = HashSet::new();
    for target in &authorization.targets {
        if !ids.insert(target.id.clone()) {
            bail!("cleanup authorization names target {} twice", target.id);
        }
    }
    let authorization_sha256 = authorization_sha256(authorization)?;
    let operation_id = operation_id_from_authorization(authorization)?;
    let _lifecycle_lock = super::acquire_init_lifecycle_lock_async(project_dir).await?;

    if let Some(record) = read_operation_record(project_dir, &operation_id)? {
        if record.authorization_sha256 != authorization_sha256 {
            bail!("a different authorization already owns completed operation {operation_id}");
        }
        return Ok(CleanupApplyOutcome::AlreadyComplete { operation_id });
    }

    let existing_events = read_journal(project_dir, &operation_id)?;
    let resuming = !existing_events.is_empty();
    for other in incomplete_operations(project_dir)? {
        if other.operation_id == operation_id {
            continue;
        }
        if other.targets.iter().any(|target| ids.contains(&target.id)) {
            bail!(
                "a different authorization ({}) is already partway through one of these targets; finish or resolve it first",
                other.operation_id
            );
        }
    }

    let snapshot = if resuming {
        let snapshot = read_operation_snapshot(project_dir, &operation_id)?
            .context("cleanup journal exists without its authorization snapshot")?;
        if snapshot.authorization_sha256 != authorization_sha256 {
            bail!("a different authorization already owns the half-done operation {operation_id}");
        }
        snapshot
    } else {
        let inventory = build_inventory_with_probe(project_dir, config, probe).await?;
        if inventory.fingerprint != authorization.inventory_fingerprint {
            bail!(
                "inventory fingerprint changed from {} to {}; re-run inventory and authorize again",
                authorization.inventory_fingerprint,
                inventory.fingerprint
            );
        }
        let mut selected = Vec::new();
        for authorized in &authorization.targets {
            let target = inventory
                .targets
                .iter()
                .find(|target| target.id == authorized.id)
                .with_context(|| format!("unknown cleanup target {}", authorized.id))?;
            if target.evidence_sha256 != authorized.evidence_sha256 {
                bail!(
                    "evidence for target {} changed from {} to {}; refusing to change anything",
                    authorized.id,
                    authorized.evidence_sha256,
                    target.evidence_sha256
                );
            }
            if !target.cleanable {
                bail!(
                    "target {} is not cleanable: {}",
                    authorized.id,
                    target.blocking_reasons.join("; ")
                );
            }
            selected.push(target.clone());
        }
        create_operation_snapshot(
            project_dir,
            authorization,
            selected,
            &authorization_sha256,
            &operation_id,
        )
        .await?
    };

    for target in &snapshot.targets {
        if journal_has(&existing_events, "target_completed", Some(&target.id)) {
            continue;
        }
        let root_branch = recreate_root_branch(project_dir);
        if target.main_branch
            || target.branch.as_deref().is_some_and(|branch| {
                branch == root_branch || branch == "main" || branch == "master"
            })
        {
            bail!(
                "refusing to clean target {}: main/default branches are never cleaned",
                target.id
            );
        }
        if let (Some(branch), Some(expected)) =
            (target.branch.as_deref(), target.actual_head.as_deref())
        {
            if git_branch_exists(project_dir, branch)? {
                let observed = git_ref_sha(project_dir, &format!("refs/heads/{branch}"))?
                    .with_context(|| format!("branch {branch} disappeared during cleanup"))?;
                if observed != expected {
                    bail!(
                        "branch {branch} head changed from the authorized {expected} to {observed}; refusing"
                    );
                }
            }
        }
        let remote_already_deleted =
            journal_has(&existing_events, "remote_deleted", Some(&target.id));
        if !remote_already_deleted {
            if let (Some(branch), Some(remote), Some(expected)) = (
                target.branch.as_deref(),
                target.remote_name.as_deref(),
                target.remote_head.as_deref(),
            ) {
                if remote_is_configured(project_dir, remote) {
                    let observed = remote_branch_sha(project_dir, remote, branch)
                        .with_context(|| format!("re-inspect remote branch {remote}/{branch}"))?;
                    if observed.as_deref() != Some(expected) {
                        bail!(
                            "remote branch {remote}/{branch} head changed from the authorized {expected} to {}; refusing",
                            observed.as_deref().unwrap_or("absent")
                        );
                    }
                } else {
                    bail!(
                        "remote {remote} is no longer configured; cannot revalidate the authorized head {expected}"
                    );
                }
            }
        }
        let current_events = read_journal(project_dir, &operation_id)?;
        if !journal_has(&current_events, "archived", Some(&target.id)) {
            let hashes = archive_target_records(project_dir, &operation_id, target)?;
            append_journal(
                project_dir,
                &operation_id,
                "archived",
                Some(&target.id),
                Some("recoverable records copied".to_owned()),
                Some(serde_json::json!({ "hashes": hashes })),
            )?;
        } else {
            let directory = archive_target_dir(project_dir, &operation_id, &target.id);
            if !directory.exists() {
                bail!(
                    "the journal says target {} was archived, but {} is missing",
                    target.id,
                    directory.display()
                );
            }
        }
        let current_events = read_journal(project_dir, &operation_id)?;
        if !journal_has(&current_events, "backup_ref", Some(&target.id)) {
            let reference = ensure_backup_ref(project_dir, &operation_id, target)?;
            append_journal(
                project_dir,
                &operation_id,
                "backup_ref",
                Some(&target.id),
                Some(format!("preserved actual head at {reference}")),
                None,
            )?;
        } else {
            let reference = format!(
                "{BACKUP_REF_ROOT}/{}/{}",
                operation_id,
                target.branch.as_deref().context("target has no branch")?
            );
            let observed = git_ref_sha(project_dir, &reference)?;
            if observed.as_deref() != target.actual_head.as_deref() {
                bail!(
                    "backup ref {reference} no longer proves the authorized head for {}",
                    target.id
                );
            }
        }
        if snapshot.authorization.remote_mode == RemoteMode::DeleteRemote {
            let current_events = read_journal(project_dir, &operation_id)?;
            let branch = target
                .branch
                .as_deref()
                .context("target has no branch for remote deletion")?;
            let remote = target
                .remote_name
                .as_deref()
                .context("target has no remote for remote deletion")?;
            if !journal_has(&current_events, "remote_deleted", Some(&target.id)) {
                if let Some(expected) = target.remote_head.as_deref() {
                    if !remote_is_configured(project_dir, remote) {
                        bail!(
                            "cannot delete {remote}/{branch}: the remote is no longer configured"
                        );
                    }
                    let observed = remote_branch_sha(project_dir, remote, branch)?;
                    if observed.as_deref() != Some(expected) {
                        bail!(
                            "remote branch {remote}/{branch} head changed from the authorized {expected} to {}; refusing to delete",
                            observed.as_deref().unwrap_or("absent")
                        );
                    }
                    delete_remote_branch_with_lease(project_dir, remote, branch, expected)?;
                    let after = remote_branch_sha(project_dir, remote, branch)?;
                    if after.is_some() {
                        bail!(
                            "remote branch {remote}/{branch} still exists after its leased deletion"
                        );
                    }
                }
                append_journal(
                    project_dir,
                    &operation_id,
                    "remote_deleted",
                    Some(&target.id),
                    Some(match target.remote_head.as_deref() {
                        Some(expected) => {
                            format!("deleted {remote}/{branch} with lease {expected}")
                        }
                        None => "no remote ref was recorded for this target".to_owned(),
                    }),
                    None,
                )?;
            } else if target.remote_head.is_some()
                && remote_is_configured(project_dir, remote)
                && remote_branch_sha(project_dir, remote, branch)?.is_some()
            {
                bail!(
                    "remote branch {remote}/{branch} reappeared after its deletion was journaled"
                );
            }
        }
        if let Some(evidence) = target.stale_invocation.as_ref() {
            append_stale_invocation_recovery_as(
                project_dir,
                evidence,
                &format!(
                    "exomonad cleanup apply {} (pid {})",
                    operation_id,
                    std::process::id()
                ),
            )
            .await
            .with_context(|| {
                format!(
                    "could not record the audited stale invocation recovery for {}",
                    target.id
                )
            })?;
            let current_events = read_journal(project_dir, &operation_id)?;
            if !journal_has(&current_events, "invocation_recovery", Some(&target.id)) {
                append_journal(
                    project_dir,
                    &operation_id,
                    "invocation_recovery",
                    Some(&target.id),
                    Some(evidence.summary()),
                    None,
                )?;
            }
        }
        let current_events = read_journal(project_dir, &operation_id)?;
        if !journal_has(&current_events, "worktree_removed", Some(&target.id)) {
            remove_target_worktree(project_dir, target).await?;
            append_journal(
                project_dir,
                &operation_id,
                "worktree_removed",
                Some(&target.id),
                Some("worktree absent".to_owned()),
                None,
            )?;
        } else if target
            .worktree
            .as_deref()
            .is_some_and(|worktree| Path::new(worktree).exists())
        {
            bail!(
                "worktree for target {} reappeared after its removal was journaled",
                target.id
            );
        }
        let current_events = read_journal(project_dir, &operation_id)?;
        if !journal_has(&current_events, "branch_removed", Some(&target.id)) {
            remove_target_branch(project_dir, target).await?;
            append_journal(
                project_dir,
                &operation_id,
                "branch_removed",
                Some(&target.id),
                Some("local branch absent".to_owned()),
                None,
            )?;
        } else if target
            .branch
            .as_deref()
            .is_some_and(|branch| git_branch_exists(project_dir, branch).unwrap_or(true))
        {
            bail!(
                "local branch for target {} reappeared after its removal was journaled",
                target.id
            );
        }
        append_journal(
            project_dir,
            &operation_id,
            "target_completed",
            Some(&target.id),
            None,
            None,
        )?;
    }

    let events = read_journal(project_dir, &operation_id)?;
    let record = build_operation_record(&snapshot, &events, project_dir);
    let record_path = operation_record_path(project_dir, &operation_id);
    if record_path.exists() {
        let existing: OperationRecord = serde_json::from_slice(&std::fs::read(&record_path)?)?;
        if existing.authorization_sha256 != authorization_sha256 {
            bail!("a different operation record already exists for {operation_id}");
        }
    } else {
        write_atomic(&record_path, &serde_json::to_vec_pretty(&record)?)?;
        append_journal(
            project_dir,
            &operation_id,
            "operation_completed",
            None,
            Some(record.to_string()),
            None,
        )?;
    }
    info!(
        operation_id = %operation_id,
        targets = snapshot.targets.len(),
        "Completed audited fresh-plan cleanup"
    );
    Ok(if resuming {
        CleanupApplyOutcome::Resumed { operation_id }
    } else {
        CleanupApplyOutcome::Completed { operation_id }
    })
}

/// True when a completed cleanup operation retired this exact branch and its
/// backup ref still proves the preserved actual head. The caller must still
/// evaluate the remote ref; `cleanup_retirement_honored` is the single
/// decision that compares the recorded remote head or requires absence.
pub(crate) fn cleanup_retirement(project_dir: &Path, branch: &str) -> Result<Option<Retirement>> {
    let root = cleanup_root(project_dir);
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", root.display())),
    };
    let mut directories = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .collect::<Vec<_>>();
    directories.sort_by_key(|entry| entry.file_name());
    for entry in directories {
        let operation_id = entry.file_name().to_string_lossy().to_string();
        let Some(record) = read_operation_record(project_dir, &operation_id)? else {
            continue;
        };
        if record.completed_at.is_none() {
            continue;
        }
        let Some(target) = record
            .targets
            .iter()
            .find(|target| target.branch.as_deref() == Some(branch))
        else {
            continue;
        };
        let (Some(actual), Some(reference)) =
            (target.actual_head.as_deref(), target.backup_ref.as_deref())
        else {
            continue;
        };
        if target
            .archive_dir
            .as_deref()
            .is_some_and(|directory| !Path::new(directory).is_dir())
        {
            continue;
        }
        if git_ref_sha(project_dir, reference)?.as_deref() != Some(actual) {
            continue;
        }
        if git_branch_exists(project_dir, branch)? {
            continue;
        }
        return Ok(Some(Retirement {
            operation_id,
            actual_head: actual.to_owned(),
            backup_ref: reference.to_owned(),
            remote_mode: target.remote_mode,
            remote_name: target.remote_name.clone(),
            // Older operation records (for example the live f49e operation)
            // predate the explicit remote-head field. Their recorded preserved
            // head is the only head the operation proved; a retained remote may
            // be honored only while it still equals that exact head.
            remote_head: target
                .remote_head
                .clone()
                .or_else(|| Some(actual.to_owned())),
        }));
    }
    Ok(None)
}

/// Decide whether a completed retirement may still suppress a branch at the
/// recreate gates. PRESERVE-REMOTE is honored when the retained remote still
/// names the exact head the operation recorded (or the remote is now absent).
/// DELETE-REMOTE is honored only when the remote ref is proven absent. A
/// changed or unreadable remote falls back to the normal gates.
pub(crate) fn cleanup_retirement_honored(
    project_dir: &Path,
    branch: &str,
) -> Result<Option<Retirement>> {
    let Some(retirement) = cleanup_retirement(project_dir, branch)? else {
        return Ok(None);
    };
    let remote = retirement
        .remote_name
        .clone()
        .unwrap_or_else(|| recreate_remote_name(project_dir));
    if !remote_is_configured(project_dir, &remote) {
        return Ok(Some(retirement));
    }
    match retirement.remote_mode {
        RemoteMode::DeleteRemote => match remote_branch_sha(project_dir, &remote, branch) {
            Ok(None) => Ok(Some(retirement)),
            _ => Ok(None),
        },
        RemoteMode::PreserveRemote => match remote_branch_sha(project_dir, &remote, branch) {
            Ok(None) => Ok(Some(retirement)),
            Ok(Some(remote_head))
                if retirement.remote_head.as_deref() == Some(remote_head.as_str()) =>
            {
                Ok(Some(retirement))
            }
            Ok(Some(_)) => Ok(None),
            Err(_) => Ok(None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::Gate;
    use crate::stale_invocation::{ProcessObservation, TmuxObservation};
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn cleanup_project_root_resolves_relative_paths_before_gate_comparisons() {
        let current = std::env::current_dir().unwrap();
        assert_eq!(absolute_project_root(PathBuf::from(".")).unwrap(), current);
        assert_eq!(
            absolute_project_root(PathBuf::from("nested/project")).unwrap(),
            current.join("nested/project")
        );
        let absolute = PathBuf::from("/tmp/absolute-project");
        assert_eq!(absolute_project_root(absolute.clone()).unwrap(), absolute);
    }

    fn run_git(directory: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn base_repo() -> (TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        run_git(&project, &["init", "-q", "-b", "main"]);
        run_git(&project, &["config", "user.email", "test@example.invalid"]);
        run_git(&project, &["config", "user.name", "Test"]);
        std::fs::write(project.join("seed"), "seed\n").unwrap();
        run_git(&project, &["add", "seed"]);
        run_git(&project, &["commit", "-q", "-m", "seed"]);
        (temp, project)
    }

    struct LeafFixture {
        _temp: TempDir,
        project: PathBuf,
        actual_head: String,
        worktree: PathBuf,
    }

    fn leaf_fixture(recorded_head: Option<&str>, with_identity: bool) -> LeafFixture {
        let (temp, project) = base_repo();
        let remote = temp.path().join("remote.git");
        run_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        run_git(
            &project,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&project, &["push", "-q", "origin", "main"]);
        run_git(&project, &["checkout", "-q", "-b", "main.leaf"]);
        std::fs::write(project.join("leaf.txt"), "leaf\n").unwrap();
        run_git(&project, &["add", "leaf.txt"]);
        run_git(&project, &["commit", "-q", "-m", "leaf"]);
        let actual_head = run_git(&project, &["rev-parse", "refs/heads/main.leaf"]);
        run_git(&project, &["checkout", "-q", "main"]);
        let worktree = project.join(".exo/worktrees/leaf");
        run_git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().unwrap(),
                "main.leaf",
            ],
        );
        if with_identity {
            let directory = project.join(".exo/agents/leaf");
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("identity.json"),
                serde_json::to_vec(&serde_json::json!({
                    "agent_name": "leaf",
                    "slug": "leaf",
                    "birth_branch": "main.leaf",
                    "working_dir": worktree,
                }))
                .unwrap(),
            )
            .unwrap();
        }
        write_publication(
            &project,
            recorded_head.unwrap_or(&actual_head),
            &actual_head,
        );
        LeafFixture {
            _temp: temp,
            project,
            actual_head,
            worktree,
        }
    }

    fn write_publication(project: &Path, recorded_head: &str, _actual_head: &str) {
        let directory = project.join(".exo");
        std::fs::create_dir_all(&directory).unwrap();
        let document = serde_json::json!({
            "schema_version": 2,
            "heads": [{
                "pr_number": 44,
                "head_branch": "main.leaf",
                "base_branch": "main",
                "head_sha": recorded_head,
                "author_agent": "leaf",
                "author_role": "dev",
                "provenance": "ledger_owned",
                "slice_id": "leaf",
                "invocation_id": "inv",
            }],
        });
        std::fs::write(
            directory.join("published-heads.json"),
            serde_json::to_vec_pretty(&document).unwrap(),
        )
        .unwrap();
    }

    fn pr_probe(pr: u64, state: PrState, head: Option<&str>) -> CleanupProbe {
        let mut lookups = HashMap::new();
        lookups.insert(
            pr,
            PrLookup::Observed {
                state,
                head_sha: head.map(str::to_owned),
                detail: "test observation".to_owned(),
            },
        );
        CleanupProbe {
            liveness: LivenessProbe::default(),
            pr_lookups: Some(lookups),
        }
    }

    fn inaccessible_probe(pr: u64) -> CleanupProbe {
        let mut lookups = HashMap::new();
        lookups.insert(
            pr,
            PrLookup::Inaccessible {
                detail: "forge is unreachable".to_owned(),
            },
        );
        CleanupProbe {
            liveness: LivenessProbe::default(),
            pr_lookups: Some(lookups),
        }
    }

    fn authorize(inventory: &CleanupInventory, ids: &[&str]) -> CleanupAuthorization {
        authorize_with_mode(inventory, ids, RemoteMode::PreserveRemote)
    }

    fn authorize_with_mode(
        inventory: &CleanupInventory,
        ids: &[&str],
        remote_mode: RemoteMode,
    ) -> CleanupAuthorization {
        let targets = ids
            .iter()
            .map(|id| {
                let target = inventory
                    .targets
                    .iter()
                    .find(|target| &target.id == id)
                    .unwrap_or_else(|| panic!("missing target {id}"));
                AuthorizedTarget {
                    id: target.id.clone(),
                    evidence_sha256: target.evidence_sha256.clone(),
                }
            })
            .collect();
        CleanupAuthorization {
            schema_version: CLEANUP_SCHEMA_VERSION,
            inventory_fingerprint: inventory.fingerprint.clone(),
            reason: "operator requested fresh-plan cleanup".to_owned(),
            remote_mode,
            targets,
        }
    }

    fn target<'a>(inventory: &'a CleanupInventory, id: &str) -> &'a CleanupTarget {
        inventory
            .targets
            .iter()
            .find(|target| target.id == id)
            .unwrap_or_else(|| panic!("missing target {id}"))
    }

    fn file_tree(root: &Path) -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        fn walk(root: &Path, current: &Path, files: &mut BTreeMap<String, String>) {
            let Ok(entries) = std::fs::read_dir(current) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                if name == ".git" {
                    continue;
                }
                if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                    walk(root, &path, files);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    let relative = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .to_string();
                    files.insert(relative, sha256_hex(&bytes));
                }
            }
        }
        walk(root, root, &mut files);
        files
    }

    fn journal_phase_count(
        project: &Path,
        operation_id: &str,
        phase: &str,
        target_id: &str,
    ) -> usize {
        read_journal(project, operation_id)
            .unwrap()
            .iter()
            .filter(|event| event.phase == phase && event.target.as_deref() == Some(target_id))
            .count()
    }

    #[tokio::test]
    async fn fresh_cleanup_inventory_is_read_only_and_deterministic() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let before_files = file_tree(&fixture.project);
        let before_refs = run_git(
            &fixture.project,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );

        let first = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let second = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();

        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&second).unwrap()
        );
        assert_eq!(before_files, file_tree(&fixture.project));
        assert_eq!(
            before_refs,
            run_git(
                &fixture.project,
                &["for-each-ref", "--format=%(refname) %(objectname)"]
            )
        );
        assert!(target(&first, "leaf:main.leaf").cleanable);
    }

    #[tokio::test]
    async fn fresh_cleanup_apply_refuses_changed_evidence_hash() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let mut authorization = authorize(&inventory, &["leaf:main.leaf"]);
        authorization.targets[0].evidence_sha256 = "0".repeat(64);

        let error = apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("evidence for target"), "{error}");
        assert!(git_branch_exists(&fixture.project, "main.leaf").unwrap());
        assert!(fixture.worktree.exists());
    }

    #[tokio::test]
    async fn fresh_cleanup_apply_refuses_moved_head() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        std::fs::write(fixture.worktree.join("moved"), "moved\n").unwrap();
        run_git(&fixture.worktree, &["add", "moved"]);
        run_git(&fixture.worktree, &["commit", "-q", "-m", "moved"]);

        let error = apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("inventory fingerprint changed"),
            "{error}"
        );
        assert!(git_branch_exists(&fixture.project, "main.leaf").unwrap());
    }

    #[tokio::test]
    async fn fresh_cleanup_apply_refuses_unknown_target() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = CleanupAuthorization {
            schema_version: CLEANUP_SCHEMA_VERSION,
            inventory_fingerprint: inventory.fingerprint.clone(),
            reason: "operator requested fresh-plan cleanup".to_owned(),
            remote_mode: RemoteMode::PreserveRemote,
            targets: vec![AuthorizedTarget {
                id: "main.leaf".to_owned(),
                evidence_sha256: target(&inventory, "leaf:main.leaf").evidence_sha256.clone(),
            }],
        };

        let error = apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("unknown cleanup target"),
            "{error}"
        );
        assert!(git_branch_exists(&fixture.project, "main.leaf").unwrap());
    }

    #[tokio::test]
    async fn fresh_cleanup_apply_never_touches_unnamed_target() {
        let fixture = leaf_fixture(None, true);
        run_git(&fixture.project, &["branch", "other"]);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);

        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        assert!(!git_branch_exists(&fixture.project, "main.leaf").unwrap());
        assert!(git_branch_exists(&fixture.project, "other").unwrap());
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let record = read_operation_record(&fixture.project, &operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(record.targets.len(), 1);
        assert_eq!(record.targets[0].id, "leaf:main.leaf");
    }

    #[tokio::test]
    async fn fresh_cleanup_drifted_closed_pr_records_both_heads_and_backup_ref() {
        let (temp, project) = base_repo();
        let remote = temp.path().join("remote.git");
        run_git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        run_git(
            &project,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&project, &["push", "-q", "origin", "main"]);
        let recorded_head = run_git(&project, &["rev-parse", "refs/heads/main"]);
        run_git(&project, &["checkout", "-q", "-b", "main.leaf"]);
        std::fs::write(project.join("leaf.txt"), "leaf\n").unwrap();
        run_git(&project, &["add", "leaf.txt"]);
        run_git(&project, &["commit", "-q", "-m", "leaf"]);
        let actual_head = run_git(&project, &["rev-parse", "refs/heads/main.leaf"]);
        run_git(&project, &["checkout", "-q", "main"]);
        let worktree = project.join(".exo/worktrees/leaf");
        run_git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().unwrap(),
                "main.leaf",
            ],
        );
        let identity = project.join(".exo/agents/leaf");
        std::fs::create_dir_all(&identity).unwrap();
        std::fs::write(
            identity.join("identity.json"),
            serde_json::to_vec(&serde_json::json!({
                "agent_name": "leaf",
                "slug": "leaf",
                "birth_branch": "main.leaf",
                "working_dir": worktree,
            }))
            .unwrap(),
        )
        .unwrap();
        write_publication(&project, &recorded_head, &actual_head);
        let probe = pr_probe(44, PrState::Closed, Some(&actual_head));
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        assert!(target(&inventory, "leaf:main.leaf").cleanable);
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);

        apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let record = read_operation_record(&project, &operation_id)
            .unwrap()
            .unwrap();
        let target = record
            .targets
            .iter()
            .find(|target| target.id == "leaf:main.leaf")
            .unwrap();
        assert_eq!(target.actual_head.as_deref(), Some(actual_head.as_str()));
        assert_eq!(
            target.recorded_head.as_deref(),
            Some(recorded_head.as_str())
        );
        assert!(target.pr_state.as_deref().unwrap().contains("closed"));
        let backup_ref = target.backup_ref.as_deref().unwrap();
        assert_eq!(
            git_ref_sha(&project, backup_ref).unwrap().as_deref(),
            Some(actual_head.as_str())
        );
        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        assert!(!worktree.exists());
    }

    #[tokio::test]
    async fn fresh_cleanup_missing_identity_named_target() {
        let fixture = leaf_fixture(None, false);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let leaf = target(&inventory, "leaf:main.leaf");
        assert!(leaf.cleanable);
        assert_eq!(leaf.identity, "missing");
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);

        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let record = read_operation_record(&fixture.project, &operation_id)
            .unwrap()
            .unwrap();
        let target = record
            .targets
            .iter()
            .find(|target| target.id == "leaf:main.leaf")
            .unwrap();
        assert_eq!(target.identity, "missing");
        assert_eq!(target.identity_note, "no durable identity");
        assert!(!fixture
            .project
            .join(".exo/agents/leaf/identity.json")
            .exists());
        assert!(!git_branch_exists(&fixture.project, "main.leaf").unwrap());
    }

    fn ordered_fixture(status: &str) -> (TempDir, PathBuf) {
        let (temp, project) = base_repo();
        run_git(&project, &["branch", "main.stage"]);
        let tl_loop = project.join(".exo/tl-loop");
        std::fs::create_dir_all(tl_loop.join("root")).unwrap();
        std::fs::write(
            tl_loop.join("plan.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "plan": {"sub_tls": [{"name": "stage", "agent_id": "stage"}]}
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tl_loop.join("root/run.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "run_id": "root",
                "fsm": {"phase": "tl_running"},
                "slices": {"stage": {"id": "stage", "status": status}}
            }))
            .unwrap(),
        )
        .unwrap();
        (temp, project)
    }

    fn write_ordered_identity(project: &Path) {
        let directory = project.join(".exo/agents/stage");
        std::fs::create_dir_all(&directory).unwrap();
        let worktree = project.join(".exo/worktrees/stage");
        std::fs::write(
            directory.join("identity.json"),
            serde_json::to_vec(&serde_json::json!({
                "agent_name": "stage",
                "slug": "stage",
                "agent_type": "codex",
                "birth_branch": "main.stage",
                "parent_branch": "main",
                "working_dir": worktree,
                "display_name": "🤖 stage",
                "topology": "worktree_per_agent",
                "model": null,
                "effort": null,
                "ledger_owned": true,
                "slice_id": "stage",
            }))
            .unwrap(),
        )
        .unwrap();
    }

    async fn write_running_invocation(project: &Path, branch: &str) {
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
        value["invocation_id"] = serde_json::json!("invocation-1");
        value["runtime_agent_id"] = serde_json::json!("stage");
        value["branch"] = serde_json::json!(branch);
        value["slice_id"] = serde_json::json!("stage");
        value["process"] = serde_json::json!({
            "pid": 4242,
            "start_ticks": 77,
            "boot_id": "boot-a",
        });
        std::fs::write(
            directory.join("invocation.json"),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    async fn write_running_leaf_invocation(project: &Path, branch: &str) {
        use exomonad_core::domain::RoutingInfo;
        use exomonad_core::services::agent_control::{start_invocation, InvocationTrigger};
        use exomonad_core::services::tmux_ipc::WindowId;
        let directory = project.join(".exo/agents/leaf");
        std::fs::create_dir_all(&directory).unwrap();
        let record = start_invocation(
            &directory,
            exomonad_core::services::AgentType::Codex,
            InvocationTrigger::Spawn,
            RoutingInfo::window(WindowId::parse("@43").unwrap()),
            None,
            None,
        )
        .await
        .unwrap();
        let mut value = serde_json::to_value(record).unwrap();
        value["invocation_id"] = serde_json::json!("leaf-invocation-1");
        value["runtime_agent_id"] = serde_json::json!("leaf");
        value["branch"] = serde_json::json!(branch);
        value["slice_id"] = serde_json::json!("leaf");
        value["process"] = serde_json::json!({
            "pid": 4343,
            "start_ticks": 88,
            "boot_id": "boot-a",
        });
        std::fs::write(
            directory.join("invocation.json"),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn ordered_probe(
        tmux: TmuxObservation,
        process: ProcessObservation,
        independent: Option<&str>,
    ) -> CleanupProbe {
        CleanupProbe {
            liveness: LivenessProbe::stubbed(tmux, process, independent.map(str::to_owned)),
            pr_lookups: Some(HashMap::new()),
        }
    }

    fn tmux_absent() -> TmuxObservation {
        TmuxObservation::Absent {
            detail: "no socket".to_owned(),
        }
    }

    fn process_dead() -> ProcessObservation {
        ProcessObservation::Dead {
            detail: "PID 4242 is absent from /proc on boot-a".to_owned(),
        }
    }

    fn process_unprovable() -> ProcessObservation {
        ProcessObservation::Unprovable {
            detail: "Permission denied".to_owned(),
        }
    }

    #[tokio::test]
    async fn fresh_cleanup_unprovable_invocation_refuses() {
        let (_temp, project) = ordered_fixture("running");
        write_ordered_identity(&project);
        write_running_invocation(&project, "main.stage").await;
        let probe = ordered_probe(tmux_absent(), process_unprovable(), None);
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = target(&inventory, "ordered:main.stage");
        assert!(!target.cleanable);
        assert!(
            target
                .blocking_reasons
                .iter()
                .any(|reason| reason.contains("unprovable")),
            "{:?}",
            target.blocking_reasons
        );
        let authorization = authorize(&inventory, &["ordered:main.stage"]);

        let error = apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not cleanable"), "{error}");
        assert!(git_branch_exists(&project, "main.stage").unwrap());
    }

    #[tokio::test]
    async fn fresh_cleanup_proven_stale_invocation_accepted() {
        let (_temp, project) = ordered_fixture("running");
        write_ordered_identity(&project);
        write_running_invocation(&project, "main.stage").await;
        let probe = ordered_probe(tmux_absent(), process_dead(), None);
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = target(&inventory, "ordered:main.stage");
        assert!(target.cleanable, "{:?}", target.blocking_reasons);
        assert!(target.stale_invocation.is_some());
        let authorization = authorize(&inventory, &["ordered:main.stage"]);

        apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        assert!(!git_branch_exists(&project, "main.stage").unwrap());
        assert!(project
            .join(".exo/tl-loop/invocation-recovery/stage-invocation-1.json")
            .exists());
        let plan = build_recreate_plan_with_probe(
            &project,
            &Config::default(),
            false,
            &LivenessProbe::default(),
        )
        .await
        .unwrap();
        assert!(plan.ordered_branches.is_empty());
    }

    #[tokio::test]
    async fn fresh_cleanup_proven_stale_leaf_invocation_accepted() {
        let fixture = leaf_fixture(None, true);
        write_running_leaf_invocation(&fixture.project, "main.leaf").await;
        let probe = CleanupProbe {
            liveness: LivenessProbe::stubbed(tmux_absent(), process_dead(), None),
            pr_lookups: Some(HashMap::from([(
                44,
                PrLookup::Observed {
                    state: PrState::Closed,
                    head_sha: Some(fixture.actual_head.clone()),
                    detail: "test observation".to_owned(),
                },
            )])),
        };
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let leaf = target(&inventory, "leaf:main.leaf");
        assert!(leaf.cleanable, "{:?}", leaf.blocking_reasons);
        assert!(leaf.stale_invocation.is_some());
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);

        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        assert!(!git_branch_exists(&fixture.project, "main.leaf").unwrap());
        assert!(fixture
            .project
            .join(".exo/tl-loop/invocation-recovery/leaf-leaf-invocation-1.json")
            .exists());
    }

    #[tokio::test]
    async fn fresh_cleanup_live_or_unknown_worker_refuses() {
        let (_temp, project) = ordered_fixture("running");
        write_ordered_identity(&project);
        write_running_invocation(&project, "main.stage").await;
        let probe = ordered_probe(
            tmux_absent(),
            process_dead(),
            Some("worker pane %7 is still alive"),
        );
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = target(&inventory, "ordered:main.stage");
        assert!(!target.cleanable);
        assert!(
            target
                .blocking_reasons
                .iter()
                .any(|reason| reason.contains("independent worker")),
            "{:?}",
            target.blocking_reasons
        );
        let authorization = authorize(&inventory, &["ordered:main.stage"]);
        let error = apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not cleanable"), "{error}");
        assert!(git_branch_exists(&project, "main.stage").unwrap());
    }

    #[tokio::test]
    async fn fresh_cleanup_dirty_worktree_refuses() {
        let (_temp, project) = ordered_fixture("running");
        write_ordered_identity(&project);
        let worktree = project.join(".exo/worktrees/stage");
        run_git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().unwrap(),
                "main.stage",
            ],
        );
        std::fs::write(worktree.join("dirty"), "dirty\n").unwrap();
        let probe = ordered_probe(tmux_absent(), process_dead(), None);
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = target(&inventory, "ordered:main.stage");
        assert!(!target.cleanable);
        assert!(
            target
                .blocking_reasons
                .iter()
                .any(|reason| reason.contains("dirty")),
            "{:?}",
            target.blocking_reasons
        );
        let authorization = authorize(&inventory, &["ordered:main.stage"]);
        let error = apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not cleanable"), "{error}");
        assert!(git_branch_exists(&project, "main.stage").unwrap());
        assert!(worktree.exists());
    }

    #[tokio::test]
    async fn fresh_cleanup_inaccessible_forge_refuses() {
        let fixture = leaf_fixture(None, true);
        let probe = inaccessible_probe(44);
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let leaf = target(&inventory, "leaf:main.leaf");
        assert!(!leaf.cleanable);
        assert!(
            leaf.blocking_reasons
                .iter()
                .any(|reason| reason.contains("inaccessible")
                    && reason.contains("forge is unreachable")),
            "{:?}",
            leaf.blocking_reasons
        );
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        let error = apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not cleanable"), "{error}");
        assert!(git_branch_exists(&fixture.project, "main.leaf").unwrap());
        assert!(fixture.worktree.exists());
    }

    #[tokio::test]
    async fn fresh_cleanup_main_branch_never_touched() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let main = target(&inventory, "branch:main");
        assert!(main.main_branch);
        assert!(!main.cleanable);
        let authorization = authorize(&inventory, &["branch:main"]);
        let main_head = git_ref_sha(&fixture.project, "refs/heads/main").unwrap();
        let error = apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not cleanable"), "{error}");
        assert_eq!(
            main_head,
            git_ref_sha(&fixture.project, "refs/heads/main").unwrap()
        );
    }

    #[tokio::test]
    async fn fresh_cleanup_interrupted_then_resumed_is_idempotent() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        let authorization_sha256 = authorization_sha256(&authorization).unwrap();
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let leaf = target(&inventory, "leaf:main.leaf").clone();
        create_operation_snapshot(
            &fixture.project,
            &authorization,
            vec![leaf.clone()],
            &authorization_sha256,
            &operation_id,
        )
        .await
        .unwrap();
        let hashes = archive_target_records(&fixture.project, &operation_id, &leaf).unwrap();
        append_journal(
            &fixture.project,
            &operation_id,
            "archived",
            Some(&leaf.id),
            None,
            Some(serde_json::json!({ "hashes": hashes })),
        )
        .unwrap();
        let reference = ensure_backup_ref(&fixture.project, &operation_id, &leaf).unwrap();
        append_journal(
            &fixture.project,
            &operation_id,
            "backup_ref",
            Some(&leaf.id),
            Some(reference),
            None,
        )
        .unwrap();
        let archive_entries = std::fs::read_dir(archive_target_dir(
            &fixture.project,
            &operation_id,
            &leaf.id,
        ))
        .unwrap()
        .count();
        assert_eq!(
            journal_phase_count(&fixture.project, &operation_id, "archived", &leaf.id),
            1
        );

        let outcome =
            apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
                .await
                .unwrap();
        assert!(matches!(outcome, CleanupApplyOutcome::Resumed { .. }));
        assert_eq!(
            journal_phase_count(&fixture.project, &operation_id, "archived", &leaf.id),
            1
        );
        assert_eq!(
            std::fs::read_dir(archive_target_dir(
                &fixture.project,
                &operation_id,
                &leaf.id
            ))
            .unwrap()
            .count(),
            archive_entries
        );
        assert!(!git_branch_exists(&fixture.project, "main.leaf").unwrap());
    }

    #[tokio::test]
    async fn fresh_cleanup_repeat_is_noop() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let record_path = operation_record_path(&fixture.project, &operation_id);
        let record_bytes = std::fs::read(&record_path).unwrap();

        let outcome =
            apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
                .await
                .unwrap();

        assert!(matches!(
            outcome,
            CleanupApplyOutcome::AlreadyComplete { .. }
        ));
        assert_eq!(record_bytes, std::fs::read(&record_path).unwrap());
        assert_eq!(
            read_journal(&fixture.project, &operation_id)
                .unwrap()
                .iter()
                .filter(|event| event.phase == "operation_completed")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn fresh_cleanup_concurrent_apply_runs_once() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        let config = Config::default();
        let first = apply_with_probe(&fixture.project, &config, &authorization, &probe);
        let second = apply_with_probe(&fixture.project, &config, &authorization, &probe);
        let (first, second) = tokio::join!(first, second);
        first.unwrap();
        second.unwrap();

        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let operation_dirs = std::fs::read_dir(cleanup_root(&fixture.project))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .count();
        assert_eq!(operation_dirs, 1);
        assert_eq!(
            read_journal(&fixture.project, &operation_id)
                .unwrap()
                .iter()
                .filter(|event| event.phase == "operation_completed")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn fresh_cleanup_history_bytes_preserved_and_recoverable_from_backup_ref() {
        let fixture = leaf_fixture(None, true);
        let publication_path = fixture.project.join(".exo/published-heads.json");
        let publication_bytes = std::fs::read(&publication_path).unwrap();
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let backup_ref = format!("{BACKUP_REF_ROOT}/{operation_id}/main.leaf");
        let leaf_bytes = run_git(
            &fixture.project,
            &["cat-file", "-p", &format!("{backup_ref}:leaf.txt")],
        );
        assert_eq!(leaf_bytes, "leaf");
        assert_eq!(
            std::fs::read(
                archive_target_dir(&fixture.project, &operation_id, "leaf:main.leaf")
                    .join("published-heads.json")
            )
            .unwrap(),
            publication_bytes
        );
        let record = read_operation_record(&fixture.project, &operation_id)
            .unwrap()
            .unwrap();
        assert!(record.targets[0]
            .before
            .contains_key("archive/published-heads.json"));
        assert!(record.targets[0].after.contains_key("backup_ref_head"));
    }

    #[tokio::test]
    async fn fresh_cleanup_recreate_plan_has_no_stale_evidence_after_cleanup() {
        let fixture = leaf_fixture(None, false);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();

        let plan = build_recreate_plan_with_probe(
            &fixture.project,
            &Config::default(),
            false,
            &LivenessProbe::default(),
        )
        .await
        .unwrap();
        assert!(plan.ordered_branches.is_empty());
        assert!(plan.leaf_branches.is_empty());
        assert!(plan.protected.is_empty());
        assert!(plan.prs_to_remove.is_empty());
        assert!(plan.prs_to_close.is_empty());
    }

    fn decision_target() -> CleanupTarget {
        CleanupTarget {
            id: "leaf:main.leaf".to_owned(),
            kind: TargetKind::LeafBranch,
            branch: Some("main.leaf".to_owned()),
            agent: None,
            worktree: None,
            actual_head: None,
            recorded_head: None,
            head_source: HeadSource::Local,
            remote_name: None,
            remote_head: None,
            retired_by: None,
            pr_numbers: Vec::new(),
            pr_state: None,
            pr_head: None,
            identity: "present".to_owned(),
            durable_slice: "unknown".to_owned(),
            invocation: "none".to_owned(),
            dirty: false,
            main_branch: false,
            cleanable: true,
            blocking_reasons: Vec::new(),
            evidence_sha256: String::new(),
            stale_invocation: None,
        }
    }

    #[test]
    fn fresh_cleanup_gate_decision_uses_kind_not_message() {
        let target = decision_target();
        assert!(gate_allows_explicit_cleanup(
            GateKind::MissingIdentity,
            &target,
            false,
            false
        ));
        assert!(gate_allows_explicit_cleanup(
            GateKind::HeadDrift,
            &target,
            true,
            false
        ));
        assert!(gate_allows_explicit_cleanup(
            GateKind::PublicationEvidence,
            &target,
            true,
            false
        ));
        assert!(gate_allows_explicit_cleanup(
            GateKind::LiveInvocation,
            &target,
            false,
            true
        ));

        // An unclassified gate is never overridable, even when its text is
        // exactly a phrase the old string heuristic treated as overridable.
        let reworded = Gate::new(GateKind::Other, "durable leaf identity is missing");
        assert!(!gate_allows_explicit_cleanup(
            reworded.kind,
            &target,
            true,
            true
        ));
        // Renaming the display text of a classified gate changes nothing.
        let original = Gate::new(
            GateKind::MissingIdentity,
            "durable leaf identity is missing",
        );
        let renamed = Gate::new(GateKind::MissingIdentity, "an entirely reworded gate");
        assert_eq!(
            gate_allows_explicit_cleanup(original.kind, &target, false, false),
            gate_allows_explicit_cleanup(renamed.kind, &target, false, false)
        );
        assert!(!gate_allows_explicit_cleanup(
            GateKind::WorktreeShape,
            &target,
            true,
            true
        ));
        assert!(!gate_allows_explicit_cleanup(
            GateKind::Dirty,
            &target,
            true,
            true
        ));

        // Observation-level refusals are independent of the gate kind.
        let mut dirty = decision_target();
        dirty.dirty = true;
        assert!(!gate_allows_explicit_cleanup(
            GateKind::MissingIdentity,
            &dirty,
            true,
            true
        ));
        let mut main = decision_target();
        main.main_branch = true;
        assert!(!gate_allows_explicit_cleanup(
            GateKind::MissingIdentity,
            &main,
            true,
            true
        ));
    }

    async fn complete_leaf_cleanup(fixture: &LeafFixture) -> (CleanupAuthorization, String) {
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["leaf:main.leaf"]);
        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        (authorization, operation_id)
    }

    fn leaf_retirement_record(fixture: &LeafFixture, operation_id: &str) -> OperationTargetRecord {
        read_operation_record(&fixture.project, operation_id)
            .unwrap()
            .unwrap()
            .targets
            .into_iter()
            .find(|target| target.id == "leaf:main.leaf")
            .unwrap()
    }

    async fn recreate_plan(project: &Path) -> super::super::RecreatePlan {
        build_recreate_plan_with_probe(
            project,
            &Config::default(),
            false,
            &LivenessProbe::default(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_requires_backup_ref_head() {
        let fixture = leaf_fixture(None, true);
        let (_authorization, operation_id) = complete_leaf_cleanup(&fixture).await;
        let target = leaf_retirement_record(&fixture, &operation_id);
        let backup_ref = target.backup_ref.clone().unwrap();

        assert!(cleanup_retirement(&fixture.project, "main.leaf")
            .unwrap()
            .is_some());
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .is_empty());

        // Moving the backup ref away from the preserved head removes the proof.
        let main_head = run_git(&fixture.project, &["rev-parse", "refs/heads/main"]);
        run_git(&fixture.project, &["update-ref", &backup_ref, &main_head]);
        assert!(cleanup_retirement(&fixture.project, "main.leaf")
            .unwrap()
            .is_none());
        assert!(
            recreate_plan(&fixture.project)
                .await
                .leaf_branches
                .iter()
                .any(|branch| branch.branch == "main.leaf"),
            "a moved backup ref must gate the branch again"
        );

        // Deleting it is equally not proof.
        run_git(&fixture.project, &["update-ref", "-d", &backup_ref]);
        assert!(cleanup_retirement(&fixture.project, "main.leaf")
            .unwrap()
            .is_none());
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .iter()
            .any(|branch| branch.branch == "main.leaf"));
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_requires_absent_local_branch() {
        let fixture = leaf_fixture(None, true);
        let (_authorization, operation_id) = complete_leaf_cleanup(&fixture).await;
        let target = leaf_retirement_record(&fixture, &operation_id);
        let backup_ref = target.backup_ref.clone().unwrap();

        run_git(&fixture.project, &["branch", "main.leaf", &backup_ref]);
        assert!(cleanup_retirement(&fixture.project, "main.leaf")
            .unwrap()
            .is_none());
        assert!(
            recreate_plan(&fixture.project)
                .await
                .leaf_branches
                .iter()
                .any(|branch| branch.branch == "main.leaf"),
            "a re-created local branch of the same name must gate the branch again"
        );
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_requires_archive_directory() {
        let fixture = leaf_fixture(None, true);
        let (_authorization, operation_id) = complete_leaf_cleanup(&fixture).await;
        let target = leaf_retirement_record(&fixture, &operation_id);
        let archive_dir = target.archive_dir.clone().unwrap();

        std::fs::remove_dir_all(&archive_dir).unwrap();
        assert!(cleanup_retirement(&fixture.project, "main.leaf")
            .unwrap()
            .is_none());
        assert!(
            recreate_plan(&fixture.project)
                .await
                .leaf_branches
                .iter()
                .any(|branch| branch.branch == "main.leaf"),
            "a removed archive directory must gate the branch again"
        );
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_ordered_skip_requires_proof() {
        let (_temp, project) = ordered_fixture("running");
        write_ordered_identity(&project);
        let probe = ordered_probe(tmux_absent(), process_dead(), None);
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["ordered:main.stage"]);
        apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let record = read_operation_record(&project, &operation_id)
            .unwrap()
            .unwrap();
        let target = record
            .targets
            .iter()
            .find(|target| target.id == "ordered:main.stage")
            .unwrap();
        let backup_ref = target.backup_ref.clone().unwrap();
        let actual_head = target.actual_head.clone().unwrap();

        assert!(cleanup_retirement(&project, "main.stage")
            .unwrap()
            .is_some());
        assert!(recreate_plan(&project).await.ordered_branches.is_empty());

        run_git(&project, &["update-ref", "-d", &backup_ref]);
        assert!(cleanup_retirement(&project, "main.stage")
            .unwrap()
            .is_none());
        assert!(
            recreate_plan(&project)
                .await
                .ordered_branches
                .iter()
                .any(|branch| branch.spec.branch == "main.stage"),
            "a deleted backup ref must gate the ordered branch again"
        );

        run_git(&project, &["update-ref", &backup_ref, &actual_head]);
        run_git(&project, &["branch", "main.stage", &backup_ref]);
        assert!(cleanup_retirement(&project, "main.stage")
            .unwrap()
            .is_none());
        assert!(
            recreate_plan(&project)
                .await
                .ordered_branches
                .iter()
                .any(|branch| branch.spec.branch == "main.stage"),
            "a re-created ordered branch must gate the branch again"
        );
    }

    fn add_origin_with_branch(project: &Path, temp: &Path, branch: &str) -> PathBuf {
        let remote = temp.join("remote.git");
        let configured = std::process::Command::new("git")
            .args(["config", "--get", "remote.origin.url"])
            .current_dir(project)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !configured {
            run_git(temp, &["init", "--bare", "-q", remote.to_str().unwrap()]);
            run_git(
                project,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            run_git(project, &["push", "-q", "origin", "main"]);
        }
        run_git(project, &["push", "-q", "origin", branch]);
        remote
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_leaf_preserves_unchanged_remote_and_gates_a_moved_head() {
        let fixture = leaf_fixture(None, true);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        let (_authorization, operation_id) = complete_leaf_cleanup(&fixture).await;
        let target = leaf_retirement_record(&fixture, &operation_id);
        let recorded_remote = target.remote_head.clone().unwrap();
        assert_eq!(recorded_remote, fixture.actual_head);

        assert!(cleanup_retirement_honored(&fixture.project, "main.leaf")
            .unwrap()
            .is_some());
        assert!(
            recreate_plan(&fixture.project)
                .await
                .leaf_branches
                .is_empty(),
            "a retained remote at the operation's recorded head is retired"
        );

        // A retained remote that now points somewhere else is not the head the
        // operation preserved; retirement no longer applies.
        let main_head = run_git(&fixture.project, &["rev-parse", "refs/heads/main"]);
        run_git(
            &fixture.project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{main_head}:refs/heads/main.leaf"),
            ],
        );
        assert!(cleanup_retirement_honored(&fixture.project, "main.leaf")
            .unwrap()
            .is_none());
        assert!(
            recreate_plan(&fixture.project)
                .await
                .leaf_branches
                .iter()
                .any(|branch| branch.branch == "main.leaf"),
            "a moved remote head must gate the branch again"
        );

        // Restoring the recorded head retires it again; deleting the remote is
        // equally proof, because the preserved head remains in the backup ref.
        run_git(
            &fixture.project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{recorded_remote}:refs/heads/main.leaf"),
            ],
        );
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .is_empty());
        run_git(
            &fixture.project,
            &["push", "-q", "origin", ":refs/heads/main.leaf"],
        );
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .is_empty());
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_publication_preserves_unchanged_remote_and_gates_a_moved_head(
    ) {
        let fixture = leaf_fixture(None, true);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        let (_authorization, operation_id) = complete_leaf_cleanup(&fixture).await;
        let target = leaf_retirement_record(&fixture, &operation_id);
        let recorded_remote = target.remote_head.clone().unwrap();

        assert!(recreate_plan(&fixture.project)
            .await
            .prs_to_remove
            .is_empty());

        let main_head = run_git(&fixture.project, &["rev-parse", "refs/heads/main"]);
        run_git(
            &fixture.project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{main_head}:refs/heads/main.leaf"),
            ],
        );
        assert!(recreate_plan(&fixture.project)
            .await
            .prs_to_remove
            .contains(&44));

        run_git(
            &fixture.project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{recorded_remote}:refs/heads/main.leaf"),
            ],
        );
        assert!(recreate_plan(&fixture.project)
            .await
            .prs_to_remove
            .is_empty());

        // Removing the backup ref destroys the remaining retirement proof.
        run_git(
            &fixture.project,
            &["update-ref", "-d", &target.backup_ref.clone().unwrap()],
        );
        assert!(recreate_plan(&fixture.project)
            .await
            .prs_to_remove
            .contains(&44));
    }

    #[tokio::test]
    async fn fresh_cleanup_retirement_ordered_preserves_unchanged_remote_and_gates_a_moved_head() {
        let (temp, project) = ordered_fixture("running");
        write_ordered_identity(&project);
        add_origin_with_branch(&project, temp.path(), "main.stage");
        let probe = ordered_probe(tmux_absent(), process_dead(), None);
        let inventory = build_inventory_with_probe(&project, &Config::default(), &probe)
            .await
            .unwrap();
        let authorization = authorize(&inventory, &["ordered:main.stage"]);
        apply_with_probe(&project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let record = read_operation_record(&project, &operation_id)
            .unwrap()
            .unwrap();
        let target = record
            .targets
            .iter()
            .find(|target| target.id == "ordered:main.stage")
            .unwrap();
        let recorded_remote = target.remote_head.clone().unwrap();

        assert!(recreate_plan(&project).await.ordered_branches.is_empty());

        run_git(&project, &["checkout", "-q", "main"]);
        std::fs::write(project.join("moved.txt"), "moved\n").unwrap();
        run_git(&project, &["add", "moved.txt"]);
        run_git(&project, &["commit", "-q", "-m", "move main"]);
        let main_head = run_git(&project, &["rev-parse", "refs/heads/main"]);
        run_git(
            &project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{main_head}:refs/heads/main.stage"),
            ],
        );
        assert!(
            recreate_plan(&project)
                .await
                .ordered_branches
                .iter()
                .any(|branch| branch.spec.branch == "main.stage"),
            "a moved remote head must gate the ordered branch again"
        );

        run_git(
            &project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{recorded_remote}:refs/heads/main.stage"),
            ],
        );
        assert!(recreate_plan(&project).await.ordered_branches.is_empty());
    }

    fn make_remote_only(fixture: &LeafFixture) {
        let worktree = fixture.worktree.display().to_string();
        run_git(
            &fixture.project,
            &["worktree", "remove", "--force", &worktree],
        );
        run_git(&fixture.project, &["branch", "-D", "main.leaf"]);
        let agent_dir = fixture.project.join(".exo/agents/leaf");
        if agent_dir.exists() {
            std::fs::remove_dir_all(agent_dir).unwrap();
        }
    }

    #[tokio::test]
    async fn fresh_cleanup_remote_only_leaf_preserves_the_fetched_head_and_retains_the_remote() {
        let fixture = leaf_fixture(None, false);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        make_remote_only(&fixture);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = inventory
            .targets
            .iter()
            .find(|target| target.branch.as_deref() == Some("main.leaf") && target.cleanable)
            .unwrap_or_else(|| panic!("no cleanable remote-only target: {inventory:#?}"));
        assert_eq!(target.head_source, HeadSource::Remote);
        assert_eq!(
            target.actual_head.as_deref(),
            Some(fixture.actual_head.as_str())
        );
        assert_eq!(
            target.remote_head.as_deref(),
            Some(fixture.actual_head.as_str())
        );
        let id = target.id.clone();
        let authorization = authorize(&inventory, &[id.as_str()]);
        apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap();
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let backup = format!("refs/exo-cleanup/{operation_id}/main.leaf");
        assert_eq!(
            run_git(&fixture.project, &["rev-parse", &backup]),
            fixture.actual_head
        );
        assert!(git_object_exists(&fixture.project, &fixture.actual_head));
        assert_eq!(
            remote_branch_sha(&fixture.project, "origin", "main.leaf").unwrap(),
            Some(fixture.actual_head.clone()),
            "PRESERVE-REMOTE never deletes the remote ref"
        );
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .is_empty());
    }

    #[tokio::test]
    async fn fresh_cleanup_delete_remote_requires_the_opt_in_and_deletes_only_the_exact_ref() {
        let fixture = leaf_fixture(None, false);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        make_remote_only(&fixture);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = inventory
            .targets
            .iter()
            .find(|target| target.branch.as_deref() == Some("main.leaf") && target.cleanable)
            .unwrap();
        let id = target.id.clone();

        // Default mode leaves the remote untouched.
        let preserve = authorize(&inventory, &[id.as_str()]);
        apply_with_probe(&fixture.project, &Config::default(), &preserve, &probe)
            .await
            .unwrap();
        assert_eq!(
            remote_branch_sha(&fixture.project, "origin", "main.leaf").unwrap(),
            Some(fixture.actual_head.clone())
        );

        // The separate opt-in deletes exactly that verified ref. A second
        // fixture proves the delete path because the first operation retired
        // the target.
        let second = leaf_fixture(None, false);
        add_origin_with_branch(&second.project, second._temp.path(), "main.leaf");
        make_remote_only(&second);
        let inventory = build_inventory_with_probe(&second.project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = inventory
            .targets
            .iter()
            .find(|target| target.branch.as_deref() == Some("main.leaf") && target.cleanable)
            .unwrap();
        let id = target.id.clone();
        let delete = authorize_with_mode(&inventory, &[id.as_str()], RemoteMode::DeleteRemote);
        apply_with_probe(&second.project, &Config::default(), &delete, &probe)
            .await
            .unwrap();
        assert_eq!(
            remote_branch_sha(&second.project, "origin", "main.leaf").unwrap(),
            None,
            "DELETE-REMOTE removes the exact authorized remote ref"
        );
        let operation_id = operation_id_from_authorization(&delete).unwrap();
        let backup = format!("refs/exo-cleanup/{operation_id}/main.leaf");
        assert_eq!(
            run_git(&second.project, &["rev-parse", &backup]),
            second.actual_head
        );
        assert_eq!(
            remote_branch_sha(&second.project, "origin", "main")
                .unwrap()
                .is_some(),
            true,
            "unrelated remote refs are untouched"
        );
        assert!(recreate_plan(&second.project)
            .await
            .leaf_branches
            .is_empty());
    }

    #[tokio::test]
    async fn fresh_cleanup_delete_remote_refuses_a_remote_head_that_moved_after_inventory() {
        let fixture = leaf_fixture(None, false);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        make_remote_only(&fixture);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = inventory
            .targets
            .iter()
            .find(|target| target.branch.as_deref() == Some("main.leaf") && target.cleanable)
            .unwrap();
        let authorization =
            authorize_with_mode(&inventory, &[target.id.as_str()], RemoteMode::DeleteRemote);

        let main_head = run_git(&fixture.project, &["rev-parse", "refs/heads/main"]);
        run_git(
            &fixture.project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{main_head}:refs/heads/main.leaf"),
            ],
        );
        let error = apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("changed")
                || error.to_string().contains("inventory fingerprint changed"),
            "{error}"
        );
        assert!(remote_branch_sha(&fixture.project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn fresh_cleanup_remote_only_backup_ref_requires_the_object_to_exist() {
        let fixture = leaf_fixture(None, false);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        make_remote_only(&fixture);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let target = inventory
            .targets
            .iter()
            .find(|target| target.branch.as_deref() == Some("main.leaf") && target.cleanable)
            .unwrap();
        let authorization = authorize(&inventory, &[target.id.as_str()]);
        let operation_id = operation_id_from_authorization(&authorization).unwrap();
        let backup = format!("refs/exo-cleanup/{operation_id}/main.leaf");
        run_git(
            &fixture.project,
            &["update-ref", &backup, &fixture.actual_head],
        );
        // Drop the loose object the ref names. The ref still resolves, but the
        // object is gone, so an unverified backup must never be accepted.
        let object = fixture.actual_head.clone();
        let object_path = fixture
            .project
            .join(".git/objects")
            .join(&object[..2])
            .join(&object[2..]);
        let existed = object_path.exists();
        if existed {
            let copy = std::fs::read(&object_path).unwrap();
            std::fs::remove_file(&object_path).unwrap();
            let result =
                apply_with_probe(&fixture.project, &Config::default(), &authorization, &probe)
                    .await;
            std::fs::create_dir_all(object_path.parent().unwrap()).unwrap();
            std::fs::write(&object_path, copy).unwrap();
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("not present"),
                "an unverifiable backup object must refuse: {error}"
            );
        }
    }

    #[tokio::test]
    async fn fresh_cleanup_old_operation_record_uses_the_preserved_head_as_remote_proof() {
        let fixture = leaf_fixture(None, true);
        add_origin_with_branch(&fixture.project, fixture._temp.path(), "main.leaf");
        let (_authorization, operation_id) = complete_leaf_cleanup(&fixture).await;
        // A record written before #1611 has no remote_head/remote_mode/
        // head_source fields. Its preserved head is the only proof it recorded.
        let path = operation_record_path(&fixture.project, &operation_id);
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for target in document["targets"].as_array_mut().unwrap() {
            target.as_object_mut().unwrap().remove("remote_head");
            target.as_object_mut().unwrap().remove("remote_mode");
            target.as_object_mut().unwrap().remove("head_source");
            target.as_object_mut().unwrap().remove("remote_name");
        }
        write_atomic(&path, &serde_json::to_vec_pretty(&document).unwrap()).unwrap();

        assert!(cleanup_retirement_honored(&fixture.project, "main.leaf")
            .unwrap()
            .is_some());
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .is_empty());

        let main_head = run_git(&fixture.project, &["rev-parse", "refs/heads/main"]);
        run_git(
            &fixture.project,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("{main_head}:refs/heads/main.leaf"),
            ],
        );
        assert!(cleanup_retirement_honored(&fixture.project, "main.leaf")
            .unwrap()
            .is_none());
        assert!(recreate_plan(&fixture.project)
            .await
            .leaf_branches
            .iter()
            .any(|branch| branch.branch == "main.leaf"));
    }

    #[tokio::test]
    async fn fresh_cleanup_apply_different_authorization_refuses_completed_operation() {
        let fixture = leaf_fixture(None, true);
        let probe = pr_probe(44, PrState::Closed, Some(&fixture.actual_head));
        let inventory = build_inventory_with_probe(&fixture.project, &Config::default(), &probe)
            .await
            .unwrap();
        let first = authorize(&inventory, &["leaf:main.leaf"]);
        apply_with_probe(&fixture.project, &Config::default(), &first, &probe)
            .await
            .unwrap();
        let first_id = operation_id_from_authorization(&first).unwrap();
        let mut record = read_operation_record(&fixture.project, &first_id)
            .unwrap()
            .unwrap();

        // A different authorization (here, a different reason) is a different
        // operation id. Force the collision case: a completed record lives at
        // the second id but names the first authorization. It must refuse, not
        // be reported AlreadyComplete.
        let mut second = first.clone();
        second.reason = "a different operator reason".to_owned();
        let second_id = operation_id_from_authorization(&second).unwrap();
        assert_ne!(first_id, second_id);
        record.operation_id = second_id.clone();
        write_atomic(
            &operation_record_path(&fixture.project, &second_id),
            &serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();

        let error = apply_with_probe(&fixture.project, &Config::default(), &second, &probe)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("different authorization"),
            "{error}"
        );
        assert!(!journal_path(&fixture.project, &second_id).exists());
    }
}
