use crate::stale_invocation::{
    append_legacy_invocation_evidence, append_stale_invocation_recovery,
    append_stale_invocation_recovery_as, classify_live_invocation, InvocationLiveness,
    LegacyInvocationEvidence, LivenessProbe, StaleInvocationEvidence,
};
use crate::{clean, opencode_models, uds_client};
use anyhow::{anyhow, Context, Result};
use exomonad::config::{
    Config, EffortLevel, ResolvedEffort, ResolvedRoleRoute, RouteValueSource, REVIEWER_EFFORT_ENV,
    REVIEWER_MAX_ROUNDS_ENV, REVIEWER_MODEL_ENV, TL_PREFLIGHT_RUNTIME_PATHS_ENV,
};
use exomonad_core::services::harness_policy::{
    policy_role, HarnessPolicyAllowlist, RoutePolicyMismatch,
};
use exomonad_core::services::runtime_manifest::{
    PLAN_COMPATIBILITY_VERSION, PUBLICATION_REGISTRY_SCHEMA_VERSION, RUNTIME_PROTOCOL_VERSION,
};
use exomonad_core::services::tmux_ipc::{PaneId, WindowId};
use exomonad_core::services::{
    agent_control::{
        capture_controller_pane_target, clear_pending_controller_ownership, codex_lifecycle,
        controller_ownership_is_live, controller_ownership_is_live_for_startup,
        controller_pane_target_is_live, persist_controller_ownership,
        persist_pending_controller_ownership, read_controller_ownership,
        read_controller_target_for_routing, read_invocation, read_invocation_conservatively,
        CapturedCodexTrust, ControllerPaneOwnership, ControllerPaneTarget, InvocationRecord,
        WorkspaceShutdownIntent, WorkspaceShutdownPhase, CONTROLLER_STARTUP_INTENT_RELATIVE_PATH,
        ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH, ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH,
        WORKSPACE_SHUTDOWN_RELATIVE_PATH,
    },
    pr_registry::{
        invocation_succession_reaches_current, read_published_heads,
        remove_published_heads_for_prs, PublishedHead,
    },
    repo::{get_repo_info, RepoInfo},
    AgentIdentityRecord, AgentType, EventLog, ForgejoClient, GitLockRecoveryReceipt,
    GitMutationError, GitMutationResource, GitMutationSafety, GitWorktreeService,
    NativeLockRecoveryVerdict,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, error, info, warn};

mod fresh_cleanup;
pub(crate) use fresh_cleanup::{run as run_cleanup, CleanupArgs};

const INIT_GIT_READINESS_WAIT: Duration = Duration::from_secs(2);

/// Explicit lifecycle choice for an `exomonad init` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMode {
    Start,
    Continue,
    Recreate,
}

impl SessionMode {
    pub(crate) fn resolve(start: bool, cont: bool, recreate: bool) -> Result<Self> {
        let selected = [
            (start, "--start"),
            (cont, "--continue"),
            (recreate, "--recreate"),
        ]
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
        .collect::<Vec<_>>();
        match selected.as_slice() {
            [] => Ok(Self::Continue),
            [name] => match *name {
                "--start" => Ok(Self::Start),
                "--continue" => Ok(Self::Continue),
                "--recreate" => Ok(Self::Recreate),
                _ => unreachable!(),
            },
            names => anyhow::bail!(
                "session modes are mutually exclusive; choose exactly one of {}",
                names.join(", ")
            ),
        }
    }

    pub(crate) fn is_recreate(self) -> bool {
        matches!(self, Self::Recreate)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Continue => "continue",
            Self::Recreate => "recreate",
        }
    }
}

/// The durable decision made for an existing agent when a session continues.
/// The invocation ID is never rewritten by this classifier; a new ID is only
/// created later if the controller explicitly recreates the invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentContinuation {
    Preserve { invocation_id: String },
    Recreate { reason: &'static str },
}

impl AgentContinuation {
    fn classification(&self) -> &'static str {
        match self {
            Self::Preserve { .. } => "preserve",
            Self::Recreate { .. } => "recreate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProtectedPr {
    number: u64,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OrderedBranchSpec {
    branch: String,
    parent_branch: String,
    parent_agent: String,
    agent_name: String,
    slice_id: String,
    /// Run-checkpoint scope that owns this slice, relative to
    /// `.exo/tl-loop`: the root run is `["root"]`, a sub-TL stage `stage` is
    /// `["root", "stage"]`. Durable slice status is read from exactly this
    /// checkpoint, never guessed from a branch name.
    run_scope: Vec<String>,
    identity_worktree: PathBuf,
    worktree: PathBuf,
}

#[derive(Debug, Serialize)]
struct OrderedSubTLProvisionRequest {
    agent_name: String,
    birth_branch: String,
    parent_branch: String,
    working_dir: PathBuf,
    slice_id: String,
    pr_number: Option<u64>,
    head_sha: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OrderedSubTLProvisionResponse {
    provisioned: bool,
    agent_name: String,
    invocation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OrderedIdentityState {
    Missing,
    Matching,
    Mismatched,
}

impl OrderedIdentityState {
    fn label(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Matching => "matching",
            Self::Mismatched => "mismatched",
        }
    }
}

/// The slice status recorded in the run checkpoint this plan is about to
/// discard. Only a durable checkpoint can prove a stage was operator-skipped
/// or a leaf was merged; an unreadable or absent checkpoint is `Unknown` so
/// every protective gate keeps refusing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DurableSliceState {
    #[default]
    Unknown,
    Skipped,
    Merged,
    Other,
}

impl DurableSliceState {
    fn from_status(status: Option<&str>) -> Self {
        match status {
            Some("skipped") => Self::Skipped,
            Some("merged") => Self::Merged,
            Some(_) => Self::Other,
            None => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OrderedBranchObservation {
    branch_exists: bool,
    agent_dir_exists: bool,
    identity: OrderedIdentityState,
    worktree_exists: bool,
    worktree_branch: Option<String>,
    attached_worktree: Option<PathBuf>,
    dirty_worktree: bool,
    /// Whether the recorded invocation still gates cleanup. A proven-stale
    /// invocation is `false` here even while its historical record says
    /// `running`.
    live_invocation: bool,
    /// Human-readable reconciliation outcome. For a gate this is the exact
    /// unprovable/live reason; for a recovery it names the proven evidence.
    invocation_note: Option<String>,
    /// Proven-stale evidence, appended once as an audited recovery record on
    /// the destructive path.
    stale_invocation: Option<StaleInvocationEvidence>,
    /// Collected evidence for a legacy invocation with no process identity.
    /// It is audited on the destructive path whether it proves staleness or
    /// keeps the gate.
    legacy_invocation_evidence: Option<LegacyInvocationEvidence>,
    durable_slice: DurableSliceState,
    unique_commits: Option<u64>,
    publications: Vec<u64>,
    protected_publications: Vec<u64>,
}

/// A closed classification of why a branch cleanup is gated.
///
/// The human-readable message on [`Gate`] is for display and audit only. Every
/// decision, including which gate an explicit fresh-cleanup authorization may
/// override, matches on this kind. `Other` means the reason is unclassified
/// and is therefore never overridable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateKind {
    MissingIdentity,
    HeadDrift,
    PublicationEvidence,
    LiveInvocation,
    WorktreeShape,
    Dirty,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Gate {
    kind: GateKind,
    message: String,
}

impl Gate {
    fn new(kind: GateKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OrderedBranchAction {
    Remove,
    Preserve(Gate),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OrderedBranchCleanup {
    spec: OrderedBranchSpec,
    observation: OrderedBranchObservation,
    action: OrderedBranchAction,
}

impl OrderedBranchCleanup {
    fn gate(&self) -> Option<&str> {
        match &self.action {
            OrderedBranchAction::Remove => None,
            OrderedBranchAction::Preserve(gate) => Some(&gate.message),
        }
    }

    fn gate_kind(&self) -> Option<GateKind> {
        match &self.action {
            OrderedBranchAction::Remove => None,
            OrderedBranchAction::Preserve(gate) => Some(gate.kind),
        }
    }

    fn render(&self) -> String {
        let observation = &self.observation;
        let unique_commits = observation
            .unique_commits
            .map_or_else(|| "unknown".to_owned(), |count| count.to_string());
        let publications = if observation.publications.is_empty() {
            "none".to_owned()
        } else {
            observation
                .publications
                .iter()
                .map(|number| {
                    if observation.protected_publications.contains(number) {
                        format!("#{number} [PROTECTED]")
                    } else {
                        format!("#{number}")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let action = match &self.action {
            OrderedBranchAction::Remove => "remove".to_owned(),
            OrderedBranchAction::Preserve(gate) => format!("preserve [GATE: {}]", gate.message),
        };
        let invocation = observation
            .invocation_note
            .as_ref()
            .map(|note| format!(", invocation={note}"))
            .unwrap_or_default();
        format!(
            "  {} -> {} (parent={}, identity={}, worktree={}, unique_commits={}, publication={}{})",
            self.spec.branch,
            action,
            self.spec.parent_branch,
            observation.identity.label(),
            if observation.worktree_exists {
                "present"
            } else {
                "absent"
            },
            unique_commits,
            publications,
            invocation,
        )
    }
}

/// Disposal decision for one issue-owned leaf branch published outside the
/// ordered sub-TL tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LeafBranchCleanup {
    branch: String,
    base_branch: String,
    head_sha: String,
    pr_number: u64,
    agent: Option<String>,
    remote_name: String,
    /// The registered worktree path captured at planning time. Checked even
    /// after the branch is deleted, when a surviving worktree may be detached.
    worktree: Option<PathBuf>,
    /// The durable identity's recorded `working_dir`, captured at planning so
    /// it can be checked even after the identity directory is removed.
    identity_worktree: Option<PathBuf>,
    local_head: Option<String>,
    remote_head: Option<String>,
    unmerged_commits: Option<u64>,
    dirty: bool,
    live: bool,
    protected: bool,
    action: OrderedBranchAction,
}

impl LeafBranchCleanup {
    fn gate(&self) -> Option<&str> {
        match &self.action {
            OrderedBranchAction::Remove => None,
            OrderedBranchAction::Preserve(gate) => Some(&gate.message),
        }
    }

    fn gate_kind(&self) -> Option<GateKind> {
        match &self.action {
            OrderedBranchAction::Remove => None,
            OrderedBranchAction::Preserve(gate) => Some(gate.kind),
        }
    }

    fn render(&self) -> String {
        let action = match &self.action {
            OrderedBranchAction::Remove => {
                let preserve_action = match self.unmerged_commits {
                    Some(0) => "no unmerged commits".to_owned(),
                    Some(1) => "preserve 1 unmerged commit".to_owned(),
                    Some(count) => format!("preserve {count} unmerged commits"),
                    None => {
                        "unmerged commit count unknown; preservation will be verified".to_owned()
                    }
                };
                let remote_action = self.remote_head.as_ref().map_or_else(
                    || "no remote ref".to_owned(),
                    |sha| {
                        format!(
                            "delete {}/{} with lease {sha}",
                            self.remote_name, self.branch
                        )
                    },
                );
                format!("remove [{preserve_action}, {remote_action}]")
            }
            OrderedBranchAction::Preserve(gate) => format!("preserve [GATE: {}]", gate.message),
        };
        format!(
            "  {} -> {} (pr=#{}, head={}, local_head={}, remote={}/{}, remote_head={}, worktree={}, dirty={}, protected={})",
            self.branch,
            action,
            self.pr_number,
            self.head_sha,
            self.local_head.as_deref().unwrap_or("absent"),
            self.remote_name,
            self.branch,
            self.remote_head.as_deref().unwrap_or("absent"),
            self.worktree
                .as_ref()
                .map_or_else(|| "none".to_owned(), |path| path.display().to_string()),
            self.dirty,
            self.protected,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn leaf_branch_action(
    head_sha: &str,
    local_head: Option<&str>,
    remote_head: Option<&str>,
    worktree: Option<&Path>,
    dirty: bool,
    live: bool,
    protected: bool,
    project_dir: &Path,
) -> OrderedBranchAction {
    if live {
        return OrderedBranchAction::Preserve(Gate::new(
            GateKind::LiveInvocation,
            "live leaf invocation",
        ));
    }
    if protected {
        return OrderedBranchAction::Preserve(Gate::new(
            GateKind::PublicationEvidence,
            "protected publication",
        ));
    }
    if dirty {
        return OrderedBranchAction::Preserve(Gate::new(GateKind::Dirty, "dirty leaf worktree"));
    }
    if let Some(path) = worktree {
        if !path.starts_with(project_dir) {
            return OrderedBranchAction::Preserve(Gate::new(
                GateKind::WorktreeShape,
                "leaf worktree is outside the project",
            ));
        }
    }
    // A same-name branch is never proof of ownership: every present ref must
    // equal the recorded publication head before the branch may be disposed.
    if let Some(head) = local_head {
        if head != head_sha {
            return OrderedBranchAction::Preserve(Gate::new(
                GateKind::HeadDrift,
                "local branch head does not match the recorded publication head",
            ));
        }
    }
    if let Some(head) = remote_head {
        if head != head_sha {
            return OrderedBranchAction::Preserve(Gate::new(
                GateKind::HeadDrift,
                "remote branch head does not match the recorded publication head",
            ));
        }
    }
    OrderedBranchAction::Remove
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RecreatePlan {
    worktrees: Vec<PathBuf>,
    ordered_branches: Vec<OrderedBranchCleanup>,
    leaf_branches: Vec<LeafBranchCleanup>,
    prs_to_close: Vec<u64>,
    prs_to_remove: Vec<u64>,
    protected: Vec<ProtectedPr>,
    dirty_worktrees: Vec<PathBuf>,
}

impl RecreatePlan {
    fn render(&self) -> String {
        let mut output = String::from("ExoMonad --recreate destruction plan:");
        output.push_str("\nWorktrees:");
        if self.worktrees.is_empty() {
            output.push_str("\n  (none)");
        } else {
            for path in &self.worktrees {
                let dirty = self.dirty_worktrees.iter().any(|item| item == path);
                output.push_str(&format!(
                    "\n  {}{}",
                    path.display(),
                    if dirty { " [DIRTY]" } else { "" }
                ));
            }
        }
        output.push_str("\nPRs to close:");
        if self.prs_to_close.is_empty() {
            output.push_str("\n  (none)");
        } else {
            for number in &self.prs_to_close {
                output.push_str(&format!("\n  #{number}"));
            }
        }
        output.push_str("\nPublication records to remove:");
        if self.prs_to_remove.is_empty() {
            output.push_str("\n  (none)");
        } else {
            for number in &self.prs_to_remove {
                output.push_str(&format!("\n  #{number}"));
            }
        }
        output.push_str("\nOrdered controller branches:");
        if self.ordered_branches.is_empty() {
            output.push_str("\n  (none)");
        } else {
            for branch in &self.ordered_branches {
                output.push('\n');
                output.push_str(&branch.render());
            }
        }
        output.push_str("\nIssue-owned leaf branches:");
        if self.leaf_branches.is_empty() {
            output.push_str("\n  (none)");
        } else {
            for branch in &self.leaf_branches {
                output.push('\n');
                output.push_str(&branch.render());
            }
        }
        output.push_str("\nProtected PRs:");
        if self.protected.is_empty() {
            output.push_str("\n  (none)");
        } else {
            for protected in &self.protected {
                output.push_str(&format!("\n  #{} ({})", protected.number, protected.reason));
            }
        }
        output
    }
}

fn ordered_branch_action(
    spec: OrderedBranchSpec,
    observation: OrderedBranchObservation,
    authorized_publications: &[u64],
) -> Option<OrderedBranchCleanup> {
    let has_evidence = observation.branch_exists
        || observation.agent_dir_exists
        || observation.worktree_exists
        || !observation.publications.is_empty();
    if !has_evidence {
        return None;
    }

    let preserve = |kind: GateKind, reason: &str| OrderedBranchCleanup {
        spec: spec.clone(),
        observation: observation.clone(),
        action: OrderedBranchAction::Preserve(Gate::new(kind, reason)),
    };
    if observation.live_invocation && observation.durable_slice != DurableSliceState::Skipped {
        return Some(preserve(
            GateKind::LiveInvocation,
            observation
                .invocation_note
                .as_deref()
                .unwrap_or("live ordered controller invocation"),
        ));
    }
    if observation.dirty_worktree {
        return Some(preserve(
            GateKind::Dirty,
            "dirty ordered controller worktree",
        ));
    }
    if observation.identity == OrderedIdentityState::Mismatched {
        return Some(preserve(
            GateKind::Other,
            "durable identity does not match the same-plan owner",
        ));
    }
    // Crash residue: a prior disposal removed the branch before the durable
    // identity. The branch is already gone, so completing the interrupted
    // cleanup (removing the matching identity) is the only idempotent action.
    if !observation.branch_exists
        && observation.identity == OrderedIdentityState::Matching
        && !observation.worktree_exists
        && observation.attached_worktree.is_none()
        && observation.publications.is_empty()
    {
        return Some(OrderedBranchCleanup {
            spec,
            observation,
            action: OrderedBranchAction::Remove,
        });
    }
    if observation.agent_dir_exists && observation.identity == OrderedIdentityState::Missing {
        return Some(preserve(
            GateKind::MissingIdentity,
            "agent metadata exists without a durable identity",
        ));
    }
    if observation.worktree_exists && observation.identity == OrderedIdentityState::Missing {
        return Some(preserve(
            GateKind::MissingIdentity,
            "ordered worktree exists without a durable identity",
        ));
    }
    if observation.worktree_exists && observation.worktree_branch.as_deref() != Some(&spec.branch) {
        return Some(preserve(
            GateKind::WorktreeShape,
            "ordered worktree is not checked out on its owned branch",
        ));
    }
    if observation.attached_worktree.is_some() && !observation.worktree_exists {
        return Some(preserve(
            GateKind::WorktreeShape,
            "git still records an ordered worktree whose path is missing",
        ));
    }
    if observation.attached_worktree.is_some()
        && observation.attached_worktree.as_deref() != Some(spec.worktree.as_path())
    {
        return Some(preserve(
            GateKind::WorktreeShape,
            "owned branch is attached to an unexpected worktree",
        ));
    }
    if observation.unique_commits != Some(0) {
        return Some(preserve(
            GateKind::Other,
            "ordered branch base or unique commits cannot be verified",
        ));
    }
    if observation
        .publications
        .iter()
        .any(|number| !authorized_publications.contains(number))
    {
        return Some(preserve(
            GateKind::PublicationEvidence,
            "publication evidence is not scheduled for disposal by this plan",
        ));
    }

    Some(OrderedBranchCleanup {
        spec,
        observation,
        action: OrderedBranchAction::Remove,
    })
}

fn plan_worktree_path(project_dir: &Path, parent_worktree: &Path, entry: &Value) -> PathBuf {
    let Some(raw) = entry.get("worktree").and_then(Value::as_str) else {
        return parent_worktree.to_path_buf();
    };
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        project_dir.join(path)
    }
}

fn collect_ordered_branch_specs(
    project_dir: &Path,
    plan: &Value,
    parent_branch: &str,
    parent_agent: &str,
    parent_worktree: &Path,
    run_scope: &[String],
    specs: &mut Vec<OrderedBranchSpec>,
) -> Result<()> {
    let Some(entries) = plan.get("sub_tls").and_then(Value::as_array) else {
        return Ok(());
    };
    for entry in entries {
        let object = entry
            .as_object()
            .context("ordered sub-TL plan entry must be an object")?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .context("ordered sub-TL plan entry is missing a name")?;
        let agent_name = object
            .get("agent_id")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(name);
        let branch = format!("{parent_branch}.{agent_name}");
        let worktree = if object.contains_key("worktree") {
            plan_worktree_path(project_dir, parent_worktree, entry)
        } else {
            parent_worktree.join(agent_name)
        };
        specs.push(OrderedBranchSpec {
            branch: branch.clone(),
            parent_branch: parent_branch.to_owned(),
            parent_agent: parent_agent.to_owned(),
            agent_name: agent_name.to_owned(),
            slice_id: name.to_owned(),
            run_scope: run_scope.to_vec(),
            identity_worktree: worktree.clone(),
            worktree: worktree.clone(),
        });
        let nested = object.get("plan").cloned().unwrap_or_else(|| {
            let mut inline = serde_json::Map::new();
            for key in ["workers", "leaves", "sub_tls"] {
                if let Some(value) = object.get(key) {
                    inline.insert(key.to_owned(), value.clone());
                }
            }
            Value::Object(inline)
        });
        // A stage's own children are sliced in that stage's checkpoint, whose
        // run id is the stage name.
        let mut child_scope = run_scope.to_vec();
        child_scope.push(name.to_owned());
        collect_ordered_branch_specs(
            project_dir,
            &nested,
            &branch,
            agent_name,
            &worktree,
            &child_scope,
            specs,
        )?;
    }
    Ok(())
}

fn recreate_root_branch(project_dir: &Path) -> String {
    let identity = project_dir.join(".exo/agents/root/identity.json");
    if let Ok(contents) = std::fs::read_to_string(identity) {
        if let Ok(value) = serde_json::from_str::<Value>(&contents) {
            if let Some(branch) = value.get("birth_branch").and_then(Value::as_str) {
                if !branch.is_empty() {
                    return branch.to_owned();
                }
            }
        }
    }
    std::fs::read_to_string(project_dir.join(".exo/agents/root/.birth_branch"))
        .map(|branch| branch.trim().to_owned())
        .ok()
        .filter(|branch| !branch.is_empty())
        .unwrap_or_else(|| "main".to_owned())
}

fn ordered_branch_specs(project_dir: &Path) -> Result<Vec<OrderedBranchSpec>> {
    let plan = read_plan_snapshot_bytes(project_dir)?.or(requested_plan_bytes(project_dir)?);
    let Some(bytes) = plan else {
        return Ok(Vec::new());
    };
    let document = serde_json::from_slice::<Value>(&bytes)
        .context("failed to parse the plan while inspecting ordered branch ownership")?;
    let plan = document.get("plan").unwrap_or(&document);
    let root_branch = recreate_root_branch(project_dir);
    let mut specs = Vec::new();
    collect_ordered_branch_specs(
        project_dir,
        plan,
        &root_branch,
        "root",
        &project_dir.join(".exo/worktrees"),
        &["root".to_owned()],
        &mut specs,
    )?;
    specs.sort_by(|left, right| {
        right
            .branch
            .matches('.')
            .count()
            .cmp(&left.branch.matches('.').count())
            .then_with(|| left.branch.cmp(&right.branch))
    });
    Ok(specs)
}

fn git_branch_exists(project_dir: &Path, branch: &str) -> Result<bool> {
    let output = std::process::Command::new("git")
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .current_dir(project_dir)
        .output()
        .context("failed to inspect ordered branch")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "failed to inspect ordered branch {branch}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn git_worktree_for_branch(project_dir: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let output = std::process::Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(project_dir)
        .output()
        .context("failed to inspect ordered branch worktrees")?;
    if !output.status.success() {
        anyhow::bail!(
            "failed to list ordered branch worktrees: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut path = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(value) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(value));
        } else if line.strip_prefix("branch refs/heads/") == Some(branch) {
            return Ok(path);
        }
    }
    Ok(None)
}

fn ordered_unique_commits(project_dir: &Path, parent: &str, branch: &str) -> Result<u64> {
    let revision = format!("{parent}..{branch}");
    let output = std::process::Command::new("git")
        .args(["rev-list", "--count", &revision])
        .current_dir(project_dir)
        .output()
        .context("failed to inspect ordered branch commits")?;
    if !output.status.success() {
        anyhow::bail!(
            "cannot verify ordered branch base {parent} for {branch}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .with_context(|| format!("git returned an invalid commit count for {branch}"))
}

fn ordered_identity_state(
    project_dir: &Path,
    spec: &OrderedBranchSpec,
) -> Result<OrderedIdentityState> {
    let path = project_dir
        .join(".exo/agents")
        .join(&spec.agent_name)
        .join("identity.json");
    if !path.exists() {
        return Ok(OrderedIdentityState::Missing);
    }
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return Ok(OrderedIdentityState::Mismatched);
    };
    let Ok(value) = serde_json::from_str::<Value>(&contents) else {
        return Ok(OrderedIdentityState::Mismatched);
    };
    let expected = serde_json::json!({
        "agent_name": spec.agent_name,
        "slug": spec.agent_name,
        "agent_type": "codex",
        "birth_branch": spec.branch,
        "parent_branch": spec.parent_branch,
        "working_dir": spec.identity_worktree,
        "display_name": format!("🤖 {}", spec.agent_name),
        "topology": "worktree_per_agent",
        "model": null,
        "effort": null,
        "ledger_owned": true,
        "slice_id": spec.slice_id,
    });
    Ok((value == expected)
        .then_some(OrderedIdentityState::Matching)
        .unwrap_or(OrderedIdentityState::Mismatched))
}

/// The exact run checkpoint that owns a slice, relative to `.exo/tl-loop`.
fn run_checkpoint_path(project_dir: &Path, run_scope: &[String]) -> PathBuf {
    let mut path = project_dir.join(".exo/tl-loop");
    for segment in run_scope {
        path.push(segment);
    }
    path.push("run.json");
    path
}

fn checkpoint_slice_status(path: &Path, slice_id: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let document = serde_json::from_slice::<Value>(&bytes).ok()?;
    document
        .get("slices")?
        .get(slice_id)?
        .get("status")?
        .as_str()
        .map(str::to_owned)
}

fn durable_ordered_slice_state(project_dir: &Path, spec: &OrderedBranchSpec) -> DurableSliceState {
    let path = run_checkpoint_path(project_dir, &spec.run_scope);
    DurableSliceState::from_status(checkpoint_slice_status(&path, &spec.slice_id).as_deref())
}

/// Does this slice record describe the leaf publication? A publication is only
/// accounted for by a slice that agrees on the branch, the slice id when the
/// record carries one, and the published PR number. A slice without that PR
/// number is not proof, so it does not count.
fn slice_record_matches_publication(slice: &Value, publication: &PublishedHead) -> bool {
    if slice.get("branch").and_then(Value::as_str) != Some(publication.head_branch.as_str()) {
        return false;
    }
    if let Some(slice_id) = publication.slice_id.as_deref() {
        if slice.get("id").and_then(Value::as_str) != Some(slice_id) {
            return false;
        }
    }
    slice.get("pr_number").and_then(Value::as_u64) == Some(publication.pr_number)
}

fn collect_checkpoint_documents(root: &Path, documents: &mut Vec<Value>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_checkpoint_documents(&entry.path(), documents);
        } else if entry.file_name() == "run.json" {
            if let Ok(bytes) = std::fs::read(entry.path()) {
                if let Ok(document) = serde_json::from_slice::<Value>(&bytes) {
                    documents.push(document);
                }
            }
        }
    }
}

/// A leaf publication is accounted for only when every current-run slice
/// record that describes it says `merged`. Conflicting or partial evidence is
/// `Unknown`, which keeps the missing-identity gate refusing.
fn durable_leaf_slice_state(project_dir: &Path, publication: &PublishedHead) -> DurableSliceState {
    let mut documents = Vec::new();
    collect_checkpoint_documents(&project_dir.join(".exo/tl-loop/root"), &mut documents);
    let mut statuses = Vec::new();
    for document in &documents {
        let Some(slices) = document.get("slices").and_then(Value::as_object) else {
            continue;
        };
        for slice in slices.values() {
            if slice_record_matches_publication(slice, publication) {
                statuses.push(DurableSliceState::from_status(
                    slice.get("status").and_then(Value::as_str),
                ));
            }
        }
    }
    if statuses.is_empty() {
        return DurableSliceState::Unknown;
    }
    let first = statuses[0];
    if statuses.iter().all(|status| *status == first) {
        first
    } else {
        DurableSliceState::Unknown
    }
}

async fn inspect_ordered_branch(
    project_dir: &Path,
    spec: OrderedBranchSpec,
    publications: &[PublishedHead],
    protected: &[ProtectedPr],
    authorized_publications: &[u64],
    probe: &LivenessProbe,
) -> Result<Option<OrderedBranchCleanup>> {
    // A completed fresh-plan cleanup retires the exact branch through its
    // immutable operation record. The record is trusted only while the backup
    // ref still proves the preserved head and the branch and worktree are
    // still gone; anything that reappeared falls back to the normal gates.
    if !spec.worktree.exists()
        && fresh_cleanup::cleanup_retirement_honored(project_dir, &spec.branch)?.is_some()
    {
        return Ok(None);
    }
    let branch_exists = git_branch_exists(project_dir, &spec.branch)?;
    let agent_dir = project_dir.join(".exo/agents").join(&spec.agent_name);
    let worktree_exists = spec.worktree.exists();
    let worktree_branch = if worktree_exists {
        Some(
            std::process::Command::new("git")
                .args(["branch", "--show-current"])
                .current_dir(&spec.worktree)
                .output()
                .context("failed to inspect ordered worktree branch")
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())?,
        )
    } else {
        None
    };
    let attached_worktree = git_worktree_for_branch(project_dir, &spec.branch)?;
    let unique_commits = branch_exists
        .then(|| ordered_unique_commits(project_dir, &spec.parent_branch, &spec.branch))
        .transpose()?;
    let branch_publications = publications
        .iter()
        .filter(|publication| publication.head_branch == spec.branch)
        .map(|publication| publication.pr_number)
        .collect::<Vec<_>>();
    let protected_publications = protected
        .iter()
        .filter(|publication| branch_publications.contains(&publication.number))
        .map(|publication| publication.number)
        .collect::<Vec<_>>();
    let invocation = read_invocation_conservatively(&agent_dir).await;
    let durable_slice = durable_ordered_slice_state(project_dir, &spec);
    let mut live_invocation = invocation.as_ref().is_some_and(|record| record.is_live());
    let mut invocation_note = None;
    let mut stale_invocation = None;
    let mut legacy_invocation_evidence = None;
    if let Some(record) = invocation.as_ref().filter(|record| record.is_live()) {
        // #1602 already ignores an invocation for a durably skipped slice.
        // Reporting the same observation keeps that decision unchanged; only
        // a non-skipped stage goes through stale-invocation reconciliation.
        if durable_slice != DurableSliceState::Skipped {
            match classify_live_invocation(project_dir, &agent_dir, &spec.agent_name, record, probe)
                .await?
            {
                InvocationLiveness::NotLive => live_invocation = false,
                InvocationLiveness::Live { reason } => {
                    live_invocation = true;
                    invocation_note = Some(reason);
                }
                InvocationLiveness::Stale { evidence } => {
                    live_invocation = false;
                    invocation_note = Some(evidence.summary());
                    stale_invocation = Some(evidence);
                }
                InvocationLiveness::LegacyStale { evidence } => {
                    live_invocation = false;
                    invocation_note = Some(evidence.summary());
                    legacy_invocation_evidence = Some(evidence);
                }
                InvocationLiveness::LegacyGated { evidence, reason } => {
                    live_invocation = true;
                    invocation_note = Some(reason);
                    legacy_invocation_evidence = Some(evidence);
                }
            }
        }
    }
    let observation = OrderedBranchObservation {
        branch_exists,
        agent_dir_exists: agent_dir.exists(),
        identity: ordered_identity_state(project_dir, &spec)?,
        worktree_exists,
        worktree_branch,
        attached_worktree,
        dirty_worktree: worktree_exists && worktree_is_dirty(&spec.worktree),
        live_invocation,
        invocation_note,
        stale_invocation,
        legacy_invocation_evidence,
        durable_slice,
        unique_commits,
        publications: branch_publications,
        protected_publications,
    };
    let mut cleanup = ordered_branch_action(spec, observation, authorized_publications);
    if let Some(branch) = cleanup.as_mut() {
        if !branch.spec.worktree.starts_with(project_dir) {
            branch.action = OrderedBranchAction::Preserve(Gate::new(
                GateKind::WorktreeShape,
                "ordered worktree is outside the project",
            ));
        }
    }
    Ok(cleanup)
}

fn recreate_worktree_paths(project_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for root in [
        project_dir.join(".exo/worktrees"),
        project_dir.join(".exo/companions"),
    ] {
        if !root.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    Ok(paths)
}

fn git_ref_sha(project_dir: &Path, reference: &str) -> Result<Option<String>> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", reference])
        .current_dir(project_dir)
        .output()
        .context("failed to resolve git reference")?;
    if output.status.success() {
        Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ))
    } else {
        Ok(None)
    }
}

pub(super) fn recreate_remote_name(project_dir: &Path) -> String {
    std::process::Command::new("git")
        .args(["config", "--get", "exomonad.remote"])
        .current_dir(project_dir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "origin".to_owned())
}

pub(super) fn remote_branch_sha(
    project_dir: &Path,
    remote: &str,
    branch: &str,
) -> Result<Option<String>> {
    let output = std::process::Command::new("git")
        .args([
            "ls-remote",
            "--heads",
            remote,
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(project_dir)
        .output()
        .with_context(|| format!("failed to inspect remote branch {remote}/{branch}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "failed to inspect remote branch {remote}/{branch}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .map(str::to_owned))
}

pub(super) fn remote_is_configured(project_dir: &Path, remote: &str) -> bool {
    std::process::Command::new("git")
        .args(["config", "--get", &format!("remote.{remote}.url")])
        .current_dir(project_dir)
        .output()
        .map(|output| output.status.success() && !output.stdout.is_empty())
        .unwrap_or(false)
}

pub(super) fn delete_remote_branch_with_lease(
    project_dir: &Path,
    remote: &str,
    branch: &str,
    expected_sha: &str,
) -> Result<()> {
    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected_sha}");
    let refspec = format!(":refs/heads/{branch}");
    let output = std::process::Command::new("git")
        .args(["push", "--recurse-submodules=no", remote, &lease, &refspec])
        .current_dir(project_dir)
        .output()
        .with_context(|| format!("failed to delete remote branch {remote}/{branch}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "failed to delete remote branch {remote}/{branch} with expected head {expected_sha}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn leaf_identity_mismatch(
    project_dir: &Path,
    publication: &PublishedHead,
    branch: &str,
    durable_slice: DurableSliceState,
) -> Option<Gate> {
    let Some(agent) = publication
        .author_agent
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    else {
        return Some(Gate::new(
            GateKind::Other,
            "publication is missing a durable author identity",
        ));
    };
    let path = project_dir
        .join(".exo/agents")
        .join(agent)
        .join("identity.json");
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        // A merged leaf is fully accounted for by the durable run state and
        // the retained base ref, so its missing identity cannot lose
        // unpublished work. Any other missing identity still gates.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (durable_slice != DurableSliceState::Merged).then(|| {
                Gate::new(
                    GateKind::MissingIdentity,
                    "durable leaf identity is missing",
                )
            });
        }
        Err(_) => {
            return Some(Gate::new(
                GateKind::Other,
                "durable leaf identity is unreadable",
            ))
        }
    };
    let Ok(value) = serde_json::from_str::<Value>(&contents) else {
        return Some(Gate::new(
            GateKind::Other,
            "durable leaf identity is unreadable",
        ));
    };
    if value.get("birth_branch").and_then(Value::as_str) != Some(branch) {
        return Some(Gate::new(
            GateKind::Other,
            "durable leaf identity does not own this branch",
        ));
    }
    // The recorded working directory must be inside this project when present.
    if let Some(worktree) = value.get("working_dir").and_then(Value::as_str) {
        let path = PathBuf::from(worktree);
        let absolute = if path.is_absolute() {
            path
        } else {
            project_dir.join(path)
        };
        if !absolute.starts_with(project_dir) {
            return Some(Gate::new(
                GateKind::WorktreeShape,
                "durable leaf identity worktree is outside the project",
            ));
        }
    }
    None
}

/// Compare a live PR against the recorded publication. Ownership is verified
/// regardless of the PR's state: a closed or merged PR still records the exact
/// head/base it was opened from, so a stale publication can never authorize
/// cleanup of a different PR.
fn forgejo_pr_mismatch(
    pr: &exomonad_core::services::forgejo::ForgejoPullRequest,
    publication: &PublishedHead,
    branch: &str,
) -> Option<Gate> {
    if pr.head_ref.as_str() != branch {
        return Some(Gate::new(
            GateKind::Other,
            "Forgejo PR head branch does not match the recorded publication",
        ));
    }
    if pr.base_ref.as_str() != publication.base_branch {
        return Some(Gate::new(
            GateKind::Other,
            "Forgejo PR base branch does not match the recorded publication",
        ));
    }
    match pr.head_sha.as_deref() {
        Some(sha) if sha == publication.head_sha => None,
        Some(_) => Some(Gate::new(
            GateKind::HeadDrift,
            "Forgejo PR head does not match the recorded publication",
        )),
        None => Some(Gate::new(
            GateKind::Other,
            "Forgejo PR head is unavailable; ownership cannot be verified",
        )),
    }
}

async fn leaf_forgejo_mismatch(
    client: &ForgejoClient,
    repo: &RepoInfo,
    publication: &PublishedHead,
    branch: &str,
) -> Result<Option<Gate>> {
    let pr = client
        .get_pull_request(
            &repo.owner,
            &repo.repo,
            exomonad_core::domain::PRNumber::new(publication.pr_number),
        )
        .await?;
    Ok(forgejo_pr_mismatch(&pr, publication, branch))
}

async fn leaf_branch_cleanups(
    project_dir: &Path,
    registry: &[PublishedHead],
    protected: &[ProtectedPr],
    covered_branches: &HashSet<String>,
    forgejo: Option<(&ForgejoClient, &RepoInfo)>,
) -> Result<Vec<LeafBranchCleanup>> {
    let remote = recreate_remote_name(project_dir);
    let mut cleanups = Vec::new();
    let mut seen = HashSet::new();
    for publication in registry {
        let branch = publication.head_branch.trim();
        if branch.is_empty() || covered_branches.contains(branch) || !seen.insert(branch.to_owned())
        {
            continue;
        }
        let local_head = git_ref_sha(project_dir, &format!("refs/heads/{branch}"))?;
        let (worktree, worktree_unverifiable) =
            leaf_worktree_state(project_dir, branch, publication.author_agent.as_deref())?;
        // Remote-only or identity-only residue from an interrupted cleanup must
        // still be enumerated so the next recreate can finish it.
        let remote_head = remote_branch_sha(project_dir, &remote, branch)?;
        let identity_present =
            leaf_identity_dir(project_dir, publication).is_some_and(|dir| dir.is_dir());
        // A completed fresh-plan cleanup retires the exact branch through its
        // immutable operation record: every local ref and the worktree are
        // gone, the backup ref proves the preserved head, and the retirement
        // names the exact remote head. A PRESERVE-REMOTE operation is honored
        // only while the remote still points at that recorded head; a moved
        // remote head un-retires the branch and gates. A DELETE-REMOTE
        // operation is honored only when the remote ref is proven absent.
        if local_head.is_none()
            && worktree.is_none()
            && fresh_cleanup::cleanup_retirement_honored(project_dir, branch)?.is_some()
        {
            continue;
        }
        if local_head.is_none() && worktree.is_none() && remote_head.is_none() && !identity_present
        {
            continue;
        }
        let dirty = worktree
            .as_ref()
            .is_some_and(|path| worktree_is_dirty(path));
        let live = match publication.author_agent.as_deref() {
            Some(agent) => {
                let agent_dir = project_dir.join(".exo/agents").join(agent);
                read_invocation_conservatively(&agent_dir)
                    .await
                    .is_some_and(|invocation| invocation.is_live())
            }
            None => false,
        };
        let is_protected = protected
            .iter()
            .any(|item| item.number == publication.pr_number);
        let durable_slice = durable_leaf_slice_state(project_dir, publication);
        let mut preserve_reason =
            leaf_identity_mismatch(project_dir, publication, branch, durable_slice);
        if preserve_reason.is_none() && worktree_unverifiable {
            preserve_reason = Some(Gate::new(
                GateKind::WorktreeShape,
                "leaf worktree is not registered with git; dirty state cannot be verified",
            ));
        }
        if preserve_reason.is_none() {
            if let Some((client, repo)) = forgejo {
                preserve_reason = leaf_forgejo_mismatch(client, repo, publication, branch).await?;
            }
        }
        let action = match preserve_reason {
            Some(gate) => OrderedBranchAction::Preserve(gate),
            None => leaf_branch_action(
                &publication.head_sha,
                local_head.as_deref(),
                remote_head.as_deref(),
                worktree.as_deref(),
                dirty,
                live,
                is_protected,
                project_dir,
            ),
        };
        let unmerged_commits =
            leaf_unique_commits(project_dir, &publication.base_branch, &publication.head_sha).ok();
        let identity_worktree = leaf_identity_worktree(project_dir, publication);
        cleanups.push(LeafBranchCleanup {
            branch: branch.to_owned(),
            base_branch: publication.base_branch.clone(),
            head_sha: publication.head_sha.clone(),
            pr_number: publication.pr_number,
            agent: publication.author_agent.clone(),
            remote_name: remote.clone(),
            worktree,
            identity_worktree,
            local_head,
            remote_head,
            unmerged_commits,
            dirty,
            live,
            protected: is_protected,
            action,
        });
    }
    cleanups.sort_by(|left, right| left.branch.cmp(&right.branch));
    Ok(cleanups)
}

fn worktree_is_dirty(path: &Path) -> bool {
    std::process::Command::new("git")
        .args([
            "-C",
            path.to_string_lossy().as_ref(),
            "status",
            "--porcelain",
        ])
        .output()
        .map(|output| output.status.success() && !output.stdout.is_empty())
        .unwrap_or(true)
}

/// The conventional worktree directory for an issue-owned leaf. Rederived from
/// the durable agent identity on every call (never cached from planning) so a
/// directory whose git worktree registration is missing is still recognized as
/// leaf-owned and can never be force-removed by the generic cleanup sweep.
fn conventional_leaf_worktree(project_dir: &Path, agent: Option<&str>) -> Option<PathBuf> {
    let agent = agent?.trim();
    if agent.is_empty() {
        return None;
    }
    let path = project_dir.join(".exo/worktrees").join(agent);
    path.is_dir().then_some(path)
}

/// Resolve a leaf's worktree from both possible locations: the git-registered
/// worktree (which may live elsewhere) and the conventional
/// `.exo/worktrees/<agent>` directory. A registered worktree does not excuse an
/// extra unregistered conventional directory, and an unregistered directory's
/// dirty state cannot be verified, so both are reported as unverifiable.
fn leaf_worktree_state(
    project_dir: &Path,
    branch: &str,
    agent: Option<&str>,
) -> Result<(Option<PathBuf>, bool)> {
    let registered = git_worktree_for_branch(project_dir, branch)?.filter(|path| path.is_dir());
    let conventional = conventional_leaf_worktree(project_dir, agent);
    let unverifiable = match (&registered, &conventional) {
        (None, Some(_)) => true,
        (Some(registered), Some(conventional)) => !same_path(registered, conventional),
        _ => false,
    };
    Ok((registered.or(conventional), unverifiable))
}

fn leaf_identity_dir(project_dir: &Path, publication: &PublishedHead) -> Option<PathBuf> {
    let agent = publication.author_agent.as_deref()?.trim();
    if agent.is_empty() {
        return None;
    }
    Some(project_dir.join(".exo/agents").join(agent))
}

fn existing_leaf_identity_dir(project_dir: &Path, agent: Option<&str>) -> Option<PathBuf> {
    let agent = agent?.trim();
    if agent.is_empty() {
        return None;
    }
    let path = project_dir.join(".exo/agents").join(agent);
    path.is_dir().then_some(path)
}

/// The durable identity's recorded `working_dir`, resolved to an absolute path.
/// Captured at planning time so it can be checked even after the identity
/// directory has been removed.
fn leaf_identity_worktree(project_dir: &Path, publication: &PublishedHead) -> Option<PathBuf> {
    let agent = publication.author_agent.as_deref()?.trim();
    if agent.is_empty() {
        return None;
    }
    let path = project_dir
        .join(".exo/agents")
        .join(agent)
        .join("identity.json");
    let contents = std::fs::read_to_string(&path).ok()?;
    let value = serde_json::from_str::<Value>(&contents).ok()?;
    let worktree = value.get("working_dir").and_then(Value::as_str)?;
    if worktree.trim().is_empty() {
        return None;
    }
    let recorded = PathBuf::from(worktree);
    Some(if recorded.is_absolute() {
        recorded
    } else {
        project_dir.join(recorded)
    })
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// A fresh observation of one leaf branch taken immediately before a
/// destructive step. Every present ref must still equal the recorded
/// publication head; a moved head, a dirty worktree, or an unverifiable
/// worktree refuses the disposal.
struct LeafObservation {
    local_head: Option<String>,
    remote_head: Option<String>,
    worktree: Option<PathBuf>,
    worktree_unverifiable: bool,
    dirty: bool,
}

fn observe_leaf_branch(project_dir: &Path, leaf: &LeafBranchCleanup) -> Result<LeafObservation> {
    let local_head = git_ref_sha(project_dir, &format!("refs/heads/{}", leaf.branch))?;
    // Never rely on the path captured at planning time: rederive both the
    // registered worktree and the conventional leaf directory so one created
    // after planning is gated.
    let (worktree, worktree_unverifiable) =
        leaf_worktree_state(project_dir, &leaf.branch, leaf.agent.as_deref())?;
    let dirty = worktree
        .as_ref()
        .is_some_and(|path| worktree_is_dirty(path));
    let remote_head = remote_branch_sha(project_dir, &leaf.remote_name, &leaf.branch)?;
    Ok(LeafObservation {
        local_head,
        remote_head,
        worktree_unverifiable,
        worktree,
        dirty,
    })
}

fn ensure_leaf_unchanged(leaf: &LeafBranchCleanup, observation: &LeafObservation) -> Result<()> {
    if observation.worktree_unverifiable {
        anyhow::bail!(
            "leaf branch {} worktree is not registered with git; refusing to dispose it",
            leaf.branch
        );
    }
    if observation.dirty {
        anyhow::bail!(
            "leaf branch {} became dirty during recreate; refusing to dispose it",
            leaf.branch
        );
    }
    if let Some(head) = observation.local_head.as_deref() {
        if head != leaf.head_sha {
            anyhow::bail!(
                "leaf branch {} head changed from {} to {} during recreate; refusing",
                leaf.branch,
                leaf.head_sha,
                head
            );
        }
    }
    if let Some(sha) = observation.remote_head.as_deref() {
        if sha != leaf.head_sha {
            anyhow::bail!(
                "remote branch {}/{} head changed from {} to {} during recreate; refusing",
                leaf.remote_name,
                leaf.branch,
                leaf.head_sha,
                sha
            );
        }
    }
    Ok(())
}

fn leaf_preservation_path(project_dir: &Path, branch: &str, head_sha: &str) -> PathBuf {
    let slug = branch.replace('/', "_");
    let short = &head_sha[..head_sha.len().min(12)];
    project_dir
        .join(".exo")
        .join("recreate-preserved")
        .join(format!("{slug}-{short}.bundle"))
}

fn leaf_unique_commits(project_dir: &Path, base_branch: &str, head_sha: &str) -> Result<u64> {
    let revision = format!("{base_branch}..{head_sha}");
    let output = std::process::Command::new("git")
        .args(["rev-list", "--count", &revision])
        .current_dir(project_dir)
        .output()
        .context("failed to inspect leaf branch commits")?;
    if !output.status.success() {
        anyhow::bail!(
            "cannot verify leaf base {base_branch} for {head_sha}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .with_context(|| format!("git returned an invalid commit count for {head_sha}"))
}

/// Whether the recorded head is contained in a ref that recreate will retain
/// (the publication's base branch). Identity-only residue whose head is already
/// in the base loses no unmerged commits when the identity is removed.
fn head_reachable_from_retained_refs(
    project_dir: &Path,
    base_branch: &str,
    head_sha: &str,
) -> bool {
    // Use the fully-qualified branch ref. A bare name resolves tags before
    // heads, so a tag named `main` pointing at the leaf head could otherwise
    // authorize identity removal while branch `main` does not contain it.
    let reference = format!("refs/heads/{base_branch}");
    if git_ref_sha(project_dir, &reference)
        .ok()
        .flatten()
        .is_none()
    {
        return false;
    }
    std::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", head_sha, &reference])
        .current_dir(project_dir)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Revalidate immediately before removing a leaf's durable identity. Both leaf
/// refs must be absent: a local or remote branch that reappeared after its
/// deletion step must never be left behind with the identity removed. The
/// worktree must still be verifiable, and when the cleanup relies on
/// reachability rather than a verified bundle the recorded head must still be
/// contained in a retained ref; any of these can have gone stale since the
/// preservation step.
fn ensure_identity_removal_safe(
    project_dir: &Path,
    leaf: &LeafBranchCleanup,
    receipt: &RecreateCleanupReceiptEntry,
) -> Result<()> {
    let observation = observe_leaf_branch(project_dir, leaf)?;
    ensure_leaf_unchanged(leaf, &observation)?;
    if observation.local_head.is_some() || observation.remote_head.is_some() {
        anyhow::bail!(
            "refusing to remove identity for {}: leaf refs are still present (local={}, remote={}); reconcile them before retrying",
            leaf.branch,
            observation.local_head.as_deref().unwrap_or("absent"),
            observation.remote_head.as_deref().unwrap_or("absent"),
        );
    }
    if receipt.preserved_bundle.is_some() {
        return Ok(());
    }
    if head_reachable_from_retained_refs(project_dir, &leaf.base_branch, &leaf.head_sha) {
        return Ok(());
    }
    anyhow::bail!(
        "identity removal for {} is unsafe: head {} is not reachable from retained branch {} and no verified preservation bundle exists",
        leaf.branch,
        leaf.head_sha,
        leaf.base_branch
    )
}

/// Re-observe a disposed leaf immediately before its publication record is
/// dropped. A finished leaf must leave nothing behind: no local or remote ref,
/// no worktree at any leaf-owned path, and no durable identity directory.
///
/// `git_worktree_for_branch` only matches a worktree still attached to the leaf
/// branch, so a worktree that survives branch deletion as a detached checkout
/// would otherwise be missed. The planned registered path and the durable
/// identity's recorded working_dir are therefore checked directly. Receipt
/// flags are never trusted, and a leaf-owned path outside the project gates
/// cleanup because it cannot be verified or safely acted on.
fn ensure_leaf_fully_disposed(project_dir: &Path, leaf: &LeafBranchCleanup) -> Result<()> {
    let observation = observe_leaf_branch(project_dir, leaf)?;
    let identity = existing_leaf_identity_dir(project_dir, leaf.agent.as_deref());
    let candidates = [
        ("observed worktree", observation.worktree.clone()),
        ("planned worktree", leaf.worktree.clone()),
        ("identity worktree", leaf.identity_worktree.clone()),
    ];
    for (label, path) in &candidates {
        let Some(path) = path else { continue };
        if !path.starts_with(project_dir) {
            anyhow::bail!(
                "refusing to remove publication metadata for {}: {label} {} is outside the project and cannot be verified; reconcile it before retrying",
                leaf.branch,
                path.display()
            );
        }
    }
    let remaining_worktree = candidates
        .iter()
        .filter_map(|(_, path)| path.as_deref())
        .find(|path| path.is_dir())
        .map(Path::to_path_buf);
    if observation.local_head.is_some()
        || observation.remote_head.is_some()
        || remaining_worktree.is_some()
        || identity.is_some()
    {
        let render = |path: Option<&Path>| {
            path.map_or_else(|| "absent".to_owned(), |path| path.display().to_string())
        };
        anyhow::bail!(
            "refusing to remove publication metadata for {}: leaf resources are still present (local={}, remote={}, worktree={}, identity={}); reconcile them before retrying",
            leaf.branch,
            observation.local_head.as_deref().unwrap_or("absent"),
            observation.remote_head.as_deref().unwrap_or("absent"),
            render(remaining_worktree.as_deref()),
            render(identity.as_deref()),
        );
    }
    Ok(())
}

/// Parse the prerequisite commit ids from a bundle's text header. The header
/// ends at the first blank line; prerequisite lines start with `-`.
fn bundle_header_prerequisites(path: &Path) -> Result<Vec<String>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read preservation bundle {}", path.display()))?;
    let mut prerequisites = Vec::new();
    let mut remaining = bytes.as_slice();
    while let Some(position) = remaining.iter().position(|byte| *byte == b'\n') {
        let line = &remaining[..position];
        remaining = &remaining[position + 1..];
        if line.is_empty() {
            break;
        }
        if line.first() != Some(&b'-') {
            continue;
        }
        let token = line[1..]
            .split(|byte| *byte == b' ')
            .next()
            .unwrap_or(&line[1..]);
        let token = std::str::from_utf8(token)
            .with_context(|| format!("invalid prerequisite in {}", path.display()))?;
        if !token.is_empty() {
            prerequisites.push(token.to_owned());
        }
    }
    Ok(prerequisites)
}

fn bundle_advertised_refs(project_dir: &Path, path: &Path) -> Result<Vec<(String, String)>> {
    let heads = std::process::Command::new("git")
        .args(["bundle", "list-heads", path.to_string_lossy().as_ref()])
        .current_dir(project_dir)
        .output()
        .with_context(|| format!("failed to list heads for {}", path.display()))?;
    if !heads.status.success() {
        anyhow::bail!(
            "failed to list heads for preservation bundle {}: {}",
            path.display(),
            String::from_utf8_lossy(&heads.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&heads.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let sha = parts.next()?.to_owned();
            let reference = parts.next()?.to_owned();
            Some((sha, reference))
        })
        .collect())
}

fn isolated_has_commit(repository: &Path, commit: &str) -> bool {
    std::process::Command::new("git")
        .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .current_dir(repository)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn seed_isolated_prerequisite(
    project_dir: &Path,
    isolated: &Path,
    prerequisite: &str,
    index: usize,
) -> Result<()> {
    let temp_ref = format!(
        "refs/exomonad/recreate-verify/{}/{}",
        std::process::id(),
        index
    );
    run_git(
        project_dir,
        &["update-ref", &temp_ref, prerequisite],
        "stage bundle prerequisite",
    )?;
    let project = project_dir.to_string_lossy();
    let fetched = run_git(
        isolated,
        &[
            "fetch",
            "--no-tags",
            "--recurse-submodules=no",
            project.as_ref(),
            &temp_ref,
        ],
        "fetch bundle prerequisite into isolated repository",
    );
    let _ = run_git(
        project_dir,
        &["update-ref", "-d", &temp_ref],
        "clear bundle prerequisite",
    );
    fetched
}

/// Prove the bundle restores the exact recorded head into an isolated object
/// database seeded with only the bundle's validated prerequisites. Header
/// checks (`verify`, `list-heads`) are not sufficient: a bundle can advertise
/// head A while its pack holds an unrelated head B, and importing into the
/// source repository hides that because A is already present there.
fn verify_preservation_bundle(project_dir: &Path, path: &Path, expected_head: &str) -> Result<()> {
    let verify = std::process::Command::new("git")
        .args(["bundle", "verify", path.to_string_lossy().as_ref()])
        .current_dir(project_dir)
        .output()
        .with_context(|| format!("failed to verify preservation bundle {}", path.display()))?;
    if !verify.status.success() {
        anyhow::bail!(
            "preservation bundle {} did not verify: {}",
            path.display(),
            String::from_utf8_lossy(&verify.stderr).trim()
        );
    }
    let advertised = bundle_advertised_refs(project_dir, path)?;
    if !advertised.iter().any(|(sha, _)| sha == expected_head) {
        anyhow::bail!(
            "preservation bundle {} does not advertise recorded head {}",
            path.display(),
            expected_head
        );
    }
    let prerequisites = bundle_header_prerequisites(path)?;
    let isolated = tempfile::Builder::new()
        .prefix("exomonad-bundle-verify-")
        .tempdir()
        .context("failed to create isolated bundle verification repository")?;
    let isolated_repo = isolated.path();
    run_git(
        isolated_repo,
        &["init", "--bare", "-q"],
        "initialize isolated bundle repository",
    )?;
    for (index, prerequisite) in prerequisites.iter().enumerate() {
        seed_isolated_prerequisite(project_dir, isolated_repo, prerequisite, index)?;
    }
    // The head must come from the bundle pack, never from a prerequisite.
    if isolated_has_commit(isolated_repo, expected_head) {
        anyhow::bail!(
            "preservation bundle {} only carries recorded head {} through its prerequisites, not its pack",
            path.display(),
            expected_head
        );
    }
    let bundle = path.to_string_lossy();
    for (_, reference) in &advertised {
        run_git(
            isolated_repo,
            &[
                "fetch",
                "--no-tags",
                "--recurse-submodules=no",
                bundle.as_ref(),
                reference,
            ],
            "restore preservation bundle into isolated repository",
        )
        .with_context(|| {
            format!(
                "preservation bundle {} could not be restored",
                path.display()
            )
        })?;
    }
    if !isolated_has_commit(isolated_repo, expected_head) {
        anyhow::bail!(
            "preservation bundle {} did not restore recorded head {}",
            path.display(),
            expected_head
        );
    }
    Ok(())
}

fn run_git(project_dir: &Path, args: &[&str], context: &str) -> Result<()> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(project_dir)
        .output()
        .with_context(|| format!("failed to {context}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "{context}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Preserve unmerged commits in a verified bundle before any ref is deleted.
/// The bundle is idempotent: an interrupted disposal that already produced it
/// is verified and reused rather than recreated. A temporary ref is used
/// because `git bundle` only accepts refs, not raw object ids; it is removed
/// after the bundle verifies so no durable branch or ref is left behind.
fn preserve_leaf_unmerged_commits(
    project_dir: &Path,
    remote_name: &str,
    base_branch: &str,
    branch: &str,
    head_sha: &str,
) -> Result<Option<PathBuf>> {
    let path = leaf_preservation_path(project_dir, branch, head_sha);
    if path.exists() {
        // Fail closed: a bundle that does not verify against the exact recorded
        // head must never be trusted to authorize deleting the last refs.
        verify_preservation_bundle(project_dir, &path, head_sha)?;
        return Ok(Some(path));
    }
    let temp_ref = format!(
        "refs/exomonad/recreate-preserve/{}",
        branch.replace('/', "_")
    );
    // Stage the exact head object when it is already present locally (including
    // dangling objects from a deleted branch); otherwise fetch the remote ref
    // into the temporary preservation ref for remote-only residue.
    let staged = run_git(
        project_dir,
        &["update-ref", &temp_ref, head_sha],
        "stage leaf commits for preservation",
    )
    .is_ok();
    if !staged {
        let refspec = format!("+refs/heads/{branch}:{temp_ref}");
        run_git(
            project_dir,
            &[
                "fetch",
                "--no-tags",
                "--recurse-submodules=no",
                remote_name,
                &refspec,
            ],
            "fetch remote leaf commits for preservation",
        )?;
    }
    let outcome = (|| -> Result<Option<PathBuf>> {
        if leaf_unique_commits(project_dir, base_branch, &temp_ref)? == 0 {
            return Ok(None);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let exclusion = format!("^{base_branch}");
        run_git(
            project_dir,
            &[
                "bundle",
                "create",
                path.to_string_lossy().as_ref(),
                &temp_ref,
                &exclusion,
            ],
            "create leaf preservation bundle",
        )?;
        verify_preservation_bundle(project_dir, &path, head_sha)?;
        Ok(Some(path.clone()))
    })();
    let _ = run_git(
        project_dir,
        &["update-ref", "-d", &temp_ref],
        "clear temporary preservation ref",
    );
    outcome
}

const RECREATE_RECEIPT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecreateCleanupReceipt {
    schema_version: u32,
    #[serde(default)]
    entries: Vec<RecreateCleanupReceiptEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecreateCleanupReceiptEntry {
    branch: String,
    pr_number: u64,
    head_sha: String,
    remote_name: String,
    /// True once the unmerged-commit preservation decision has been recorded
    /// for this exact identity. Prevents a retry from re-trusting a stale
    /// "no bundle needed" conclusion without re-deriving it from current state.
    #[serde(default)]
    preservation_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preserved_bundle: Option<String>,
    /// Ordered log of completed disposal steps, so a resumed disposal can prove
    /// the exact sequence (remote ref before local branch) it executed.
    #[serde(default)]
    actions: Vec<String>,
    remote_deleted: bool,
    worktree_removed: bool,
    local_branch_deleted: bool,
    identity_removed: bool,
    completed_at_millis: u64,
    /// The ExoMonad Codex hook trust this disposal claimed before it removed the
    /// leaf's worktree.
    ///
    /// The generated `.codex/config.toml` that proves ownership lives inside that
    /// worktree, so the claim is recorded first and kept here: a release that
    /// fails, or a disposal interrupted before it ran, is retried from this
    /// evidence instead of leaving hook trust behind for a branch that no longer
    /// exists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_codex_trust: Vec<CapturedCodexTrust>,
}

impl RecreateCleanupReceiptEntry {
    fn matches_identity(
        &self,
        branch: &str,
        head_sha: &str,
        pr_number: u64,
        remote_name: &str,
    ) -> bool {
        self.branch == branch
            && self.head_sha == head_sha
            && self.pr_number == pr_number
            && self.remote_name == remote_name
    }

    fn for_leaf(leaf: &LeafBranchCleanup) -> Self {
        Self {
            branch: leaf.branch.clone(),
            pr_number: leaf.pr_number,
            head_sha: leaf.head_sha.clone(),
            remote_name: leaf.remote_name.clone(),
            preservation_checked: false,
            preserved_bundle: None,
            actions: Vec::new(),
            remote_deleted: false,
            worktree_removed: false,
            local_branch_deleted: false,
            identity_removed: false,
            completed_at_millis: 0,
            pending_codex_trust: Vec::new(),
        }
    }
}

fn recreate_receipts_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo").join("recreate-receipts.json")
}

async fn read_recreate_receipts(project_dir: &Path) -> Result<Vec<RecreateCleanupReceiptEntry>> {
    let path = recreate_receipts_path(project_dir);
    let contents = match tokio::fs::read_to_string(&path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    let receipt = serde_json::from_str::<RecreateCleanupReceipt>(&contents)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    if receipt.schema_version > RECREATE_RECEIPT_SCHEMA_VERSION {
        anyhow::bail!(
            "{} uses unsupported recreate receipt schema version {}",
            path.display(),
            receipt.schema_version
        );
    }
    Ok(receipt.entries)
}

async fn write_recreate_receipts(
    project_dir: &Path,
    entries: &[RecreateCleanupReceiptEntry],
) -> Result<()> {
    let path = recreate_receipts_path(project_dir);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let document = RecreateCleanupReceipt {
        schema_version: RECREATE_RECEIPT_SCHEMA_VERSION,
        entries: entries.to_vec(),
    };
    let serialized =
        serde_json::to_vec_pretty(&document).context("failed to serialize recreate receipts")?;
    let temp = path.with_extension("json.tmp");
    tokio::fs::write(&temp, &serialized)
        .await
        .with_context(|| format!("failed to write {}", temp.display()))?;
    tokio::fs::rename(&temp, &path)
        .await
        .with_context(|| format!("failed to publish {}", path.display()))?;
    Ok(())
}

async fn record_recreate_receipt(
    project_dir: &Path,
    entry: RecreateCleanupReceiptEntry,
) -> Result<()> {
    let mut entries = read_recreate_receipts(project_dir).await?;
    match entries.iter_mut().find(|existing| {
        existing.matches_identity(
            &entry.branch,
            &entry.head_sha,
            entry.pr_number,
            entry.remote_name.as_str(),
        )
    }) {
        Some(existing) => *existing = entry,
        None => entries.push(entry),
    }
    write_recreate_receipts(project_dir, &entries).await
}

/// Every directory that could hold one disposed agent's generated Codex config.
///
/// A leaf and a reviewer run in their worktree; a worker and a companion run in
/// `.exo/agents/<name>`. Both are offered to the capture so no shape is missed.
fn codex_trust_dirs(worktree: Option<&Path>, agent_dir: Option<&Path>) -> Vec<PathBuf> {
    [worktree, agent_dir]
        .into_iter()
        .flatten()
        .map(Path::to_path_buf)
        .collect()
}

/// Claims the ExoMonad Codex hook trust for the directories about to be removed.
///
/// Must run before the first removal: the generated `.codex/config.toml` that
/// proves which `[hooks.state]` keys belong to ExoMonad lives inside one of them.
fn claim_codex_trust(dirs: &[PathBuf], context: &str) -> Result<Vec<CapturedCodexTrust>> {
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    let refs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    codex_lifecycle::capture_codex_trust_for_disposal(&refs).with_context(|| {
        format!(
            "failed to claim the ExoMonad Codex trust for {context}; the Codex user config is \
             left untouched"
        )
    })
}

/// Releases a claim taken by [`claim_codex_trust`] after a permanent disposal.
///
/// Fails the disposal when a claim cannot be released: the resources are gone, so
/// reporting plain success would hide hook trust that outlived its owner.
fn release_claimed_codex_trust(context: &str, claimed: &[CapturedCodexTrust]) -> Result<()> {
    let batch = codex_lifecycle::release_captured_codex_trusts(claimed);
    for release in &batch.released {
        info!(context, config = %release.hook_trust, "Released ExoMonad Codex trust for a permanently disposed agent");
    }
    if !batch.is_complete() {
        anyhow::bail!(
            "{context} was permanently disposed but its ExoMonad Codex trust could not be \
             released: {}",
            batch.failures.join("; ")
        );
    }
    Ok(())
}

/// Releases the Codex trust a leaf disposal claimed, then clears the claim.
///
/// The claim stays in the receipt until the release succeeds, so an interrupted
/// or failed disposal retries the release from that evidence on the next run
/// instead of losing it with the worktree.
async fn release_recreate_codex_trust(
    project_dir: &Path,
    receipt: &mut RecreateCleanupReceiptEntry,
) -> Result<()> {
    if receipt.pending_codex_trust.is_empty() {
        return Ok(());
    }
    let claimed = receipt.pending_codex_trust.clone();
    if let Err(error) = release_claimed_codex_trust(&receipt.branch, &claimed) {
        push_recreate_action(receipt, "codex_trust_release_failed");
        receipt.completed_at_millis = current_time_millis() as u64;
        record_recreate_receipt(project_dir, receipt.clone())
            .await
            .context("failed to persist the pending Codex trust claim for a retry")?;
        return Err(error).with_context(|| {
            format!(
                "the claim is recorded in {} and the next recreate run will retry it",
                recreate_receipts_path(project_dir).display()
            )
        });
    }
    receipt.pending_codex_trust.clear();
    push_recreate_action(receipt, "release_codex_trust");
    receipt.completed_at_millis = current_time_millis() as u64;
    record_recreate_receipt(project_dir, receipt.clone()).await
}

/// Appends a disposal step to the ordered action log at most once.
fn push_recreate_action(receipt: &mut RecreateCleanupReceiptEntry, action: &str) {
    if !receipt.actions.iter().any(|recorded| recorded == action) {
        receipt.actions.push(action.to_owned());
    }
}

fn verify_pr_association(
    pr: &exomonad_core::services::forgejo::ForgejoPullRequest,
    publication: &PublishedHead,
) -> Result<()> {
    if pr.head_ref.as_str() != publication.head_branch {
        anyhow::bail!(
            "Forgejo PR #{} head branch '{}' does not match publication '{}'",
            publication.pr_number,
            pr.head_ref.as_str(),
            publication.head_branch
        );
    }
    if pr.base_ref.as_str() != publication.base_branch {
        anyhow::bail!(
            "Forgejo PR #{} base branch '{}' does not match publication '{}'",
            publication.pr_number,
            pr.base_ref.as_str(),
            publication.base_branch
        );
    }
    if pr.head_sha.as_deref() != Some(publication.head_sha.as_str()) {
        anyhow::bail!(
            "Forgejo PR #{} head '{}' does not match publication '{}'",
            publication.pr_number,
            pr.head_sha.as_deref().unwrap_or("absent"),
            publication.head_sha
        );
    }
    Ok(())
}

fn project_remote_is_forgejo(project_dir: &Path) -> bool {
    let remote = recreate_remote_name(project_dir);
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", &remote])
        .current_dir(project_dir)
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let url = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            exomonad_core::services::repo::parse_github_url(&url).is_ok()
        }
        _ => false,
    }
}

fn recreate_forgejo_client(
    project_dir: &Path,
    config: &Config,
) -> Result<Option<Arc<ForgejoClient>>> {
    match (
        config.forgejo_url.as_deref(),
        config.forgejo_token.as_deref(),
    ) {
        (Some(url), Some(token)) => Ok(Some(
            ForgejoClient::new(url, token).context("failed to create Forgejo client")?,
        )),
        // The `fj` CLI can only reach a Forgejo-backed remote. When the
        // configured remote is a local path (as in the local-git tests), no
        // Forgejo client is available and ownership falls back to the durable
        // identity plus exact-ref checks.
        (None, None)
            if ForgejoClient::fj_binary_in_path() && project_remote_is_forgejo(project_dir) =>
        {
            Ok(Some(ForgejoClient::new_fj(project_dir.to_path_buf())))
        }
        (None, None) => Ok(None),
        _ => anyhow::bail!(
            "both forgejo_url and forgejo_token are required to close PRs during --recreate"
        ),
    }
}

async fn build_recreate_plan(
    project_dir: &Path,
    config: &Config,
    force: bool,
) -> Result<RecreatePlan> {
    build_recreate_plan_with_probe(project_dir, config, force, &LivenessProbe::system()).await
}

async fn build_recreate_plan_with_probe(
    project_dir: &Path,
    config: &Config,
    force: bool,
    probe: &LivenessProbe,
) -> Result<RecreatePlan> {
    let worktrees = recreate_worktree_paths(project_dir)?;
    let dirty_worktrees = worktrees
        .iter()
        .filter(|path| worktree_is_dirty(path))
        .cloned()
        .collect::<Vec<_>>();
    let registry = read_published_heads(project_dir).await?;
    let client = (!registry.is_empty())
        .then(|| recreate_forgejo_client(project_dir, config))
        .transpose()?
        .flatten();
    let repo = if client.is_some() {
        Some(get_repo_info(project_dir).await?)
    } else {
        None
    };

    let mut prs_to_close = Vec::new();
    let mut prs_to_remove = Vec::new();
    let mut protected = Vec::new();
    for publication in &registry {
        // A completed fresh-plan cleanup retires the exact publication by
        // journal. Recreate must not close, protect, or remove that record
        // again; the branch and its backup ref already account for it. A
        // PRESERVE-REMOTE retirement is honored only while the retained remote
        // head equals the operation's recorded head; a DELETE-REMOTE
        // retirement requires the remote ref to be proven absent.
        if fresh_cleanup::cleanup_retirement_honored(project_dir, &publication.head_branch)?
            .is_some()
        {
            continue;
        }
        let number = publication.pr_number;
        prs_to_remove.push(number);
        let Some(client) = client.as_ref() else {
            prs_to_close.push(number);
            protected.push(ProtectedPr {
                number,
                reason: "Forgejo client unavailable; PR safety cannot be verified".to_owned(),
            });
            continue;
        };
        let repo = repo
            .as_ref()
            .context("repository identity is required for PR cleanup")?;
        let pr = client
            .get_pull_request(
                &repo.owner,
                &repo.repo,
                exomonad_core::domain::PRNumber::new(number),
            )
            .await?;
        if pr.merged || pr.state != "open" {
            continue;
        }
        let reviews = client
            .list_pull_request_reviews(
                &repo.owner,
                &repo.repo,
                exomonad_core::domain::PRNumber::new(number),
            )
            .await?;
        let approved = reviews.iter().any(|review| {
            review.state.eq_ignore_ascii_case("approved")
                && review
                    .commit_id
                    .as_deref()
                    .is_none_or(|commit| Some(commit) == pr.head_sha.as_deref())
        });
        let statuses = if let Some(head_sha) = pr.head_sha.as_deref() {
            client
                .list_commit_statuses(&repo.owner, &repo.repo, head_sha)
                .await?
        } else {
            Vec::new()
        };
        let ci_green = !statuses.is_empty()
            && statuses.iter().all(|status| {
                matches!(
                    status.status,
                    exomonad_core::domain::CIStatus::Success
                        | exomonad_core::domain::CIStatus::Neutral
                )
            });
        if approved && ci_green {
            protected.push(ProtectedPr {
                number,
                reason: "approved and CI-green".to_owned(),
            });
        }
        prs_to_close.push(number);
    }
    prs_to_close.sort_unstable();
    prs_to_close.dedup();
    prs_to_remove.sort_unstable();
    prs_to_remove.dedup();
    protected.sort_by_key(|item| item.number);
    // Authorize every publication the plan disposes of, including merged or
    // already-closed PRs whose records are removed without a close call.
    let authorized_publications = if force {
        prs_to_remove.clone()
    } else {
        let protected_numbers = protected.iter().map(|item| item.number).collect::<Vec<_>>();
        prs_to_remove
            .iter()
            .copied()
            .filter(|number| !protected_numbers.contains(number))
            .collect::<Vec<_>>()
    };
    let (ordered_branches, covered_branches) = if project_dir.join(".git").exists() {
        let specs = ordered_branch_specs(project_dir)?;
        let covered = specs
            .iter()
            .map(|spec| spec.branch.clone())
            .collect::<HashSet<_>>();
        let mut branches = Vec::new();
        for spec in specs {
            if let Some(branch) = inspect_ordered_branch(
                project_dir,
                spec,
                &registry,
                &protected,
                &authorized_publications,
                probe,
            )
            .await?
            {
                branches.push(branch);
            }
        }
        (branches, covered)
    } else {
        (Vec::new(), HashSet::new())
    };
    // Issue-owned leaf branches are enumerated from the publication registry,
    // never inferred from a branch name alone.
    let leaf_branches = if project_dir.join(".git").exists() {
        leaf_branch_cleanups(
            project_dir,
            &registry,
            &protected,
            &covered_branches,
            client.as_deref().zip(repo.as_ref()),
        )
        .await?
    } else {
        Vec::new()
    };
    Ok(RecreatePlan {
        worktrees,
        ordered_branches,
        leaf_branches,
        prs_to_close,
        prs_to_remove,
        protected,
        dirty_worktrees,
    })
}

async fn prepare_recreate(
    project_dir: &Path,
    config: &Config,
    confirm: bool,
    force: bool,
    dry_run: bool,
    allow_pending_gate: bool,
) -> Result<Option<RecreatePlan>> {
    ensure_recreate_allowed(project_dir, allow_pending_gate)?;
    let plan = build_recreate_plan(project_dir, config, force).await?;
    println!("{}", plan.render());
    if dry_run {
        return Ok(None);
    }
    let gates = plan
        .ordered_branches
        .iter()
        .filter_map(|branch| {
            branch
                .gate()
                .map(|gate| (branch.spec.branch.as_str(), gate))
        })
        .chain(
            plan.leaf_branches
                .iter()
                .filter_map(|branch| branch.gate().map(|gate| (branch.branch.as_str(), gate))),
        )
        .collect::<Vec<_>>();
    if !gates.is_empty() {
        // Evidence-only: a destructive attempt records what was collected for
        // a no-process-identity invocation even though it must refuse. It
        // never turns the unknown invocation into a dead one.
        if !dry_run {
            record_legacy_invocation_evidence(project_dir, &plan, "gated")?;
        }
        let mut message = String::from("refusing --recreate: branch cleanup is gated:");
        for (branch, gate) in gates {
            message.push_str(&format!("\n  {branch}: {gate}"));
        }
        anyhow::bail!(message);
    }
    if !confirm {
        anyhow::bail!(
            "refusing destructive --recreate without --confirm-recreate; use --recreate-dry-run to inspect the plan"
        );
    }
    if !plan.protected.is_empty() && !force {
        anyhow::bail!(
            "refusing --recreate because protected PRs are present; pass --force-recreate together with --confirm-recreate to override"
        );
    }
    record_legacy_invocation_evidence(project_dir, &plan, "destructive")?;
    record_stale_invocation_recoveries(project_dir, &plan).await?;
    Ok(Some(plan))
}

/// Publish the collected evidence for every legacy invocation with no process
/// identity. Evidence is written for both decisions: a structural lock proof
/// (`stale`) and a still-gated unknown. It does not reclassify anything.
fn record_legacy_invocation_evidence(
    project_dir: &Path,
    plan: &RecreatePlan,
    phase: &str,
) -> Result<()> {
    for branch in &plan.ordered_branches {
        let Some(evidence) = branch.observation.legacy_invocation_evidence.as_ref() else {
            continue;
        };
        append_legacy_invocation_evidence(
            project_dir,
            &branch.spec.agent_name,
            evidence,
            &format!(
                "exomonad init --recreate ({phase}, pid {})",
                std::process::id()
            ),
        )
        .with_context(|| {
            format!(
                "could not record the collected legacy invocation evidence for {}",
                branch.spec.branch
            )
        })?;
    }
    Ok(())
}

/// Append the audited recovery for every invocation the plan proved stale.
///
/// This runs only on the destructive path, after every other gate has passed,
/// so a refused or dry-run plan never fabricates a recovery. `init` already
/// holds `.exo/tl-loop/init-reconcile.lock` here, and each append is itself
/// idempotent, so concurrent recreate/restart attempts cannot record twice.
async fn record_stale_invocation_recoveries(project_dir: &Path, plan: &RecreatePlan) -> Result<()> {
    for branch in &plan.ordered_branches {
        let Some(evidence) = branch.observation.stale_invocation.as_ref() else {
            continue;
        };
        append_stale_invocation_recovery(project_dir, evidence)
            .await
            .with_context(|| {
                format!(
                    "refusing --recreate: could not record the stale invocation recovery for {} ({})",
                    branch.spec.branch, evidence.invocation_id
                )
            })?;
    }
    Ok(())
}

async fn destroy_recreate_resources(
    project_dir: &Path,
    config: &Config,
    plan: &RecreatePlan,
    force: bool,
) -> Result<()> {
    let _plan_lock = acquire_plan_transition_lock_async(project_dir).await?;
    let git_wt = Arc::new(GitWorktreeService::new(project_dir.to_path_buf()));
    let ordered_worktrees = plan
        .ordered_branches
        .iter()
        .map(|branch| branch.spec.worktree.clone())
        .collect::<HashSet<_>>();
    // Leaf worktrees are disposed by the leaf loop below, which removes the
    // worktree, local branch, and durable identity in a leased, receipted
    // order. Excluding them from the generic worktree sweep prevents a
    // worktree that became dirty after planning from being force-removed
    // before its own revalidation can refuse.
    let leaf_worktrees = plan
        .leaf_branches
        .iter()
        .filter_map(|branch| branch.worktree.clone())
        .collect::<Vec<_>>();
    // Directory names of issue-owned leaves. A leaf directory whose git
    // worktree registration is missing is still excluded from the generic
    // sweep, so its dirty state is checked by the leaf disposal instead.
    let leaf_slugs = plan
        .leaf_branches
        .iter()
        .filter_map(|branch| branch.agent.clone())
        .collect::<HashSet<_>>();
    let publications = read_published_heads(project_dir).await?;
    let publication_by_pr = publications
        .iter()
        .map(|publication| (publication.pr_number, publication))
        .collect::<HashMap<_, _>>();
    let publication_by_branch = publications
        .iter()
        .filter(|publication| !publication.head_branch.trim().is_empty())
        .map(|publication| {
            (
                (
                    publication.head_branch.as_str(),
                    publication.head_sha.as_str(),
                ),
                publication,
            )
        })
        .collect::<HashMap<_, _>>();
    let protected_numbers = plan
        .protected
        .iter()
        .map(|item| item.number)
        .collect::<Vec<_>>();
    // Publications slated for record removal are authorized for branch
    // cleanup: merged or closed PRs have nothing left to close, while open PRs
    // are closed below before any local ownership is removed.
    let authorized_publications = if force {
        plan.prs_to_remove.clone()
    } else {
        plan.prs_to_remove
            .iter()
            .copied()
            .filter(|number| !protected_numbers.contains(number))
            .collect::<Vec<_>>()
    };
    let client = recreate_forgejo_client(project_dir, config)?;
    // Live Forgejo verification is required whenever a client is available; a
    // repository-resolution failure must stop cleanup rather than silently
    // disabling ownership checks.
    let repo = match client.as_ref() {
        Some(_) => Some(
            get_repo_info(project_dir)
                .await
                .context("cannot resolve the Forgejo repository for ownership verification")?,
        ),
        None => None,
    };
    // Phase one revalidates every ordered branch without mutating anything, so
    // a gate discovered late can never follow already-removed resources.
    let mut validated: Vec<OrderedBranchCleanup> = Vec::new();
    for branch in &plan.ordered_branches {
        if let Some(gate) = branch.gate() {
            anyhow::bail!(
                "ordered branch cleanup gate for {}: {}",
                branch.spec.branch,
                gate
            );
        }
        let Some(current) = inspect_ordered_branch(
            project_dir,
            branch.spec.clone(),
            &publications,
            &plan.protected,
            &authorized_publications,
            &LivenessProbe::system(),
        )
        .await?
        else {
            continue;
        };
        if let Some(gate) = current.gate() {
            anyhow::bail!(
                "ordered branch cleanup gate for {}: {}",
                current.spec.branch,
                gate
            );
        }
        validated.push(current);
    }
    // Leaf branches are revalidated before any destructive step: durable
    // identity, live Forgejo PR association, and the exact local and remote
    // refs must still match the recorded publication. This runs before the
    // generic worktree sweep and before PR closure so a late gate can never
    // follow a removed resource.
    let mut validated_leaves: Vec<&LeafBranchCleanup> = Vec::new();
    for branch in &plan.leaf_branches {
        if let Some(gate) = branch.gate() {
            anyhow::bail!("leaf branch cleanup gate for {}: {gate}", branch.branch);
        }
        let observation = observe_leaf_branch(project_dir, branch)?;
        ensure_leaf_unchanged(branch, &observation)?;
        // Ownership evidence is only required while a ref or worktree remains.
        // Once an interrupted disposal has removed every ref, the remaining
        // identity/record cleanup is proven by the plan and its receipts.
        let refs_present = observation.local_head.is_some()
            || observation.remote_head.is_some()
            || observation.worktree.is_some();
        if refs_present {
            let publication = publication_by_branch
                .get(&(branch.branch.as_str(), branch.head_sha.as_str()))
                .with_context(|| {
                    format!(
                        "cannot dispose leaf branch {}: no publication record to verify ownership",
                        branch.branch
                    )
                })?;
            if let Some(reason) = leaf_identity_mismatch(
                project_dir,
                publication,
                &branch.branch,
                durable_leaf_slice_state(project_dir, publication),
            ) {
                anyhow::bail!(
                    "leaf branch cleanup gate for {}: {}",
                    branch.branch,
                    reason.message
                );
            }
            if let Some((client, repo)) = client.as_deref().zip(repo.as_ref()) {
                if let Some(reason) =
                    leaf_forgejo_mismatch(client, repo, publication, &branch.branch).await?
                {
                    anyhow::bail!(
                        "leaf branch cleanup gate for {}: {}",
                        branch.branch,
                        reason.message
                    );
                }
            }
        }
        validated_leaves.push(branch);
    }
    // Close published PRs before removing local ownership. Each closure
    // re-verifies that the live Forgejo PR still matches the recorded
    // publication, so a stale record can never close an unrelated PR. If
    // closure fails, the branch and identity remain so the disposal can be
    // retried safely.
    if !plan.prs_to_close.is_empty() {
        let client = client
            .as_ref()
            .context("cannot close published PRs: no Forgejo client is configured")?;
        let repo = repo
            .as_ref()
            .context("repository identity is required for PR cleanup")?;
        for number in &plan.prs_to_close {
            // A missing record means a prior disposal already removed it, so
            // there is nothing left to close; never close without the record
            // that proves ownership.
            let Some(publication) = publication_by_pr.get(number) else {
                warn!(
                    pr_number = number,
                    "skipping PR closure: publication record is absent"
                );
                continue;
            };
            let pr = client
                .get_pull_request(
                    &repo.owner,
                    &repo.repo,
                    exomonad_core::domain::PRNumber::new(*number),
                )
                .await?;
            verify_pr_association(&pr, publication)?;
            if pr.merged || pr.state != "open" {
                continue;
            }
            client
                .close_pull_request(
                    &repo.owner,
                    &repo.repo,
                    exomonad_core::domain::PRNumber::new(*number),
                )
                .await
                .with_context(|| format!("failed to close PR #{number}"))?;
        }
    }
    // Dispose issue-owned leaf branches enumerated in the plan. This runs
    // before the ordered and generic sweeps: a leaf's base branch is itself
    // owned by this run -- a child sub-TL's branch -- so every `base..head`
    // check, the bundle derivation and the identity-only reachability proof
    // alike, has to run while that base still exists. Deleting the parent
    // first made a leaf with no commits beyond its base unverifiable.
    // Every leaf is
    // re-observed immediately before each destructive step, then steps run in a
    // fixed, recoverable order: preserve unmerged commits in a verified bundle,
    // delete the exact remote ref with a SHA lease, remove the worktree, delete
    // the local branch, and remove the durable identity. A durable receipt is
    // persisted after each step so an interrupted disposal can resume
    // idempotently without losing evidence.
    let existing_receipts = read_recreate_receipts(project_dir).await?;
    for branch in &validated_leaves {
        let mut receipt = match existing_receipts.iter().find(|entry| {
            entry.matches_identity(
                &branch.branch,
                &branch.head_sha,
                branch.pr_number,
                &branch.remote_name,
            )
        }) {
            Some(entry) => entry.clone(),
            None => {
                // A receipt for the same branch under a different PR, head, or
                // remote belongs to another publication. Never borrow its
                // completed steps: stop with recoverable evidence instead.
                if let Some(conflict) = existing_receipts
                    .iter()
                    .find(|entry| entry.branch == branch.branch)
                {
                    anyhow::bail!(
                        "conflicting recreate receipt for branch {}: recorded pr=#{} head={} remote={} does not match current pr=#{} head={} remote={}",
                        branch.branch,
                        conflict.pr_number,
                        conflict.head_sha,
                        conflict.remote_name,
                        branch.pr_number,
                        branch.head_sha,
                        branch.remote_name,
                    );
                }
                RecreateCleanupReceiptEntry::for_leaf(branch)
            }
        };
        // Preservation is reconciled against current state, never trusted from
        // the receipt alone. While a ref still exists it is re-derived and a
        // bundle is (re)created and verified against the exact recorded head.
        // Once every ref is gone, any receipted bundle is re-verified from
        // disk. A missing or mismatched bundle fails closed before any ref is
        // deleted.
        let preservation = observe_leaf_branch(project_dir, branch)?;
        ensure_leaf_unchanged(branch, &preservation)?;
        let refs_present = preservation.local_head.is_some() || preservation.remote_head.is_some();
        if refs_present {
            match preserve_leaf_unmerged_commits(
                project_dir,
                &branch.remote_name,
                &branch.base_branch,
                &branch.branch,
                &branch.head_sha,
            )? {
                Some(path) => {
                    let display = path.display().to_string();
                    if receipt.preserved_bundle.as_deref() != Some(display.as_str()) {
                        receipt.actions.push("preserve_unmerged_commits".to_owned());
                    }
                    receipt.preserved_bundle = Some(display);
                }
                None => receipt.preserved_bundle = None,
            }
        } else if let Some(bundle) = receipt.preserved_bundle.clone() {
            let path = PathBuf::from(&bundle);
            if !path.exists() {
                anyhow::bail!(
                    "receipted preservation bundle {} for {} is missing; refusing to delete refs",
                    path.display(),
                    branch.branch
                );
            }
            verify_preservation_bundle(project_dir, &path, &branch.head_sha)?;
        } else if !head_reachable_from_retained_refs(
            project_dir,
            &branch.base_branch,
            &branch.head_sha,
        ) {
            // Identity-only residue with no verified bundle and no retained ref
            // containing the head. Removing the identity could orphan unmerged
            // commits, so stop with actionable recovery guidance.
            let expected_bundle =
                leaf_preservation_path(project_dir, &branch.branch, &branch.head_sha);
            anyhow::bail!(
                "identity-only residue for {} has no verified preservation and head {} is not reachable from retained branch {}; restore the branch ref or place a verified bundle at {} before retrying",
                branch.branch,
                branch.head_sha,
                branch.base_branch,
                expected_bundle.display()
            );
        }
        receipt.preservation_checked = true;
        receipt.completed_at_millis = current_time_millis() as u64;
        record_recreate_receipt(project_dir, receipt.clone()).await?;
        // Remote ref: always reconcile against the observed remote. A ref that
        // reappeared after a prior receipt is deleted again under a fresh SHA
        // lease; a changed head fails closed.
        {
            let observation = observe_leaf_branch(project_dir, branch)?;
            ensure_leaf_unchanged(branch, &observation)?;
            if let Some(sha) = observation.remote_head.as_deref() {
                delete_remote_branch_with_lease(
                    project_dir,
                    &branch.remote_name,
                    &branch.branch,
                    sha,
                )?;
                receipt.actions.push("delete_remote_branch".to_owned());
            } else if !receipt.remote_deleted {
                receipt
                    .actions
                    .push("remote_branch_already_absent".to_owned());
            }
            receipt.remote_deleted = true;
            receipt.completed_at_millis = current_time_millis() as u64;
            record_recreate_receipt(project_dir, receipt.clone()).await?;
        }
        // Codex trust: claimed before the worktree, which holds the generated
        // `.codex/config.toml` that proves ownership, is removed. The claim is
        // recorded in the receipt so an interrupted disposal can still release
        // it on the next run, when nothing is left to re-derive it from.
        {
            let observation = observe_leaf_branch(project_dir, branch)?;
            ensure_leaf_unchanged(branch, &observation)?;
            let agent_dir = branch
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|agent| !agent.is_empty())
                .map(|agent| project_dir.join(".exo/agents").join(agent));
            let claimed = claim_codex_trust(
                &codex_trust_dirs(observation.worktree.as_deref(), agent_dir.as_deref()),
                &branch.branch,
            )?;
            if !claimed.is_empty() {
                receipt.pending_codex_trust = claimed;
                push_recreate_action(&mut receipt, "capture_codex_trust");
                receipt.completed_at_millis = current_time_millis() as u64;
                record_recreate_receipt(project_dir, receipt.clone()).await?;
            }
        }
        // Worktree: always reconcile against the observed worktree so one that
        // reappeared after a receipt is removed again.
        {
            let observation = observe_leaf_branch(project_dir, branch)?;
            ensure_leaf_unchanged(branch, &observation)?;
            if let Some(path) = observation.worktree.clone() {
                let git_wt = git_wt.clone();
                tokio::task::spawn_blocking(move || git_wt.remove_workspace(&path))
                    .await
                    .context("leaf worktree disposal task failed")??;
                receipt.actions.push("remove_worktree".to_owned());
            }
            receipt.worktree_removed = true;
            receipt.completed_at_millis = current_time_millis() as u64;
            record_recreate_receipt(project_dir, receipt.clone()).await?;
        }
        // Local branch: always reconcile against the observed local ref.
        {
            let observation = observe_leaf_branch(project_dir, branch)?;
            ensure_leaf_unchanged(branch, &observation)?;
            if observation.local_head.is_some() {
                let branch_name = exomonad_core::domain::BranchName::try_from_str(&branch.branch)?;
                let git_wt = git_wt.clone();
                tokio::task::spawn_blocking(move || git_wt.delete_bookmark(&branch_name))
                    .await
                    .context("leaf branch disposal task failed")??;
                receipt.actions.push("delete_local_branch".to_owned());
            } else if !receipt.local_branch_deleted {
                receipt
                    .actions
                    .push("local_branch_already_absent".to_owned());
            }
            receipt.local_branch_deleted = true;
            receipt.completed_at_millis = current_time_millis() as u64;
            record_recreate_receipt(project_dir, receipt.clone()).await?;
        }
        // Durable identity: always run the final ref-absence and reachability
        // revalidation, then remove the directory only when it exists. The
        // check must never be skipped just because the directory is gone.
        {
            ensure_identity_removal_safe(project_dir, branch, &receipt)?;
            if let Some(agent_dir) = branch
                .agent
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(|agent| project_dir.join(".exo/agents").join(agent))
                .filter(|agent_dir| agent_dir.exists())
            {
                std::fs::remove_dir_all(&agent_dir)
                    .with_context(|| format!("failed to remove {}", agent_dir.display()))?;
                receipt.actions.push("remove_identity".to_owned());
            }
            receipt.identity_removed = true;
            receipt.completed_at_millis = current_time_millis() as u64;
            record_recreate_receipt(project_dir, receipt.clone()).await?;
        }
        // Codex trust: no ref, no worktree and no identity directory are left, so
        // this leaf is permanently destroyed and the hook trust its generated
        // config justified must go with it.
        release_recreate_codex_trust(project_dir, &mut receipt).await?;
    }
    // Phase two performs disposal only after revalidation and PR closure.
    for current in &validated {
        let agent_dir = project_dir
            .join(".exo/agents")
            .join(&current.spec.agent_name);
        // Claimed before the first removal and released after the last, so a
        // failed removal leaves both the owner and its Codex trust in place.
        let claimed_codex_trust = claim_codex_trust(
            &codex_trust_dirs(Some(&current.spec.worktree), Some(&agent_dir)),
            &current.spec.branch,
        )?;
        if current.observation.worktree_exists {
            let path = current.spec.worktree.clone();
            let git_wt = git_wt.clone();
            tokio::task::spawn_blocking(move || git_wt.remove_workspace(&path))
                .await
                .context("ordered worktree disposal task failed")??;
        }
        if git_branch_exists(project_dir, &current.spec.branch)? {
            let branch_name =
                exomonad_core::domain::BranchName::try_from_str(&current.spec.branch)?;
            let git_wt = git_wt.clone();
            tokio::task::spawn_blocking(move || git_wt.delete_bookmark(&branch_name))
                .await
                .context("ordered branch disposal task failed")??;
        }
        if agent_dir.exists() {
            std::fs::remove_dir_all(&agent_dir)
                .with_context(|| format!("failed to remove {}", agent_dir.display()))?;
        }
        release_claimed_codex_trust(&current.spec.branch, &claimed_codex_trust)?;
    }

    for path in &plan.worktrees {
        if ordered_worktrees.contains(path) {
            continue;
        }
        if leaf_worktrees.iter().any(|leaf| same_path(leaf, path)) {
            continue;
        }
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|slug| leaf_slugs.contains(slug))
        {
            continue;
        }
        if path
            .parent()
            .is_some_and(|parent| parent.ends_with(".exo/worktrees"))
        {
            if let Some(slug) = path.file_name().and_then(|name| name.to_str()) {
                let label = format!("worktree {slug}");
                let disposal = exomonad_core::services::agent_resources::dispose_agent_resources(
                    project_dir,
                    git_wt.clone(),
                    slug,
                )
                .await;
                if let Some(reason) = disposal.failure_reason() {
                    anyhow::bail!("recreating {label} did not complete: {reason}");
                }
            }
        } else {
            // A companion or non-`.exo/worktrees` tree: claim its Codex trust
            // before the worktree goes, release it once the tree is gone.
            let label = path.display().to_string();
            let claimed_codex_trust =
                claim_codex_trust(&codex_trust_dirs(Some(path), None), &label)?;
            let path_for_git = path.clone();
            let git_wt = git_wt.clone();
            tokio::task::spawn_blocking(move || git_wt.remove_workspace(&path_for_git))
                .await
                .context("worktree disposal task failed")??;
            if path.exists() {
                std::fs::remove_dir_all(path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
            }
            release_claimed_codex_trust(&label, &claimed_codex_trust)?;
        }
    }
    // Publication metadata is removed only once every leaf is provably gone:
    // no ref, no worktree directory, and no identity directory. A resource
    // that reappeared after a leaf's identity step must keep its record so a
    // retry can reconcile it.
    for branch in validated_leaves.iter().copied() {
        ensure_leaf_fully_disposed(project_dir, branch)?;
    }
    let numbers = plan.prs_to_remove.iter().copied().collect::<HashSet<_>>();
    remove_published_heads_for_prs(project_dir, &numbers).await?;
    Ok(())
}

#[cfg(test)]
const TL_LOOP_ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tl_loop.pyz"));
const TL_LOOP_PYPROJECT: &str = include_str!("../../../tl_loop/pyproject.toml");
const TL_LOOP_INTERPRETER_POLICY: &str = include_str!("../../../tl_loop/interpreter_policy.toml");
const TL_CONTROLLER_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const EXOMONAD_BUILD_GIT_COMMIT: &str = env!("EXOMONAD_BUILD_GIT_COMMIT");
const EXOMONAD_TL_LOOP_PLAN_COMPATIBILITY_VERSION: &str =
    env!("EXOMONAD_TL_LOOP_PLAN_COMPATIBILITY_VERSION");
const EXOMONAD_TL_LOOP_GIT_COMMIT: &str = env!("EXOMONAD_TL_LOOP_GIT_COMMIT");

fn watcher_dashboard_command(cwd: &Path) -> Result<String> {
    let watcher_log_dir = cwd.join(".exo/logs");
    let watcher_log_path = watcher_log_dir.join("watcher.log");
    std::fs::create_dir_all(&watcher_log_dir).with_context(|| {
        format!(
            "failed to create watcher log directory {}",
            watcher_log_dir.display()
        )
    })?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&watcher_log_path)
        .with_context(|| format!("failed to create {}", watcher_log_path.display()))?;
    Ok("exomonad watch".to_string())
}

fn redact_init_argv(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut redact_next = false;
    args.into_iter()
        .map(|arg| {
            if redact_next {
                redact_next = false;
                return "<redacted>".to_string();
            }
            let lower = arg.to_ascii_lowercase();
            let sensitive = ["token", "secret", "password", "api-key", "api_key"]
                .iter()
                .any(|needle| lower.contains(needle));
            if sensitive && !arg.contains('=') {
                redact_next = true;
            }
            if sensitive {
                match arg.split_once('=') {
                    Some((flag, _)) => format!("{flag}=<redacted>"),
                    None => arg,
                }
            } else {
                arg
            }
        })
        .collect()
}

fn append_init_invocation_log(
    cwd: &Path,
    config: &Config,
    argv: &[String],
    mode: SessionMode,
) -> Result<()> {
    let log_dir = cwd.join(".exo/logs");
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create init log directory {}", log_dir.display()))?;
    let payload = serde_json::json!({
        "timestamp_ms": current_time_millis(),
        "argv": argv,
        "session": config.tmux_session.as_str(),
        "session_mode": mode.as_str(),
        "resolved": {
            "root_agent_type": agent_type_str(config.root_agent_type),
            "root_agent_type_source": config.root_agent_type_source,
            "spawn_agent_type": agent_type_str(config.spawn_agent_type),
            "spawn_agent_type_source": config.spawn_agent_type_source,
            "reviewer_agent_type": agent_type_str(config.reviewer.agent_type),
            "reviewer_agent_type_source": config.reviewer_agent_type_source,
            "root_model": config.model.as_deref(),
            "root_model_source": config.model_source,
            "worker_model": config.worker_model.as_deref(),
            "worker_model_source": config.worker_model_source,
            "opencode_tl_model": config.opencode.tl_model.as_deref(),
            "opencode_worker_model": config.opencode.worker_model.as_deref(),
            "reviewer_model": config.reviewer.model.as_deref(),
            "reviewer_model_source": config.reviewer_model_source,
            "tl_effort": config.tl_effort_level,
            "worker_effort": config.worker_effort_level,
            "reviewer_effort": config.reviewer_effort_level,
            "role_route_config_fingerprint": config.routing_configuration_fingerprint(),
            "role_route_config_provenance": config.routing_configuration_provenance(),
        }
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("init.jsonl"))?;
    use std::io::Write as _;
    writeln!(file, "{}", serde_json::to_string(&payload)?)?;
    Ok(())
}

fn record_session_mode(cwd: &Path, mode: SessionMode) -> Result<()> {
    let path = cwd.join(".exo/tl-loop/session-mode.json");
    let parent = path
        .parent()
        .context("session mode record has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("tmp");
    let payload = serde_json::json!({
        "session_mode": mode.as_str(),
        "recorded_at_ms": current_time_millis(),
    });
    std::fs::write(&temporary, serde_json::to_string_pretty(&payload)?)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

#[cfg(test)]
fn ensure_start_allowed(project_dir: &Path) -> Result<()> {
    match read_startup_checkpoint(project_dir)? {
        StartupCheckpoint::Nonterminal { phase } => anyhow::bail!(
            "refusing --start: existing non-terminal TL run is at phase {phase}; use --continue to resume it or --recreate --confirm-recreate to replace it"
        ),
        _ => Ok(()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StartPlanDecision {
    Continue {
        validated_plan: Vec<u8>,
    },
    NewRun {
        archive_terminal: bool,
        validated_plan: Option<Vec<u8>>,
    },
}

fn requested_plan_bytes(project_dir: &Path) -> Result<Option<Vec<u8>>> {
    let plan_path = project_dir.join(".exo/tl-loop/plan.json");
    match std::fs::read(&plan_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", plan_path.display())),
    }
}

fn resolve_start_plan(project_dir: &Path) -> Result<StartPlanDecision> {
    let checkpoint = read_startup_checkpoint(project_dir)?;
    let requested = requested_plan_bytes(project_dir)?;
    let snapshot_path = plan_snapshot_path(project_dir);
    let snapshot = match std::fs::read(&snapshot_path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            Err(error).with_context(|| format!("failed to read {}", snapshot_path.display()))?
        }
    };
    // Plan identity is intentionally byte-for-byte. The snapshot preserves the
    // exact authored document so formatting-only edits are still explicit drift.
    let identical = requested.is_some() && requested == snapshot;
    let new_run = |archive_terminal| StartPlanDecision::NewRun {
        archive_terminal,
        validated_plan: requested.clone(),
    };

    match checkpoint {
        StartupCheckpoint::Missing => Ok(new_run(false)),
        StartupCheckpoint::TerminalOrParked { .. } if identical => {
            Ok(StartPlanDecision::Continue {
                validated_plan: requested
                    .clone()
                    .context("identical start plan has no captured bytes")?,
            })
        }
        StartupCheckpoint::TerminalOrParked { .. } => Ok(new_run(true)),
        StartupCheckpoint::Nonterminal { phase: _ } if identical => {
            Ok(StartPlanDecision::Continue {
                validated_plan: requested
                    .clone()
                    .context("identical start plan has no captured bytes")?,
            })
        }
        StartupCheckpoint::Nonterminal { phase } => {
            let identity = if snapshot.is_some() {
                "the requested plan differs from its persisted session snapshot"
            } else {
                "the requested plan cannot be matched because its persisted session snapshot is missing"
            };
            anyhow::bail!(
                "refusing --start: existing non-terminal TL run is at phase {phase}; {identity}; use --continue to resume it or --recreate --confirm-recreate to replace it"
            )
        }
    }
}

fn prepare_start_plan(project_dir: &Path) -> Result<StartPlanDecision> {
    resolve_start_plan(project_dir)
}

fn ensure_plan_matches(project_dir: &Path, expected: &[u8]) -> Result<()> {
    let actual = requested_plan_bytes(project_dir)?.with_context(|| {
        format!(
            "refusing start transition: {} disappeared after validation",
            project_dir.join(".exo/tl-loop/plan.json").display()
        )
    })?;
    if actual != expected {
        anyhow::bail!(
            "refusing start transition: plan.json changed after validation; no runtime state was replaced"
        );
    }
    Ok(())
}

fn read_plan_snapshot_bytes(project_dir: &Path) -> Result<Option<Vec<u8>>> {
    let path = plan_snapshot_path(project_dir);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn plan_snapshot_digest_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/plan.snapshot.sha256")
}

fn read_plan_snapshot_digest(project_dir: &Path) -> Result<Option<String>> {
    let path = plan_snapshot_digest_path(project_dir);
    match std::fs::read_to_string(&path) {
        Ok(value) => {
            let digest = value.trim().to_owned();
            if digest.is_empty() {
                anyhow::bail!("persisted TL plan digest is empty: {}", path.display());
            }
            Ok(Some(digest))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn write_plan_snapshot_digest(project_dir: &Path, digest: &str) -> Result<()> {
    write_plan_digest_file(&plan_snapshot_digest_path(project_dir), digest)
}

fn write_plan_digest_file(path: &Path, digest: &str) -> Result<()> {
    let parent = path
        .parent()
        .context("plan snapshot digest has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .context("plan snapshot digest path is not UTF-8")?
    ));
    std::fs::write(&temporary, format!("{digest}\n"))?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

const PLAN_TRANSITION_PHASE_PREPARED: &str = "prepared";
const PLAN_TRANSITION_PHASE_ARCHIVED: &str = "archived";
const PLAN_TRANSITION_PHASE_ROLLED_BACK: &str = "rolled_back";

/// Stale-reclaim horizon recorded in the init lifecycle lock metadata.
///
/// This is not the contention wait. A lock older than this TTL, or one whose
/// recorded owner PID is dead, is reclaimed as stale.
const INIT_LIFECYCLE_LOCK_TTL: Duration = Duration::from_secs(3600);

/// Contention wait for the init lifecycle lock.
///
/// A live `exomonad init` holds this lock for the whole inspect-decide-create
/// sequence, so a concurrent init must wait for that owner instead of failing
/// after an unrelated fixed bound. This is deliberately the same hour as the
/// stale TTL: within that horizon the owner is presumed live, and beyond it
/// `FileLock` reclaims the lock as stale.
const INIT_LIFECYCLE_LOCK_WAIT: Duration = Duration::from_secs(3600);

pub(crate) fn acquire_init_lifecycle_lock(
    project_dir: &Path,
) -> Result<claude_teams_bridge::file_lock::FileLock> {
    let lock_target = project_dir.join(".exo/tl-loop/init-reconcile");
    if let Some(parent) = lock_target.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create init lifecycle lock directory {}",
                parent.display()
            )
        })?;
    }
    claude_teams_bridge::file_lock::FileLock::acquire_within(
        &lock_target,
        INIT_LIFECYCLE_LOCK_TTL,
        INIT_LIFECYCLE_LOCK_WAIT,
    )
    .context("failed to acquire project init lifecycle lock")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InitGitReadiness {
    Clear,
    Recovered(GitLockRecoveryReceipt),
}

fn ensure_init_git_mutation_readiness(
    project_dir: &Path,
    wait: Duration,
) -> Result<InitGitReadiness> {
    let safety = GitMutationSafety::new(project_dir.to_path_buf());
    let operation_id = format!("init-readiness-{}", uuid::Uuid::new_v4().simple());
    let lease_set = safety
        .acquire_set(
            project_dir,
            &[GitMutationResource::SharedRefs, GitMutationResource::Index],
            &operation_id,
            wait,
        )
        .map_err(|error| init_git_lease_error(project_dir, wait, error))?;
    let index_lease = lease_set
        .leases()
        .iter()
        .find(|lease| lease.resource == GitMutationResource::Index)
        .context("Git readiness acquired no active-index lease")?;
    let event_log = EventLog::open(project_dir.join(".exo/logs")).with_context(|| {
        format!(
            "Git mutation readiness cannot open its recovery ledger at {:?}; no Git lock was changed",
            project_dir.join(".exo/ledger/segments")
        )
    })?;
    let verdict = safety.reconcile_native_index_lock(index_lease, &event_log, wait);
    classify_init_git_readiness(project_dir, &index_lease.paths.index_lock_file, verdict)
}

fn classify_init_git_readiness(
    project_dir: &Path,
    native_index_lock: &Path,
    verdict: NativeLockRecoveryVerdict,
) -> Result<InitGitReadiness> {
    match verdict {
        NativeLockRecoveryVerdict::Clear => Ok(InitGitReadiness::Clear),
        NativeLockRecoveryVerdict::Recovered(receipt) => Ok(InitGitReadiness::Recovered(receipt)),
        NativeLockRecoveryVerdict::Busy {
            path,
            owners,
            reason,
        } => {
            let owners = owners
                .iter()
                .map(|owner| {
                    format!(
                        "pid={} start_identity={}",
                        owner.pid, owner.start_time_ticks
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "Git mutation readiness is busy at {:?}: {}{}; native lock and project state are unchanged. Wait for that writer to finish, then retry `exomonad init --continue`.",
                path,
                reason,
                if owners.is_empty() {
                    String::new()
                } else {
                    format!(" ({owners})")
                }
            );
        }
        NativeLockRecoveryVerdict::Uncertain { path, reason } => {
            let legacy_route = if reason.contains("no durable managed-process proof") {
                format!(
                    " This is a legacy lock without retained ExoMonad ownership proof. Inspect it locally with `exomonad git-lock inspect --project-root {}`. If inspection says the evidence is eligible, stop all repository Git writers, copy its fingerprint, and run `exomonad git-lock apply --project-root {} --expected-fingerprint <fingerprint> --writers-stopped`; then retry `exomonad init --continue`.",
                    shell_quote_path(project_dir),
                    shell_quote_path(project_dir),
                )
            } else if reason.contains("permission denied")
                || reason.contains("cannot inspect managed")
            {
                " Relevant recorded managed-process evidence is inaccessible; recovery remains blocked until that exact process scope can be inspected. Then retry `exomonad init --continue`.".to_string()
            } else {
                " Recovery evidence changed or is incomplete; resolve the identified discrepancy, inspect again after the relevant writer state is settled, then retry `exomonad init --continue`.".to_string()
            };
            anyhow::bail!(
                "Git mutation readiness is uncertain at {:?} (native index lock {:?}): {}. The lock and all evidence are retained; audit records are under {:?}. Do not remove or overwrite the lock.{}",
                path,
                native_index_lock,
                reason,
                project_dir.join(".exo/ledger/segments"),
                legacy_route
            );
        }
    }
}

fn shell_quote_path(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn init_git_lease_error(
    project_dir: &Path,
    wait: Duration,
    error: GitMutationError,
) -> anyhow::Error {
    let ledger = project_dir.join(".exo/ledger/segments");
    match error {
        GitMutationError::Busy {
            resource,
            path,
            waited_ms,
        } => anyhow::anyhow!(
            "Git mutation readiness remained busy acquiring the {resource} lease at {:?} for {waited_ms}ms (bounded wait {}ms). No Git lock or project state was changed. Wait for the ExoMonad writer to finish, then retry `exomonad init --continue`; recovery audit is under {:?}.",
            path,
            wait.as_millis(),
            ledger
        ),
        GitMutationError::Uncertain { path, reason } => anyhow::anyhow!(
            "Git mutation readiness is uncertain at {:?}: {}. No native lock was removed; retain the lock and evidence, and retry `exomonad init --continue` only after a supported owner/recovery decision. Audit location: {:?}.",
            path,
            reason,
            ledger
        ),
        GitMutationError::UnsupportedPlatform => anyhow::anyhow!(
            "Git mutation readiness cannot be established on this platform; no controller was started. Audit location: {:?}.",
            ledger
        ),
        GitMutationError::InvalidOperationId => anyhow::anyhow!(
            "Git mutation readiness could not create a safe operation identity; no controller was started. Audit location: {:?}.",
            ledger
        ),
    }
}

pub(crate) fn acquire_plan_transition_lock(
    project_dir: &Path,
) -> Result<claude_teams_bridge::file_lock::FileLock> {
    let lock_target = project_dir.join(".exo/tl-loop/plan-transition");
    if let Some(parent) = lock_target.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create plan transition lock directory {}",
                parent.display()
            )
        })?;
    }
    claude_teams_bridge::file_lock::FileLock::acquire(&lock_target, Duration::from_secs(3600))
        .context("failed to acquire project plan transition lock")
}

fn plan_transition_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/plan-transition.json")
}

fn plan_transition_previous_snapshot_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/plan-transition.previous.snapshot")
}

fn plan_transition_previous_digest_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/plan-transition.previous.sha256")
}

fn write_plan_transition(project_dir: &Path, phase: &str, archive: Option<&Path>) -> Result<()> {
    let archive_name = archive
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .context("plan transition archive path is not UTF-8")
        })
        .transpose()?;
    let payload = serde_json::json!({
        "phase": phase,
        "archive_name": archive_name,
    });
    let path = plan_transition_path(project_dir);
    let parent = path
        .parent()
        .context("plan transition has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec(&payload)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn read_plan_transition(project_dir: &Path) -> Result<Option<(String, Option<String>)>> {
    let path = plan_transition_path(project_dir);
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    let value: Value = serde_json::from_str(&contents)
        .with_context(|| format!("invalid plan transition journal {}", path.display()))?;
    let phase = value
        .get("phase")
        .and_then(Value::as_str)
        .context("plan transition journal has no phase")?
        .to_owned();
    if phase != PLAN_TRANSITION_PHASE_PREPARED
        && phase != PLAN_TRANSITION_PHASE_ARCHIVED
        && phase != PLAN_TRANSITION_PHASE_ROLLED_BACK
    {
        anyhow::bail!("unsupported plan transition phase {phase}");
    }
    let archive_name = value
        .get("archive_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if archive_name.as_deref().is_some_and(|name| {
        name == "." || name == ".." || name.contains('/') || name.contains('\\')
    }) {
        anyhow::bail!("plan transition journal contains an invalid archive name");
    }
    Ok(Some((phase, archive_name)))
}

fn remove_if_present(path: &Path) -> Result<()> {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error).with_context(|| format!("failed to remove {}", path.display()));
        }
    }
    Ok(())
}

fn maybe_fail_transition(failure: &mut Option<&str>, step: &str) -> Result<()> {
    if failure.is_some_and(|expected| expected == step) {
        *failure = None;
        anyhow::bail!("injected plan transition failure at {step}");
    }
    Ok(())
}

fn clear_plan_transition_locked(project_dir: &Path, failure: &mut Option<&str>) -> Result<()> {
    maybe_fail_transition(failure, "backup-snapshot-delete")?;
    remove_if_present(&plan_transition_previous_snapshot_path(project_dir))?;
    maybe_fail_transition(failure, "backup-digest-delete")?;
    remove_if_present(&plan_transition_previous_digest_path(project_dir))?;
    maybe_fail_transition(failure, "journal-delete")?;
    remove_if_present(&plan_transition_path(project_dir))
}

#[cfg(test)]
fn clear_plan_transition(project_dir: &Path) -> Result<()> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = None;
    clear_plan_transition_locked(project_dir, &mut failure)
}

fn begin_plan_transition_locked(
    project_dir: &Path,
    previous_snapshot: Option<&[u8]>,
    previous_digest: Option<&str>,
    archive: Option<&Path>,
) -> Result<()> {
    match previous_snapshot {
        Some(bytes) => {
            write_plan_snapshot(&plan_transition_previous_snapshot_path(project_dir), bytes)?
        }
        None => remove_if_present(&plan_transition_previous_snapshot_path(project_dir))?,
    }
    match previous_digest {
        Some(digest) => {
            write_plan_digest_file(&plan_transition_previous_digest_path(project_dir), digest)?
        }
        None => remove_if_present(&plan_transition_previous_digest_path(project_dir))?,
    }
    write_plan_transition(project_dir, PLAN_TRANSITION_PHASE_PREPARED, archive)
}

#[cfg(test)]
fn begin_plan_transition(
    project_dir: &Path,
    previous_snapshot: Option<&[u8]>,
    previous_digest: Option<&str>,
    archive: Option<&Path>,
) -> Result<()> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    begin_plan_transition_locked(project_dir, previous_snapshot, previous_digest, archive)
}

fn recover_plan_transition_locked(project_dir: &Path, failure: &mut Option<&str>) -> Result<()> {
    let Some((phase, archive_name)) = read_plan_transition(project_dir)? else {
        return Ok(());
    };
    if phase == PLAN_TRANSITION_PHASE_ARCHIVED || phase == PLAN_TRANSITION_PHASE_ROLLED_BACK {
        return clear_plan_transition_locked(project_dir, failure);
    }
    if phase != PLAN_TRANSITION_PHASE_PREPARED {
        anyhow::bail!("unsupported plan transition phase {phase}");
    }
    let archive = archive_name.map(|name| project_dir.join(".exo/tl-loop").join(name));
    if let Some(archive) = archive.as_deref() {
        let root = project_dir.join(".exo/tl-loop/root");
        if root.exists() && archive.exists() {
            anyhow::bail!(
                "cannot recover plan transition: both TL root {} and archive {} exist",
                root.display(),
                archive.display()
            );
        }
        if !root.exists() {
            if !archive.exists() {
                anyhow::bail!(
                    "cannot recover plan transition: archived TL root {} is missing",
                    archive.display()
                );
            }
            std::fs::rename(archive, &root).with_context(|| {
                format!("failed to restore archived TL root {}", archive.display())
            })?;
        }
    }
    let previous_snapshot = plan_transition_previous_snapshot_path(project_dir);
    if previous_snapshot.is_file() {
        let bytes = std::fs::read(&previous_snapshot)?;
        write_plan_snapshot(&plan_snapshot_path(project_dir), &bytes)?;
    } else if previous_snapshot.exists() {
        anyhow::bail!(
            "cannot recover plan transition: snapshot backup {} is not a file",
            previous_snapshot.display()
        );
    } else {
        remove_if_present(&plan_snapshot_path(project_dir))?;
    }
    let previous_digest = plan_transition_previous_digest_path(project_dir);
    if previous_digest.is_file() {
        let digest = std::fs::read_to_string(&previous_digest)?;
        write_plan_snapshot_digest(project_dir, digest.trim())?;
    } else if previous_digest.exists() {
        anyhow::bail!(
            "cannot recover plan transition: digest backup {} is not a file",
            previous_digest.display()
        );
    } else {
        remove_plan_snapshot_digest(project_dir)?;
    }
    write_plan_transition(
        project_dir,
        PLAN_TRANSITION_PHASE_ROLLED_BACK,
        archive.as_deref(),
    )?;
    clear_plan_transition_locked(project_dir, failure)
}

#[cfg(test)]
fn recover_plan_transition(project_dir: &Path) -> Result<()> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = None;
    recover_plan_transition_locked(project_dir, &mut failure)
}

fn rollback_plan_transition_locked(
    project_dir: &Path,
    error: anyhow::Error,
    failure: &mut Option<&str>,
) -> anyhow::Error {
    match recover_plan_transition_locked(project_dir, failure) {
        Ok(()) => error,
        Err(rollback_error) => {
            anyhow::anyhow!("{error}; transition rollback also failed: {rollback_error}")
        }
    }
}

fn remove_plan_snapshot_digest(project_dir: &Path) -> Result<()> {
    if let Err(error) = std::fs::remove_file(plan_snapshot_digest_path(project_dir)) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error).context("failed to clear stale TL plan digest");
        }
    }
    Ok(())
}

fn apply_plan_snapshot_locked(
    project_dir: &Path,
    plan: Option<&[u8]>,
    digest: Option<&str>,
    failure: &mut Option<&str>,
) -> Result<()> {
    if let Some(plan) = plan {
        maybe_fail_transition(failure, "snapshot-write")?;
        write_plan_snapshot(&plan_snapshot_path(project_dir), plan)?;
        if let Some(digest) = digest {
            maybe_fail_transition(failure, "digest-write")?;
            write_plan_snapshot_digest(project_dir, digest)?;
        } else {
            remove_plan_snapshot_digest(project_dir)?;
        }
        return Ok(());
    }
    remove_plan_snapshot_digest(project_dir)?;
    if let Err(error) = std::fs::remove_file(plan_snapshot_path(project_dir)) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error).context("failed to clear stale TL plan snapshot");
        }
    }
    Ok(())
}

#[cfg(test)]
fn apply_plan_snapshot(
    project_dir: &Path,
    plan: Option<&[u8]>,
    digest: Option<&str>,
) -> Result<()> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = None;
    apply_plan_snapshot_locked(project_dir, plan, digest, &mut failure)
}

fn ensure_snapshot_matches(project_dir: &Path, expected: &[u8]) -> Result<()> {
    let actual = read_plan_snapshot_bytes(project_dir)?.with_context(|| {
        format!(
            "refusing start transition: {} disappeared after validation",
            plan_snapshot_path(project_dir).display()
        )
    })?;
    if actual != expected {
        anyhow::bail!(
            "refusing start transition: plan.snapshot changed after validation; no runtime state was replaced"
        );
    }
    let expected_digest = plan_digest(expected);
    match read_plan_snapshot_digest(project_dir)? {
        Some(actual_digest) if actual_digest != expected_digest => anyhow::bail!(
            "refusing start transition: persisted plan identity changed after validation; no runtime state was replaced"
        ),
        Some(_) => {}
        None => write_plan_snapshot_digest(project_dir, &expected_digest)?,
    }
    Ok(())
}

fn ensure_snapshot_digest_matches(project_dir: &Path, expected: &str) -> Result<()> {
    let snapshot = read_plan_snapshot_bytes(project_dir)?.with_context(|| {
        format!(
            "refusing controller recovery: {} is missing",
            plan_snapshot_path(project_dir).display()
        )
    })?;
    if plan_digest(&snapshot) != expected {
        anyhow::bail!(
            "refusing controller recovery: plan.snapshot no longer matches the captured plan identity"
        );
    }
    Ok(())
}

fn apply_start_plan_locked(
    project_dir: &Path,
    decision: StartPlanDecision,
    failure: &mut Option<&str>,
) -> Result<SessionMode> {
    match decision {
        StartPlanDecision::Continue { validated_plan } => {
            ensure_plan_matches(project_dir, &validated_plan)?;
            ensure_snapshot_matches(project_dir, &validated_plan)?;
            Ok(SessionMode::Continue)
        }
        StartPlanDecision::NewRun {
            archive_terminal,
            validated_plan,
        } => {
            let previous_snapshot = read_plan_snapshot_bytes(project_dir)?;
            let previous_digest = read_plan_snapshot_digest(project_dir)?;
            let validated_digest = validated_plan.as_deref().map(plan_digest);
            let archive = if archive_terminal {
                root_archive_path_at(project_dir, current_time_millis())?
            } else {
                None
            };
            begin_plan_transition_locked(
                project_dir,
                previous_snapshot.as_deref(),
                previous_digest.as_deref(),
                archive.as_deref(),
            )?;
            if let Err(error) = apply_plan_snapshot_locked(
                project_dir,
                validated_plan.as_deref(),
                validated_digest.as_deref(),
                failure,
            ) {
                return Err(rollback_plan_transition_locked(project_dir, error, failure));
            }
            if let Some(archive) = archive.as_deref() {
                if let Err(error) = maybe_fail_transition(failure, "archive") {
                    return Err(rollback_plan_transition_locked(project_dir, error, failure));
                }
                if let Err(error) = archive_root_tl_run_to(project_dir, archive) {
                    return Err(rollback_plan_transition_locked(project_dir, error, failure));
                }
            }
            if let Err(error) = write_plan_transition(
                project_dir,
                PLAN_TRANSITION_PHASE_ARCHIVED,
                archive.as_deref(),
            ) {
                return Err(rollback_plan_transition_locked(project_dir, error, failure));
            }
            clear_plan_transition_locked(project_dir, failure)?;
            Ok(SessionMode::Start)
        }
    }
}

#[cfg(test)]
fn apply_start_plan(project_dir: &Path, decision: StartPlanDecision) -> Result<SessionMode> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = None;
    apply_start_plan_locked(project_dir, decision, &mut failure)
}

#[cfg(test)]
fn apply_start_plan_with_failure(
    project_dir: &Path,
    decision: StartPlanDecision,
    failure: &'static str,
) -> Result<SessionMode> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = Some(failure);
    apply_start_plan_locked(project_dir, decision, &mut failure)
}

impl StartPlanDecision {
    fn validated_plan(&self) -> Option<&[u8]> {
        match self {
            Self::Continue { validated_plan } => Some(validated_plan),
            Self::NewRun { validated_plan, .. } => validated_plan.as_deref(),
        }
    }
}

#[cfg(test)]
fn apply_start_plan_after_validation<F>(
    project_dir: &Path,
    decision: StartPlanDecision,
    validate: F,
) -> Result<SessionMode>
where
    F: FnOnce() -> Result<()>,
{
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = None;
    validate()?;
    apply_start_plan_locked(project_dir, decision, &mut failure)
}

fn apply_start_plan_after_validation_locked<F>(
    project_dir: &Path,
    decision: StartPlanDecision,
    validate: F,
    _lock: &claude_teams_bridge::file_lock::FileLock,
    failure: &mut Option<&str>,
) -> Result<SessionMode>
where
    F: FnOnce() -> Result<()>,
{
    validate()?;
    apply_start_plan_locked(project_dir, decision, failure)
}

fn apply_recreate_plan_after_validation_locked<F>(
    project_dir: &Path,
    validated_plan: Option<&[u8]>,
    validate: F,
    _lock: &claude_teams_bridge::file_lock::FileLock,
    failure: &mut Option<&str>,
) -> Result<Option<String>>
where
    F: FnOnce() -> Result<()>,
{
    validate()?;
    if let Some(plan) = validated_plan {
        ensure_plan_matches(project_dir, plan)?;
    }

    let previous_snapshot = read_plan_snapshot_bytes(project_dir)?;
    let previous_digest = read_plan_snapshot_digest(project_dir)?;
    let validated_digest = validated_plan.map(plan_digest);
    let archive = root_archive_path_at(project_dir, current_time_millis())?;
    begin_plan_transition_locked(
        project_dir,
        previous_snapshot.as_deref(),
        previous_digest.as_deref(),
        archive.as_deref(),
    )?;
    if let Err(error) = apply_plan_snapshot_locked(
        project_dir,
        validated_plan,
        validated_digest.as_deref(),
        failure,
    ) {
        return Err(rollback_plan_transition_locked(project_dir, error, failure));
    }
    Ok(validated_digest)
}

fn complete_recreate_plan_transition_locked(
    project_dir: &Path,
    failure: &mut Option<&str>,
) -> Result<()> {
    let Some((phase, archive_name)) = read_plan_transition(project_dir)? else {
        anyhow::bail!("cannot commit recreate plan: transition journal is missing");
    };
    if phase != PLAN_TRANSITION_PHASE_PREPARED {
        anyhow::bail!("cannot commit recreate plan from transition phase {phase}");
    }
    let archive = archive_name.map(|name| project_dir.join(".exo/tl-loop").join(name));
    if let Some(archive) = archive.as_deref() {
        if let Err(error) = maybe_fail_transition(failure, "archive")
            .and_then(|_| archive_root_tl_run_to(project_dir, archive))
        {
            return Err(rollback_plan_transition_locked(project_dir, error, failure));
        }
    }
    if let Err(error) = write_plan_transition(
        project_dir,
        PLAN_TRANSITION_PHASE_ARCHIVED,
        archive.as_deref(),
    ) {
        return Err(rollback_plan_transition_locked(project_dir, error, failure));
    }
    clear_plan_transition_locked(project_dir, failure)
}

#[cfg(test)]
fn complete_recreate_plan_transition(
    project_dir: &Path,
    failure: Option<&'static str>,
) -> Result<()> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = failure;
    complete_recreate_plan_transition_locked(project_dir, &mut failure)
}

#[cfg(test)]
fn apply_recreate_plan_after_validation(
    project_dir: &Path,
    validated_plan: Option<&[u8]>,
    validate: impl FnOnce() -> Result<()>,
) -> Result<Option<String>> {
    let _lock = acquire_plan_transition_lock(project_dir)?;
    let mut failure = None;
    apply_recreate_plan_after_validation_locked(
        project_dir,
        validated_plan,
        validate,
        &_lock,
        &mut failure,
    )
}

fn report_legacy_session(project_dir: &Path, mode: SessionMode) {
    if mode != SessionMode::Continue
        || !project_dir.join(".exo/tl-loop/root/run.json").is_file()
        || project_dir.join(".exo/tl-loop/session-mode.json").is_file()
    {
        return;
    }
    info!(
        "Detected legacy runtime state; --continue will validate it without archiving or reinterpreting it"
    );
}

fn plan_snapshot_path(cwd: &Path) -> PathBuf {
    cwd.join(".exo/tl-loop/plan.snapshot")
}

fn write_plan_snapshot(snapshot_path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = snapshot_path
        .parent()
        .context("plan snapshot has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let temporary = snapshot_path.with_extension("tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, snapshot_path)?;
    Ok(())
}

/// Preserve the original plan bytes so continue can fail closed on drift.
/// The snapshot is separate from plan.json and is never used as a replacement
/// plan, which keeps the authoritative plan untouched.
fn validate_or_record_plan_snapshot_locked(cwd: &Path, mode: SessionMode) -> Result<()> {
    let plan_path = cwd.join(".exo/tl-loop/plan.json");
    let snapshot_path = plan_snapshot_path(cwd);
    let plan_exists = plan_path.is_file();
    let snapshot_exists = snapshot_path.is_file();

    if mode == SessionMode::Continue {
        if !plan_exists && !snapshot_exists {
            remove_plan_snapshot_digest(cwd)?;
            return Ok(());
        }
        if !plan_exists {
            anyhow::bail!(
                "cannot continue: plan.json is missing while its persisted session snapshot exists"
            );
        }
        let current = std::fs::read(&plan_path)
            .with_context(|| format!("failed to read {}", plan_path.display()))?;
        if !snapshot_exists {
            write_plan_snapshot(&snapshot_path, &current)?;
            write_plan_snapshot_digest(cwd, &plan_digest(&current))?;
            info!(
                path = %snapshot_path.display(),
                "Adopted legacy plan bytes as the initial TL plan snapshot"
            );
            return Ok(());
        }
        let original = std::fs::read(&snapshot_path)
            .with_context(|| format!("failed to read {}", snapshot_path.display()))?;
        if current != original {
            anyhow::bail!(
                "cannot continue: {} differs from its persisted session snapshot; inspect `exomonad plan revise --dry-run` and apply the audited revision. If it reports unversioned_plan_drift, inspect `exomonad plan reconcile --dry-run` and apply only with its evidence fingerprint",
                plan_path.display()
            );
        }
        let expected_digest = plan_digest(&original);
        match read_plan_snapshot_digest(cwd)? {
            Some(actual_digest) if actual_digest != expected_digest => anyhow::bail!(
                "cannot continue: plan.snapshot does not match its saved digest; automatic recovery is unsupported. Restore both files from a validated accepted-plan backup before continuing"
            ),
            Some(_) => {}
            None => write_plan_snapshot_digest(cwd, &expected_digest)?,
        }
        return Ok(());
    }

    if plan_exists && !snapshot_exists {
        let original = std::fs::read(&plan_path)
            .with_context(|| format!("failed to read {}", plan_path.display()))?;
        write_plan_snapshot(&snapshot_path, &original)?;
        write_plan_snapshot_digest(cwd, &plan_digest(&original))?;
        info!(path = %snapshot_path.display(), "Recorded initial TL plan snapshot");
    }
    Ok(())
}

#[cfg(test)]
fn validate_or_record_plan_snapshot(cwd: &Path, mode: SessionMode) -> Result<()> {
    let _lock = acquire_plan_transition_lock(cwd)?;
    validate_or_record_plan_snapshot_locked(cwd, mode)
}

fn capture_validated_plan_digest(cwd: &Path) -> Result<Option<String>> {
    let plan = requested_plan_bytes(cwd)?;
    let snapshot = read_plan_snapshot_bytes(cwd)?;
    match (plan, snapshot) {
        (None, None) => Ok(None),
        (Some(plan), Some(snapshot)) if plan == snapshot => {
            let expected = plan_digest(&snapshot);
            let persisted = read_plan_snapshot_digest(cwd)?.with_context(|| {
                format!(
                    "missing persisted plan identity for {}",
                    plan_snapshot_path(cwd).display()
                )
            })?;
            if persisted != expected {
                anyhow::bail!(
                    "plan.snapshot does not match its saved digest; automatic recovery is unsupported. Restore both files from a validated accepted-plan backup before continuing"
                );
            }
            Ok(Some(persisted))
        }
        (None, Some(_)) => anyhow::bail!(
            "cannot use persisted plan identity: plan.json is missing while its session snapshot exists"
        ),
        (Some(_), None) => anyhow::bail!(
            "cannot use persisted plan identity: plan.snapshot is missing while plan.json exists"
        ),
        (Some(_), Some(_)) => {
            anyhow::bail!(
                "persisted plan identity cannot be captured because plan.json differs from plan.snapshot; inspect `exomonad plan revise --dry-run` before continuing"
            )
        }
    }
}

fn publication_matches_agent(
    agent_name: &str,
    record: &InvocationRecord,
    publication: &PublishedHead,
) -> bool {
    let owner_matches = publication.author_agent.as_deref() == Some(agent_name)
        || record
            .runtime_agent_id
            .as_deref()
            .is_some_and(|runtime_id| publication.author_agent.as_deref() == Some(runtime_id));
    if !owner_matches {
        return false;
    }

    let invocation_matches = publication.invocation_id.as_deref()
        == Some(record.invocation_id.as_str())
        || invocation_succession_reaches_current(publication, &record.invocation_id);
    if !invocation_matches {
        return false;
    }

    let branch_matches = record
        .branch
        .as_deref()
        .is_none_or(|branch| branch == publication.head_branch);
    let slice_matches = record
        .slice_id
        .as_deref()
        .is_none_or(|slice| publication.slice_id.as_deref() == Some(slice));
    branch_matches && slice_matches
}

#[cfg(test)]
fn classify_agent(agent_dir: &Path, registry: &[PublishedHead]) -> AgentContinuation {
    classify_agent_with_ordered_spec(agent_dir, registry, None)
}

fn classify_agent_with_ordered_spec(
    agent_dir: &Path,
    registry: &[PublishedHead],
    ordered_spec: Option<&OrderedBranchSpec>,
) -> AgentContinuation {
    let agent_name = agent_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    let Some(agent_name) = agent_name else {
        return AgentContinuation::Recreate {
            reason: "agent directory has no usable name",
        };
    };
    let invocation_path =
        agent_dir.join(exomonad_core::services::agent_control::INVOCATION_FILENAME);
    let contents = match std::fs::read_to_string(&invocation_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return AgentContinuation::Recreate {
                reason: "invocation record is missing",
            };
        }
        Err(_) => {
            return AgentContinuation::Recreate {
                reason: "invocation record is unreadable",
            };
        }
    };
    let record = match serde_json::from_str::<InvocationRecord>(&contents) {
        Ok(record) => record,
        Err(_) => {
            return AgentContinuation::Recreate {
                reason: "invocation record is malformed",
            };
        }
    };
    if record.invocation_id.trim().is_empty() {
        return AgentContinuation::Recreate {
            reason: "invocation record has an empty invocation_id",
        };
    }
    if ordered_spec.is_some_and(|spec| ordered_invocation_matches_spec(&record, spec))
        || registry
            .iter()
            .any(|publication| publication_matches_agent(agent_name, &record, publication))
    {
        AgentContinuation::Preserve {
            invocation_id: record.invocation_id,
        }
    } else {
        AgentContinuation::Recreate {
            reason: "invocation has no matching verified publication ownership",
        }
    }
}

fn ordered_invocation_matches_spec(record: &InvocationRecord, spec: &OrderedBranchSpec) -> bool {
    record.runtime == AgentType::Codex
        && record.mode == exomonad_core::services::agent_control::InvocationMode::Interactive
        && matches!(
            record.trigger,
            exomonad_core::services::agent_control::InvocationTrigger::Spawn
                | exomonad_core::services::agent_control::InvocationTrigger::ControllerRestart
                | exomonad_core::services::agent_control::InvocationTrigger::ResumePr
        )
        && record.runtime_agent_id.as_deref() == Some(spec.agent_name.as_str())
        && record.slice_id.as_deref() == Some(spec.slice_id.as_str())
        && record.branch.as_deref() == Some(spec.branch.as_str())
        && record.worktree.as_deref() == Some(spec.identity_worktree.to_string_lossy().as_ref())
        && record.routing.has_delivery_target()
}

fn ordered_sub_tl_recovery_specs(project_dir: &Path) -> Result<Vec<OrderedBranchSpec>> {
    ordered_branch_specs(project_dir).map(|specs| {
        specs
            .into_iter()
            .filter(|spec| {
                ordered_identity_state(project_dir, spec).ok()
                    == Some(OrderedIdentityState::Matching)
            })
            .filter(|spec| {
                let invocation_path = project_dir
                    .join(".exo/agents")
                    .join(&spec.agent_name)
                    .join(exomonad_core::services::agent_control::INVOCATION_FILENAME);
                match std::fs::read(&invocation_path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
                    Ok(bytes) => serde_json::from_slice::<InvocationRecord>(&bytes)
                        .is_ok_and(|invocation| invocation.is_live()),
                    Err(_) => false,
                }
            })
            .collect()
    })
}

fn write_continuation_decision(agent_dir: &Path, decision: &AgentContinuation) -> Result<()> {
    let path = agent_dir.join("continuation.json");
    let payload = match decision {
        AgentContinuation::Preserve { invocation_id } => serde_json::json!({
            "schema_version": 1,
            "classification": decision.classification(),
            "invocation_id": invocation_id,
        }),
        AgentContinuation::Recreate { reason } => serde_json::json!({
            "schema_version": 1,
            "classification": decision.classification(),
            "reason": reason,
        }),
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    if std::fs::read(&path).ok().as_deref() == Some(bytes.as_slice()) {
        return Ok(());
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

async fn reconcile_agent_continuations(project_dir: &Path) -> Result<(usize, usize)> {
    let agents_dir = project_dir.join(".exo/agents");
    if !agents_dir.is_dir() {
        return Ok((0, 0));
    }
    let registry = read_published_heads(project_dir).await?;
    let ordered_specs = ordered_branch_specs(project_dir)?;
    let mut agents = std::fs::read_dir(&agents_dir)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter(|entry| entry.file_name().to_string_lossy() != "root")
        .collect::<Vec<_>>();
    agents.sort_by_key(|entry| entry.file_name());

    let mut preserved = 0;
    let mut recreated = 0;
    for entry in agents {
        let agent_dir = entry.path();
        let agent_name = entry.file_name().to_string_lossy().into_owned();
        let ordered_spec = ordered_specs.iter().find(|spec| {
            spec.agent_name == agent_name
                && ordered_identity_state(project_dir, spec)
                    .is_ok_and(|state| state == OrderedIdentityState::Matching)
        });
        if ordered_spec.is_some()
            && std::fs::symlink_metadata(
                agent_dir.join(exomonad_core::services::agent_control::INVOCATION_FILENAME),
            )
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            info!(agent = %agent_name, "Deferring ordered sub-TL classification until invocation provenance is repaired");
            continue;
        }
        let decision = classify_agent_with_ordered_spec(&agent_dir, &registry, ordered_spec);
        match &decision {
            AgentContinuation::Preserve { invocation_id } => {
                preserved += 1;
                info!(
                    agent = %entry.file_name().to_string_lossy(),
                    invocation_id,
                    "Preserving agent invocation for --continue"
                );
            }
            AgentContinuation::Recreate { reason } => {
                recreated += 1;
                warn!(
                    agent = %entry.file_name().to_string_lossy(),
                    reason,
                    "Classifying agent invocation for explicit recreation"
                );
            }
        }
        write_continuation_decision(&entry.path(), &decision)?;
    }
    Ok((preserved, recreated))
}

async fn repair_ordered_sub_tl_invocations(
    project_dir: &Path,
    socket_path: &Path,
    controller_window: &WindowId,
    controller_pane: &PaneId,
) -> Result<usize> {
    let specs = ordered_sub_tl_recovery_specs(project_dir)?;
    if specs.is_empty() {
        return Ok(0);
    }
    let expected_routing = exomonad_core::domain::RoutingInfo::window_pane(
        controller_window.clone(),
        controller_pane.clone(),
    );
    let client = uds_client::ServerClient::new(socket_path.to_path_buf());
    for spec in &specs {
        let publication = ordered_sub_tl_publication_coordinates(project_dir, spec).await?;
        repair_one_ordered_sub_tl_invocation(
            project_dir,
            &client,
            spec,
            &expected_routing,
            publication,
        )
        .await?;
    }
    Ok(specs.len())
}

async fn ordered_sub_tl_publication_coordinates(
    project_dir: &Path,
    spec: &OrderedBranchSpec,
) -> Result<Option<(u64, String)>> {
    let agent_dir = project_dir.join(".exo/agents").join(&spec.agent_name);
    let invocation = read_invocation(&agent_dir)
        .await
        .context("ordered controller invocation is unreadable during recovery")?;
    let publications = read_published_heads(project_dir)
        .await
        .context("publication history is unavailable during ordered controller recovery")?;
    let matches = publications
        .into_iter()
        .filter(|publication| {
            publication.head_branch == spec.branch
                && publication.base_branch == spec.parent_branch
                && publication.slice_id.as_deref() == Some(spec.slice_id.as_str())
                && invocation.as_ref().is_some_and(|record| {
                    publication_matches_agent(&spec.agent_name, record, publication)
                })
        })
        .collect::<Vec<_>>();
    if matches.len() > 1 {
        anyhow::bail!(
            "ordered controller {} has ambiguous publication coordinates; startup recovery is blocked",
            spec.agent_name
        );
    }
    Ok(matches
        .into_iter()
        .next()
        .map(|publication| (publication.pr_number, publication.head_sha)))
}

async fn repair_one_ordered_sub_tl_invocation(
    project_dir: &Path,
    client: &uds_client::ServerClient,
    spec: &OrderedBranchSpec,
    expected_routing: &exomonad_core::domain::RoutingInfo,
    publication: Option<(u64, String)>,
) -> Result<()> {
    if ordered_identity_state(project_dir, spec)? != OrderedIdentityState::Matching {
        anyhow::bail!("ordered sub-TL identity changed before invocation repair");
    }
    let agent_dir = project_dir.join(".exo/agents").join(&spec.agent_name);
    let identity_path = agent_dir.join("identity.json");
    let identity: AgentIdentityRecord = serde_json::from_slice(
        &tokio::fs::read(&identity_path)
            .await
            .with_context(|| format!("failed to read {}", identity_path.display()))?,
    )
    .with_context(|| format!("failed to parse {}", identity_path.display()))?;
    let slice_id = identity
        .slice_id
        .clone()
        .filter(|slice_id| !slice_id.trim().is_empty())
        .context("ordered sub-TL identity is missing its slice ID")?;
    let endpoint = format!("/agents/tl/{}/provision-sub-tl", spec.parent_agent);
    let response: OrderedSubTLProvisionResponse = client
        .post_agent_json(
            &endpoint,
            &OrderedSubTLProvisionRequest {
                agent_name: identity.agent_name.to_string(),
                birth_branch: identity.birth_branch.to_string(),
                parent_branch: identity.parent_branch.to_string(),
                working_dir: identity.working_dir.clone(),
                slice_id,
                pr_number: publication.as_ref().map(|(number, _)| *number),
                head_sha: publication.map(|(_, sha)| sha),
            },
        )
        .await
        .with_context(|| format!("failed to repair ordered sub-TL {}", spec.agent_name))?;
    if !response.provisioned
        || response.agent_name != spec.agent_name
        || response.invocation_id.trim().is_empty()
    {
        anyhow::bail!(
            "ordered sub-TL invocation repair returned an unexpected identity for {}",
            spec.agent_name
        );
    }
    verify_repaired_ordered_sub_tl(project_dir, spec, expected_routing, &response.invocation_id)
        .await?;
    info!(agent = %spec.agent_name, endpoint, "Repaired missing ordered sub-TL invocation through server provisioning");
    Ok(())
}

async fn verify_repaired_ordered_sub_tl(
    project_dir: &Path,
    spec: &OrderedBranchSpec,
    expected_routing: &exomonad_core::domain::RoutingInfo,
    expected_invocation_id: &str,
) -> Result<()> {
    if ordered_identity_state(project_dir, spec)? != OrderedIdentityState::Matching {
        anyhow::bail!("ordered sub-TL identity changed during invocation repair");
    }
    let agent_dir = project_dir.join(".exo/agents").join(&spec.agent_name);
    let invocation = read_invocation(&agent_dir)
        .await?
        .context("ordered sub-TL provision endpoint returned without an invocation record")?;
    let expected_worktree = spec.identity_worktree.to_string_lossy();
    let invocation_matches = invocation.is_live()
        && invocation.invocation_id == expected_invocation_id
        && !invocation.invocation_id.trim().is_empty()
        && invocation.runtime == AgentType::Codex
        && matches!(
            invocation.trigger,
            exomonad_core::services::agent_control::InvocationTrigger::Spawn
                | exomonad_core::services::agent_control::InvocationTrigger::ControllerRestart
                | exomonad_core::services::agent_control::InvocationTrigger::ResumePr
        )
        && invocation.mode == exomonad_core::services::agent_control::InvocationMode::Interactive
        && invocation.generation > 0
        && invocation.runtime_agent_id.as_deref() == Some(spec.agent_name.as_str())
        && invocation.slice_id.as_deref() == Some(spec.slice_id.as_str())
        && invocation.branch.as_deref() == Some(spec.branch.as_str())
        && invocation.worktree.as_deref() == Some(expected_worktree.as_ref())
        && invocation.routing.same_delivery_target(expected_routing);
    if !invocation_matches {
        anyhow::bail!("ordered sub-TL invocation does not match its plan identity and TL route");
    }
    let routing = exomonad_core::domain::RoutingInfo::read_from_dir(&agent_dir).await?;
    if !routing.same_delivery_target(expected_routing) {
        anyhow::bail!("ordered sub-TL routing record does not match its existing TL window");
    }
    Ok(())
}

const WATCHER_WINDOW_NAME: &str = "Watcher";

fn has_watcher_dashboard_window<'a>(window_names: impl IntoIterator<Item = &'a str>) -> bool {
    window_names
        .into_iter()
        .any(|name| name == WATCHER_WINDOW_NAME)
}

async fn ensure_watcher_dashboard_window(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    cwd: &Path,
    shell: &str,
) -> Result<()> {
    let windows = ipc.list_windows().await?;

    if has_watcher_dashboard_window(windows.iter().map(|window| window.window_name.as_str())) {
        let existing = windows
            .iter()
            .find(|window| window.window_name == WATCHER_WINDOW_NAME)
            .expect("has_watcher_dashboard_window confirmed a matching window exists");
        let routing = exomonad_core::domain::RoutingInfo::window(existing.window_id.clone());
        if ipc.routing_target_process_alive(&routing).await? {
            debug!("Watcher dashboard window already exists");
            return Ok(());
        }
        info!(
            window = %existing.window_id,
            "Watcher dashboard window is dead, removing before recovery"
        );
        ipc.kill_window(&existing.window_id).await?;
    }

    let watcher_cmd = watcher_dashboard_command(cwd)?;
    let watcher_win = ipc
        .new_window(WATCHER_WINDOW_NAME, cwd, shell, &watcher_cmd)
        .await?;
    // Without remain-on-exit, tmux destroys the window the instant the
    // watcher process dies, so the liveness check above would never observe
    // a dead-but-present window to repair — it would just see the name gone
    // and recreate anyway. Setting it here makes a crashed Watcher behave
    // like Server/TL: inspectable evidence until the next reconciliation.
    ipc.set_window_remain_on_exit(&watcher_win, true).await?;
    info!(window = %watcher_win, "Watcher dashboard window created");
    Ok(())
}

fn forgejo_host_from_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let no_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host = no_scheme.split('/').next().unwrap_or_default().trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteRepoParts {
    host: String,
    owner: String,
    repo: String,
    has_http_auth: bool,
}

/// Git config key holding an explicit remote-name override. Mirrors
/// `exomonad_core::services::repo`'s `REMOTE_OVERRIDE_KEY` — kept as a
/// literal here since this module doesn't depend on that private const.
const GIT_REMOTE_OVERRIDE_KEY: &str = "exomonad.remote";

/// Resolve which git remote exomonad's PR/CI operations should use: the
/// `exomonad.remote` git config override if set, else `"origin"`.
fn resolve_git_remote(cwd: &Path) -> String {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["config", "--get", GIT_REMOTE_OVERRIDE_KEY])
        .output();
    match output {
        Ok(o) if o.status.success() => {
            let value = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if value.is_empty() {
                "origin".to_string()
            } else {
                value
            }
        }
        _ => "origin".to_string(),
    }
}

/// Validate `remote` names an existing git remote, then persist it as the
/// `exomonad.remote` git config override (`git config --local`). Used by
/// `exomonad init --set-git-remote <name>` to pin which remote PR/CI
/// operations use when a repo has multiple remotes (e.g. a GitHub `origin`
/// alongside a Forgejo remote) — worktrees share the main repo's
/// `.git/config`, so this applies to every spawned agent automatically.
fn set_git_remote_override(cwd: &Path, remote: &str) -> Result<()> {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .arg("remote")
        .output()
        .context("failed to run git remote")?;
    if !output.status.success() {
        anyhow::bail!("git remote exited with {}", output.status);
    }
    let remotes: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_string)
        .collect();
    if !remotes.iter().any(|r| r == remote) {
        anyhow::bail!(
            "--set-git-remote {remote}: no such git remote configured (found: {}). \
             Add it first with `git remote add {remote} <url>`.",
            remotes.join(", ")
        );
    }

    let status = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["config", "--local", GIT_REMOTE_OVERRIDE_KEY, remote])
        .status()
        .with_context(|| format!("failed to run git config --local {GIT_REMOTE_OVERRIDE_KEY}"))?;
    if !status.success() {
        anyhow::bail!("git config --local {GIT_REMOTE_OVERRIDE_KEY} {remote} exited with {status}");
    }

    info!(remote, "Configured exomonad.remote git config override");
    Ok(())
}

fn configure_forgejo_remote(
    cwd: &Path,
    forgejo_url: &str,
    forgejo_token: &str,
    remote: &str,
) -> Result<()> {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["remote", "get-url", remote])
        .output()
        .with_context(|| format!("failed to run git remote get-url {remote}"))?;
    if !output.status.success() {
        warn!(
            remote,
            "No such remote found; skipping Forgejo remote token auth setup"
        );
        return Ok(());
    }

    let old_url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let Some(new_url) = forgejo_token_remote_url(&old_url, forgejo_url, forgejo_token) else {
        return Ok(());
    };
    let status = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["remote", "set-url", remote, &new_url])
        .status()
        .with_context(|| format!("failed to run git remote set-url {remote}"))?;
    if !status.success() {
        anyhow::bail!("git remote set-url {remote} exited with {status}");
    }

    info!(
        remote,
        old_url = %redact_remote_token(&old_url, forgejo_token),
        new_url = %redact_remote_token(&new_url, forgejo_token),
        "Configured git remote to use Forgejo HTTP token auth"
    );
    Ok(())
}

fn forgejo_token_remote_url(
    remote_url: &str,
    forgejo_url: &str,
    forgejo_token: &str,
) -> Option<String> {
    let forgejo_token = forgejo_token.trim();
    if forgejo_token.is_empty() {
        debug!("Skipping Forgejo remote token auth setup without a forgejo_token");
        return None;
    }

    let remote = parse_remote_repo_parts(remote_url)?;
    let forgejo_host_raw = forgejo_host_from_url(forgejo_url)?;
    let forgejo_host = host_without_port(&forgejo_host_raw);
    if remote.host != forgejo_host {
        debug!(
            remote_host = %remote.host,
            forgejo_host,
            "Skipping Forgejo remote token auth setup for non-Forgejo origin"
        );
        return None;
    }
    if remote_url.contains(forgejo_token) || remote.has_http_auth {
        debug!("Forgejo remote already has HTTP auth; skipping remote rewrite");
        return None;
    }

    tokenized_forgejo_url(forgejo_url, forgejo_token, &remote.owner, &remote.repo)
}

// Token is embedded in the URL and visible in local git config.
// Acceptable for local Forgejo instances. Do not use for public hosts.
fn tokenized_forgejo_url(
    forgejo_url: &str,
    forgejo_token: &str,
    owner: &str,
    repo: &str,
) -> Option<String> {
    let base = forgejo_url.trim().trim_end_matches('/');
    let (scheme, rest) = base.split_once("://")?;
    Some(format!(
        "{scheme}://forgejo_pat:{forgejo_token}@{rest}/{owner}/{repo}.git"
    ))
}

fn parse_remote_repo_parts(remote_url: &str) -> Option<RemoteRepoParts> {
    let trimmed = remote_url.trim();
    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        return remote_parts(host, path, false);
    }
    if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let rest = rest.split_once('@').map(|(_, path)| path).unwrap_or(rest);
        let (host, path) = rest.split_once('/')?;
        return remote_parts(host, path, false);
    }
    let (_, rest) = trimmed.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    let has_http_auth = authority.contains('@');
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    remote_parts(host, path, has_http_auth)
}

fn remote_parts(host: &str, path: &str, has_http_auth: bool) -> Option<RemoteRepoParts> {
    let cleaned = path
        .trim_start_matches('/')
        .strip_suffix(".git")
        .unwrap_or(path);
    let mut segments = cleaned.split('/').filter(|segment| !segment.is_empty());
    let repo = segments.next_back()?.to_string();
    let owner = segments.next_back()?.to_string();
    Some(RemoteRepoParts {
        host: host_without_port(host).to_string(),
        owner,
        repo,
        has_http_auth,
    })
}

fn host_without_port(host: &str) -> &str {
    host.split(':').next().unwrap_or(host)
}

fn redact_remote_token(url: &str, token: &str) -> String {
    if token.is_empty() {
        url.to_string()
    } else {
        url.replace(token, "<token>")
    }
}

fn check_fj_cli_configuration(cwd: &Path) {
    if !exomonad_core::services::ForgejoClient::fj_binary_in_path() {
        warn!(
            "[Forgejo] Not configured - forgejo_url/forgejo_token are absent and fj was not found in PATH"
        );
        return;
    }

    info!(
        "[Forgejo] fj found in PATH; exomonad serve will use the fj CLI backend when HTTP config is absent"
    );
    match std::process::Command::new("fj")
        .args(["auth", "status"])
        .current_dir(cwd)
        .status()
    {
        Ok(status) if status.success() => {
            info!("[Forgejo] fj auth status succeeded");
        }
        Ok(status) => {
            warn!(
                status = %status,
                "[Forgejo] fj is in PATH but `fj auth status` failed; file_pr, watcher_pr_state, and spawn_reviewer may fail until fj is authenticated"
            );
        }
        Err(error) => {
            warn!(
                error = %error,
                "[Forgejo] failed to run `fj auth status`; file_pr, watcher_pr_state, and spawn_reviewer may fail until fj is authenticated"
            );
        }
    }
}

fn mailbox_protocol_available_for_config(config: &Config) -> bool {
    config.root_agent_type == AgentType::Claude && config.spawn_agent_type == AgentType::Claude
}

fn forgejo_env_vars(
    forgejo_url: &str,
    forgejo_token: &str,
    forgejo_reviewer_token: Option<&str>,
) -> Vec<(&'static str, String)> {
    let forgejo_token = forgejo_token.trim();
    let forgejo_reviewer_token = forgejo_reviewer_token
        .map(str::trim)
        .filter(|token| !token.is_empty());
    if forgejo_token.is_empty() && forgejo_reviewer_token.is_none() {
        return Vec::new();
    }

    let mut vars = Vec::new();
    if let Some(forgejo_host) = forgejo_host_from_url(forgejo_url) {
        vars.push(("FORGEJO_HOST", forgejo_host.clone()));
        vars.push(("GH_HOST", forgejo_host));
    }
    if !forgejo_token.is_empty() {
        vars.push(("FORGEJO_TOKEN", forgejo_token.to_string()));
        vars.push(("GH_TOKEN", forgejo_token.to_string()));
    }
    if let Some(token) = forgejo_reviewer_token {
        vars.push(("FORGEJO_REVIEWER_TOKEN", token.to_string()));
    }
    vars.push(("FORGEJO_URL", forgejo_url.to_string()));
    vars
}

fn current_time_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn extra_mcp_server_to_json(server: &crate::config::McpServerConfig) -> Result<Value> {
    Ok(match server {
        crate::config::McpServerConfig::Http { url, headers } => {
            let mut entry = serde_json::json!({"type": "http", "url": url});
            if !headers.is_empty() {
                entry["headers"] = serde_json::to_value(headers)?;
            }
            entry
        }
        crate::config::McpServerConfig::Stdio { command, args } => {
            serde_json::json!({"type": "stdio", "command": command, "args": args})
        }
    })
}

fn exomonad_mcp_server(binary_path: &Path, role: &str, name: &str) -> Value {
    serde_json::json!({
        "type": "stdio",
        "command": binary_path.display().to_string(),
        "args": ["mcp-stdio", "--role", role, "--name", name]
    })
}

fn extra_mcp_servers_to_json(
    servers: &std::collections::HashMap<String, crate::config::McpServerConfig>,
) -> Result<std::collections::HashMap<String, Value>> {
    servers
        .iter()
        .map(|(name, server)| Ok((name.clone(), extra_mcp_server_to_json(server)?)))
        .collect()
}

/// Provisions a Codex companion's configuration through the same lifecycle
/// contract every spawned Codex agent uses.
///
/// The companion used to write `.codex/config.toml` and stop there, which left
/// Codex with no project trust and no hook trust: its first tool use fired
/// "3 hooks need review" and the agent's hooks stayed untrusted for the life of
/// the companion. Routing companions through
/// [`codex_lifecycle::provision_codex_agent`] makes one config write produce
/// matching project and hook trust, exactly as it does for leaves, workers, and
/// reviewers.
fn write_codex_companion_config(
    config: &Config,
    project_dir: &Path,
    agent_dir: &Path,
    name: &str,
    role: &str,
    model: Option<&str>,
) -> Result<()> {
    let extra_mcp_servers = extra_mcp_servers_to_json(&config.extra_mcp_servers)?;
    let configured_effort = config.worker_effort_level.level.to_string();
    // Role context lives in the project, not in the companion's agent dir, so a
    // companion is configured from the same context a spawned agent of the same
    // role would receive.
    let role_context = exomonad_core::services::agent_control::load_role_context(
        project_dir,
        &config.wasm_name,
        role,
    );
    let exomonad_binary = exomonad_core::find_exomonad_binary();
    let spec = exomonad_core::services::agent_control::CodexAgentSpec {
        agent_dir,
        agent_name: name,
        role,
        role_context: role_context.as_deref(),
        model,
        effort: Some(&configured_effort),
        extra_mcp_servers: &extra_mcp_servers,
        exomonad_binary: &exomonad_binary,
    };
    let provisioned = exomonad_core::services::agent_control::provision_codex_agent(&spec)
        .with_context(|| {
            format!(
                "failed to provision Codex config in {}",
                agent_dir.display()
            )
        })?;
    info!(
        name = %name,
        role = %role,
        path = %provisioned.config_path.display(),
        codex_user_config = ?provisioned.user_config_path,
        "Provisioned Codex companion config and Codex trust"
    );
    Ok(())
}

/// Reject `--tl-model` / `--worker-model` values that opencode doesn't recognise.
/// Caller must only invoke this when the model is `Some` and the agent type is OpenCode.
/// Validate a Claude model string against known aliases and the `claude-*` prefix convention.
///
/// Accepts short aliases ("sonnet", "opus", "haiku") and full model IDs ("claude-sonnet-4-6").
/// Rejects arbitrary strings that match neither pattern — catches typos before a window is opened.
fn validate_claude_model(model: &str) -> Result<()> {
    // Aliases from `claude --help --model`: "sonnet" or "opus"
    const KNOWN_ALIASES: &[&str] = &["sonnet", "opus"];
    let is_alias = KNOWN_ALIASES.contains(&model);
    let is_full_id = model.starts_with("claude-");
    if !is_alias && !is_full_id {
        anyhow::bail!(
            "Unknown Claude model `{model}`. Use a short alias ('sonnet', 'opus') \
             or a full model ID starting with 'claude-' (e.g. 'claude-sonnet-4-6')."
        );
    }
    Ok(())
}

/// Upper bound for the one subprocess `init` runs for OpenCode validation.
///
/// `opencode --version` answers from local state; a hung CLI must fail `init`
/// with a named timeout instead of blocking controller startup forever.
const OPENCODE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn opencode_command_label(binary: &Path, args: &[&str]) -> String {
    let mut label = binary.display().to_string();
    for arg in args {
        label.push(' ');
        label.push_str(arg);
    }
    label
}

async fn run_opencode_command(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<std::process::Output> {
    let label = opencode_command_label(binary, args);
    let mut command = tokio::process::Command::new(binary);
    command.args(args).kill_on_drop(true);
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(error).with_context(|| {
            format!("failed to execute `{label}`; is the OpenCode binary installed and on PATH?")
        }),
        Err(_) => anyhow::bail!(
            "`{label}` timed out after {:.1}s; the OpenCode CLI did not answer the catalog probe",
            timeout.as_secs_f64()
        ),
    }
}

/// Read the text output of one probe command, with a distinct diagnostic for
/// non-UTF8 bytes rather than a generic conversion error.
fn opencode_stdout_text(output: &std::process::Output, label: &str) -> Result<String> {
    std::str::from_utf8(&output.stdout)
        .map(str::to_owned)
        .with_context(|| format!("`{label}` produced non-UTF8 output"))
}

/// Detect the installed OpenCode harness version.
///
/// This is the only subprocess `init` runs for OpenCode validation. The model
/// and effort verdict comes from the committed table for the detected version,
/// never from a live catalog listing.
async fn detect_opencode_version(binary: &Path, probe_timeout: Duration) -> Result<String> {
    let args = ["--version"];
    let label = opencode_command_label(binary, &args);
    let output = run_opencode_command(binary, &args, probe_timeout).await?;
    if !output.status.success() {
        anyhow::bail!(
            "`{label}` exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = opencode_stdout_text(&output, &label)?;
    let version = opencode_models::parse_version_token(&text).ok_or_else(|| {
        anyhow::anyhow!(
            "`{label}` produced no recognisable OpenCode version (expected output like \
             `opencode v2.0.22`): {:?}",
            text.trim()
        )
    })?;
    info!(
        version = %version,
        "Detected the OpenCode harness version; validating models against the committed static table"
    );
    Ok(version)
}

/// How a supported OpenCode CLI version accepts a model and agent for an
/// interactive (task-less) session.
///
/// The form is a property of the installed CLI, so each supported version names
/// exactly one of these. There is no "try one, then the other" fallback: a
/// version whose form is unknown fails before a companion is launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCodeCompanionLaunchForm {
    /// The top-level interactive command carries `--model` and `--agent`.
    TopLevelFlags,
    /// The minimal interactive interface carries `--model` and `--agent`
    /// because the top-level command rejects both, and runs `--standalone` so
    /// the plugin's process-end hook belongs to this companion rather than to
    /// the shared background service.
    MiniSubcommand,
}

/// The interactive launch form for one detected OpenCode version.
///
/// Fail-closed: an unknown version names itself, the known versions, and the
/// change needed instead of guessing a form that may exit with help text.
fn opencode_companion_launch_form(version: &str) -> Result<OpenCodeCompanionLaunchForm> {
    match version {
        "v2.0.22" => Ok(OpenCodeCompanionLaunchForm::TopLevelFlags),
        "v2.3.2" => Ok(OpenCodeCompanionLaunchForm::MiniSubcommand),
        unknown => {
            let known = opencode_models::known_versions()?.join(", ");
            anyhow::bail!(
                "OpenCode harness version `{unknown}` has no known interactive companion launch form. \
                 Known versions: {known}. Add the version's form here (with a test) before launching \
                 an OpenCode companion; init will not guess between the top-level and `mini` forms."
            )
        }
    }
}

/// The `--model provider/model#variant` segment for an OpenCode CLI.
///
/// OpenCode takes reasoning effort as a model variant, so an already-suffixed
/// model is normalized to the resolved worker-effort variant. Returns an empty
/// string when no model is configured.
fn opencode_model_flag(model: Option<&str>, variant: &str) -> String {
    model
        .map(|model| {
            let base = model.split_once('#').map_or(model, |(base, _)| base);
            let model_ref = format!("{base}#{variant}");
            format!(" --model {}", shell_escape::escape(model_ref.into()))
        })
        .unwrap_or_default()
}

/// Build the interactive companion command for a detected OpenCode version.
///
/// The command is a shell line for a tmux pane: env identity prefix, the
/// version's interactive form, the worker-effort variant of the configured
/// model (when one is configured), and the role's generated agent.
///
/// The v2.3.2 `mini` form also passes `--standalone`. Without it the plugin
/// runs inside the shared managed background service: quitting `mini` with
/// `/exit` delivered no hook, and `worker-exit` surfaced only when the service
/// itself stopped (verified against v2.3.2). A private server makes the
/// companion own the plugin lifecycle, so quitting delivers the process-end
/// hook: exactly one `worker-exit` for a worker role.
fn opencode_companion_command(
    version: &str,
    env_prefix: &str,
    model: Option<&str>,
    variant: &str,
    role: &str,
) -> Result<String> {
    let model_flag = opencode_model_flag(model, variant);
    let agent = format!("exomonad-{role}");
    Ok(match opencode_companion_launch_form(version)? {
        OpenCodeCompanionLaunchForm::TopLevelFlags => {
            format!("{env_prefix}opencode{model_flag} --agent {agent}")
        }
        OpenCodeCompanionLaunchForm::MiniSubcommand => {
            format!("{env_prefix}opencode mini --standalone{model_flag} --agent {agent}")
        }
    })
}

async fn validate_opencode_model_with(
    binary: &Path,
    probe_timeout: Duration,
    model: &str,
    effort: Option<&str>,
) -> Result<()> {
    let version = detect_opencode_version(binary, probe_timeout).await?;
    let Some(table) = opencode_models::table_for_version(&version)? else {
        let known = opencode_models::known_versions()?.join(", ");
        anyhow::bail!(
            "OpenCode harness version `{version}` has no committed model table. Known versions: \
             {known}. Add `{}`, register it in EMBEDDED_OPENCODE_TABLES, and add a test.",
            opencode_models::table_path(&version)
        );
    };
    opencode_models::validate_model(table, model, effort)
}

fn validate_codex_model_name(model: &str) -> Result<()> {
    if !model.starts_with("gpt-") {
        anyhow::bail!(
            "Unknown Codex model `{model}`. Use a Codex/OpenAI model ID starting with `gpt-` \
             (for example `gpt-5.2-codex`)."
        );
    }
    Ok(())
}

async fn validate_codex_model(model: &str, effort: Option<&str>) -> Result<()> {
    validate_codex_model_name(model)?;
    let out = tokio::process::Command::new("codex")
        .args(["debug", "models"])
        .output()
        .await
        .context("Failed to run `codex debug models` for validation")?;
    if !out.status.success() {
        anyhow::bail!(
            "`codex debug models` exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let catalog: Value =
        serde_json::from_slice(&out.stdout).context("Codex model catalog was not valid JSON")?;
    let models = catalog
        .get("models")
        .and_then(Value::as_array)
        .context("Codex model catalog did not contain a models array")?;
    let Some(model_record) = models
        .iter()
        .find(|record| record.get("slug").and_then(Value::as_str) == Some(model))
    else {
        anyhow::bail!("Unknown Codex model `{model}`. Run `codex debug models` to see the list.");
    };
    if let Some(effort) = effort.filter(|value| !value.is_empty()) {
        let supported = model_record
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|level| level.get("effort").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !supported.iter().any(|level| level == effort) {
            let supported = if supported.is_empty() {
                "none".to_string()
            } else {
                supported.join(", ")
            };
            anyhow::bail!(
                "Unsupported Codex effort `{effort}` for model `{model}`. Supported reasoning levels: {supported}. Correct with the role-specific effort flag."
            );
        }
    }
    Ok(())
}

fn validate_opencode_model_owner(
    agent_type: AgentType,
    model: Option<&str>,
    model_field: &str,
    harness_field: &str,
) -> Result<()> {
    if agent_type == AgentType::OpenCode || model.is_none() {
        return Ok(());
    }

    let model = model.expect("checked above");
    anyhow::bail!(
        "{model_field} is set to `{model}`, but {harness_field} is `{}`. \
         OpenCode model fields only apply when the matching harness is `opencode`.",
        agent_type_str(agent_type)
    );
}

/// The one validator every role route goes through.
///
/// Worker, reviewer, TL, and owner validation all call this function with the
/// resolved harness/model/effort, so a harness-specific catalog rule cannot
/// diverge between roles.
async fn validate_harness_model_with(
    agent_type: AgentType,
    model: Option<&str>,
    effort: Option<&str>,
    opencode_binary: &Path,
    opencode_probe_timeout: Duration,
) -> Result<()> {
    let Some(model) = model else {
        return Ok(());
    };

    match agent_type {
        AgentType::Claude => validate_claude_model(model),
        AgentType::Codex => validate_codex_model(model, effort).await,
        AgentType::OpenCode => {
            validate_opencode_model_with(opencode_binary, opencode_probe_timeout, model, effort)
                .await
        }
        AgentType::Shoal | AgentType::Process => Ok(()),
    }
}

async fn validate_harness_model(
    agent_type: AgentType,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<()> {
    validate_harness_model_with(
        agent_type,
        model,
        effort,
        Path::new("opencode"),
        OPENCODE_PROBE_TIMEOUT,
    )
    .await
}

/// One role route that `init` catalog-validates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelValidationTarget {
    role: &'static str,
    agent_type: AgentType,
    model: Option<String>,
    effort: String,
}

/// The exact roles `init` validated before the capability probe existed.
///
/// HEAD validated only an OpenCode worker route and the reviewer (all
/// harnesses). TL routes were resolved and logged but never catalog-validated,
/// and a non-OpenCode worker route was not validated. The OpenCode capability
/// probe replaces only the OpenCode validator; it must not widen which
/// role/harness pairs reach one.
///
/// TL stays absent by decision: `root_agent_type` is legacy, the controller
/// resolves its own `roles.tl` route at startup, and validating the config TL
/// route would validate a route the controller never launches. See
/// `docs/decisions/tl-model-validation.md`.
fn init_model_validation_targets(
    config: &Config,
    worker_effort: &str,
    reviewer_effort: &str,
) -> Result<Vec<ModelValidationTarget>> {
    let worker_route = config.resolve_role_route(
        "worker",
        None,
        &crate::config::RoleRouteOverrides::default(),
        None,
    )?;
    let mut targets = Vec::new();
    if worker_route.agent_type == AgentType::OpenCode {
        if let Some(model) = worker_route.model.clone() {
            targets.push(ModelValidationTarget {
                role: "worker",
                agent_type: AgentType::OpenCode,
                model: Some(model),
                effort: worker_effort.to_string(),
            });
        }
    }
    targets.push(ModelValidationTarget {
        role: "reviewer",
        agent_type: config.reviewer.agent_type,
        model: config.reviewer.model.clone(),
        effort: reviewer_effort.to_string(),
    });
    Ok(targets)
}

/// Validate the configured worker and reviewer routes against the operator's
/// harness-policy allow lists before init starts any controller.
///
/// A missing policy is not a new error here: the TL controller preflight
/// already requires it, and `--skip-preflight` keeps that behaviour. A
/// malformed policy uses the one Rust parser in `harness_policy` rather than a
/// second parser in init.
fn validate_configured_harness_policy(cwd: &Path, config: &Config) -> Result<()> {
    let policy_path = cwd.join(".exo/harness_policy.toml");
    let policy = match HarnessPolicyAllowlist::load(&policy_path) {
        Ok(Some(policy)) => policy,
        Ok(None) => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to read the harness policy at {}",
                    policy_path.display()
                )
            })
        }
    };
    let overrides = crate::config::RoleRouteOverrides::default();
    for role in ["worker", "reviewer"] {
        let route = config.resolve_role_route(role, None, &overrides, None)?;
        let policy_role = policy_role(role).expect("worker and reviewer are policy roles");
        if let Some(mismatch) =
            policy.route_mismatch(policy_role, route.agent_type, route.model.as_deref())
        {
            return Err(harness_policy_disagreement(
                role,
                policy_role,
                &route,
                &mismatch,
                config,
                &policy,
                &policy_path,
            ));
        }
    }
    Ok(())
}

/// Build the fail-closed diagnostic for one configured route disagreement.
///
/// The message names the role, the resolved `harness/model`, the config field
/// and file (or override) that supplied it, the policy allow list, and both
/// files the operator can change.
fn harness_policy_disagreement(
    role: &str,
    policy_role: &str,
    route: &ResolvedRoleRoute,
    mismatch: &RoutePolicyMismatch,
    config: &Config,
    policy: &HarnessPolicyAllowlist,
    policy_path: &Path,
) -> anyhow::Error {
    let harness = route.agent_type.suffix();
    let harness_field = role_harness_field(role);
    let model_field = role_model_field(role, config, route);
    let allow_list = policy
        .entries(policy_role)
        .iter()
        .map(|entry| format!("`{}`", entry.identifier()))
        .collect::<Vec<_>>()
        .join(", ");
    let policy_display = policy_path.display();
    match mismatch {
        RoutePolicyMismatch::HarnessNotAllowed => anyhow!(
            "the {role} role's configured harness `{harness}` from {} is not allowed by `{policy_display}` `roles.{policy_role}.allow` (allow list: {allow_list}). \
             Change `{harness_field}` at the source named above, or add `{harness}` to `roles.{policy_role}.allow` in `{policy_display}`.",
            route_value_location(route.agent_type_source, harness_field),
        ),
        RoutePolicyMismatch::ModelNotAllowed { allowed_models } => {
            let model = route.model.as_deref().unwrap_or_default();
            let allowed = allowed_models
                .iter()
                .map(|allowed| format!("`{harness}/{allowed}`"))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow!(
                "the {role} role's configured route `{harness}/{model}` from {} is not allowed by `{policy_display}` `roles.{policy_role}.allow` (allow list: {allow_list}): every entry for harness `{harness}` is model-qualified and allows only {allowed}. \
                 Change `{model_field}` at the source named above to one of those models, or add `{harness}/{model}` to `roles.{policy_role}.allow` in `{policy_display}`.",
                route_value_location(route.model_source, model_field),
            )
        }
    }
}

fn route_value_location(source: RouteValueSource, field: &str) -> String {
    match source {
        RouteValueSource::ProjectConfig => format!("`{field}` in `.exo/config.toml`"),
        RouteValueSource::LocalConfig => format!("`{field}` in `.exo/config.local.toml`"),
        RouteValueSource::Cli => format!("the `{field}` command-line override"),
        RouteValueSource::Environment => format!("the `{field}` environment override"),
        RouteValueSource::Default => format!("the built-in default for `{field}`"),
        RouteValueSource::HarnessDefault => format!("the harness default for `{field}`"),
        RouteValueSource::Policy => format!("the accepted policy route for `{field}`"),
        RouteValueSource::Unresolved => format!("the unresolved `{field}`"),
    }
}

fn role_harness_field(role: &str) -> &'static str {
    match role {
        "worker" => "spawn_agent_type",
        "reviewer" => "[reviewer].agent_type",
        _ => "agent_type",
    }
}

fn role_model_field(role: &str, config: &Config, route: &ResolvedRoleRoute) -> &'static str {
    match role {
        "worker" => {
            if config.worker_model.as_deref() == route.model.as_deref() {
                "worker_model"
            } else if config.opencode.worker_model.as_deref() == route.model.as_deref() {
                "[opencode].worker_model"
            } else {
                "worker_model"
            }
        }
        "reviewer" => "[reviewer].model",
        _ => "model",
    }
}

fn reviewer_max_rounds_tmux_args(session: &str, value: Option<u32>) -> Vec<String> {
    let mut args = vec![
        "set-environment".to_string(),
        "-t".to_string(),
        session.to_string(),
    ];
    match value {
        Some(rounds) => {
            args.push(REVIEWER_MAX_ROUNDS_ENV.to_string());
            args.push(rounds.to_string());
        }
        None => {
            args.push("-u".to_string());
            args.push(REVIEWER_MAX_ROUNDS_ENV.to_string());
        }
    }
    args
}

fn set_reviewer_max_rounds_environment(session: &str, value: Option<u32>) -> Result<()> {
    let args = reviewer_max_rounds_tmux_args(session, value);
    let output = std::process::Command::new("tmux")
        .args(&args)
        .output()
        .context("Failed to propagate reviewer round limit to tmux session")?;
    if !output.status.success() {
        anyhow::bail!(
            "tmux set-environment failed for {}: {}",
            REVIEWER_MAX_ROUNDS_ENV,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The Codex home the operator exported, if any.
///
/// `init` provisions no Codex agent of its own — the TL window runs the Python TL
/// controller — so the entries that matter are the ones
/// `services::agent_control::codex_lifecycle` wrote for companions and leaves, and
/// every pane that reaches them resolves the home through this value. An unexported
/// `CODEX_HOME` is not a failure: Codex then uses the operator's own `~/.codex`,
/// which is where that configuration is written.
fn operator_codex_home() -> Option<String> {
    std::env::var("CODEX_HOME")
        .ok()
        .filter(|home| !home.is_empty())
}

/// The environment the tmux session has to be *born* with.
///
/// tmux snapshots a pane's environment when it spawns the pane's process and never
/// re-reads it. `set-environment -t <session>` therefore reaches every window created
/// after the write and never the window `new-session` already created — the one
/// `init` renames to `Server` and sends `exomonad serve` into, which is the process
/// that spawns every agent. With a tmux server already running that pane keeps the
/// *server's* captured value, because a new session starts from an empty session
/// environment and falls back to the server's global one; `set-environment` then makes
/// the session environment read back correctly while the server and its agents
/// resolve a different Codex home, so Codex reports the hooks ExoMonad wrote as
/// untrusted and seeds neither `[hooks.state]` nor project trust.
///
/// Only non-secret values belong here, because `new-session -e` puts them on the tmux
/// client's command line. `CODEX_HOME` is a path, and the Forgejo credentials stay on
/// `set-environment` — the path this file already uses to keep a token out of a
/// command string and out of scrollback.
///
/// `CODEX_HOME` is the one session variable `exomonad serve` has to resolve itself. It
/// is the process that spawns every agent, and every Codex agent reads the home the
/// lifecycle wrote its hook trust into, so the value has to be in the environment tmux
/// hands the `Server` pane when it spawns it.
fn first_window_environment(codex_home: Option<&str>) -> Vec<(&str, &str)> {
    codex_home
        .map(|home| vec![("CODEX_HOME", home)])
        .unwrap_or_default()
}

/// Classify the Codex home the session's first window was actually born with.
fn first_window_codex_home_verdict(expected: &str, observed: Option<&str>) -> Result<()> {
    let Some(observed) = observed else {
        anyhow::bail!(
            "the tmux session's first window did not expose CODEX_HOME after exec; expected {expected}"
        );
    };
    if observed == expected {
        info!(
            codex_home = %observed,
            "tmux session's first window inherited the exported CODEX_HOME"
        );
        return Ok(());
    }
    anyhow::bail!(
        "the tmux session's first window runs on CODEX_HOME={observed}, not {expected}. \
         ExoMonad seeds this run's Codex hook trust into {expected}, so a pane on another home \
         reports those hooks as untrusted and seeds no project trust. The tmux server that \
         created this session was already running and captured a different CODEX_HOME."
    )
}

/// Prove the session's first window can resolve the operator's Codex home.
///
/// This reads the spawned process rather than `tmux show-environment`: the session
/// environment is written after the window exists and so agrees with `init` no matter
/// what the pane actually inherited. tmux returns from `new-session` after forking the
/// pane process, before that child execs its pane command. The check waits until procfs
/// exposes the expected `CODEX_HOME` in the pane's environment, since the executable
/// link can update before `/proc/<pid>/environ` shows the environment from `execve`.
async fn verify_first_window_codex_home(window: &str, expected: Option<&str>) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let (_, observed) =
        exomonad_core::services::tmux_ipc::TmuxIpc::wait_for_pane_environment_variable(
            window,
            "CODEX_HOME",
            expected,
        )
        .await
        .with_context(|| {
            format!(
                "the tmux session's first window could not prove CODEX_HOME={expected}; \
                 ExoMonad seeds its Codex hook trust in that home"
            )
        })?;
    first_window_codex_home_verdict(expected, Some(&observed))
}

fn agent_configuration_environment(config: &Config) -> Result<String> {
    let mut parts = Vec::new();
    let defaults = crate::config::RoleRouteOverrides::default();
    let tl_route = config.resolve_role_route("tl", None, &defaults, None)?;
    let worker_route = config.resolve_role_route("worker", None, &defaults, None)?;
    let reviewer_route = config.resolve_role_route("reviewer", None, &defaults, None)?;
    if let Some(model) = tl_route.model {
        parts.push(format!(
            "EXOMONAD_TL_MODEL={}",
            shell_escape::escape(model.into())
        ));
        parts.push(format!(
            "{}={}",
            crate::config::TL_MODEL_SOURCE_ENV,
            tl_route.model_source.as_str()
        ));
    }
    if let Some(model) = worker_route.model {
        parts.push(format!(
            "EXOMONAD_WORKER_MODEL={}",
            shell_escape::escape(model.into())
        ));
        parts.push(format!(
            "{}={}",
            crate::config::WORKER_MODEL_SOURCE_ENV,
            worker_route.model_source.as_str()
        ));
    }
    if let Some(model) = reviewer_route.model {
        parts.push(format!(
            "{}={}",
            REVIEWER_MODEL_ENV,
            shell_escape::escape(model.into())
        ));
        parts.push(format!(
            "{}={}",
            crate::config::REVIEWER_MODEL_SOURCE_ENV,
            reviewer_route.model_source.as_str()
        ));
    }
    parts.push(format!(
        "{}={}",
        REVIEWER_EFFORT_ENV,
        shell_escape::escape(config.reviewer_effort_level.level.to_string().into())
    ));
    parts.push(format!(
        "{}={}",
        crate::config::TL_EFFORT_ENV,
        shell_escape::escape(config.tl_effort_level.level.to_string().into())
    ));
    parts.push(format!(
        "{}={}",
        crate::config::TL_EFFORT_SOURCE_ENV,
        effort_route_source(config.tl_effort_level.source)
    ));
    parts.push(format!(
        "{}={}",
        crate::config::WORKER_EFFORT_ENV,
        shell_escape::escape(config.worker_effort_level.level.to_string().into())
    ));
    parts.push(format!(
        "{}={}",
        crate::config::WORKER_EFFORT_SOURCE_ENV,
        effort_route_source(config.worker_effort_level.source)
    ));
    parts.push(format!(
        "{}={}",
        crate::config::REVIEWER_EFFORT_SOURCE_ENV,
        effort_route_source(config.reviewer_effort_level.source)
    ));
    parts.push(format!(
        "EXOMONAD_ROLE_ROUTE_CONFIG_FINGERPRINT={}",
        shell_escape::escape(config.routing_configuration_fingerprint().into())
    ));
    Ok(format!(" {}", parts.join(" ")))
}

fn effort_route_source(source: crate::config::EffortSource) -> &'static str {
    match source {
        crate::config::EffortSource::Cli => "cli",
        crate::config::EffortSource::Environment => "environment",
        crate::config::EffortSource::Policy => "policy",
        crate::config::EffortSource::Config => "config",
        crate::config::EffortSource::Default => "default",
    }
}

fn ensure_harness_capability(cwd: &Path) -> Result<()> {
    let exo = cwd.join(".exo");
    let policy = exo.join("harness_policy.toml");
    let capability = exo.join("harness_capability.toml");
    if capability.exists() || !policy.exists() {
        return Ok(());
    }
    let policy_text = std::fs::read_to_string(&policy)
        .with_context(|| format!("failed to read {}", policy.display()))?;
    // Rate exactly the harnesses the existing policy allows, rather than a
    // canonical default keyed on one fixed model. A policy the operator already
    // widened past the scaffold's model is the common case here, and rating it
    // for the model it actually names is what keeps the backfill from refusing
    // the project it is supposed to unblock.
    let allowed = policy_allowed_harnesses(&policy_text)?;
    if allowed.is_empty() {
        anyhow::bail!(
            "cannot backfill {}: the policy at {} allows no harness to rate",
            capability.display(),
            policy.display()
        );
    }
    std::fs::write(&capability, capability_content_for(&allowed))
        .with_context(|| format!("failed to backfill {}", capability.display()))?;
    info!(path = %capability.display(), "Backfilled harness capability map from the policy allowlist");
    Ok(())
}

/// The harnesses named by every `allow` list in a policy document, deduplicated.
///
/// Parsed as TOML rather than scraped: a quoted model name that happens to
/// contain `allow` cannot smuggle an entry past the coverage check, and a role
/// whose `allow` is missing is a startup error the controller will report
/// anyway — surfacing it here means the backfill does not write a map that
/// disagrees with the policy it is rating.
fn policy_allowed_harnesses(policy_text: &str) -> Result<Vec<String>> {
    let document = policy_text
        .parse::<toml::Value>()
        .context("failed to parse the existing harness policy")?;
    let roles = document
        .get("roles")
        .and_then(toml::Value::as_table)
        .context("the existing harness policy has no [roles] table")?;
    let mut allowed: Vec<String> = Vec::new();
    for (role, table) in roles {
        let entries = table
            .get("allow")
            .and_then(toml::Value::as_array)
            .with_context(|| format!("roles.{role} has no allow list"))?;
        for entry in entries {
            let harness = entry
                .as_str()
                .with_context(|| format!("roles.{role} allow holds a non-string entry"))?;
            if !allowed.iter().any(|seen| seen == harness) {
                allowed.push(harness.to_string());
            }
        }
    }
    Ok(allowed)
}

/// The capability map for exactly these harnesses.
///
/// Every allowed harness is rated `standard`, keyed on the name the policy
/// already uses rather than on any one model: the backfill's job is to unblock a
/// project the controller would otherwise refuse at
/// `_require_policy_coverage` (tl_loop/select/capability.py), and a map that
/// named a different model would trade that startup error for a different one.
/// Raising a rating above `standard` is the operator's call, made by editing the
/// file after the backfill.
fn capability_content_for(allowed: &[String]) -> String {
    let mut content = String::from(
        "# Static capability ratings. Each entry records the operator's basis.\n\n[capabilities]\n",
    );
    for harness in allowed {
        content.push_str(&format!("# Basis: the harnesses this policy allows; standard tasks only.\n\"{harness}\" = \"standard\"\n"));
    }
    content
}

fn tl_loop_python_with<F>(env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let environment = TL_LOOP_INTERPRETER_POLICY
        .lines()
        .find_map(|line| line.strip_prefix("environment = "))
        .map(|value| value.trim_matches('"'))
        .unwrap_or("EXOMONAD_TL_LOOP_PYTHON");
    if let Some(interpreter) = env(environment) {
        if !interpreter.trim().is_empty() {
            return interpreter;
        }
    }
    TL_LOOP_INTERPRETER_POLICY
        .lines()
        .find_map(|line| line.strip_prefix("fallback = "))
        .map(|value| value.trim_matches('"').to_string())
        .unwrap_or_else(|| "python3".to_string())
}

fn tl_loop_python(_cwd: &Path) -> String {
    tl_loop_python_with(|name| std::env::var(name).ok())
}

fn tl_loop_required_python() -> Result<(u32, u32)> {
    let requirement = TL_LOOP_PYPROJECT
        .lines()
        .find_map(|line| line.strip_prefix("requires-python = "))
        .and_then(|value| value.trim_matches('"').strip_prefix(">="))
        .context("tl_loop/pyproject.toml must declare requires-python >= a version")?;
    let mut parts = requirement.split('.');
    let major = parts
        .next()
        .context("requires-python is missing a major version")?
        .parse()
        .context("requires-python has an invalid major version")?;
    let minor = parts
        .next()
        .context("requires-python is missing a minor version")?
        .parse()
        .context("requires-python has an invalid minor version")?;
    Ok((major, minor))
}

fn validate_tl_loop_python_version(found: (u32, u32, u32), required: (u32, u32)) -> Result<()> {
    if (found.0, found.1) < required {
        anyhow::bail!(
            "TL controller requires Python >= {}.{}; resolved interpreter is Python {}.{}.{}",
            required.0,
            required.1,
            found.0,
            found.1,
            found.2
        );
    }
    Ok(())
}

pub(crate) fn check_tl_loop_python(cwd: &Path) -> Result<String> {
    let interpreter = tl_loop_python(cwd);
    let output = std::process::Command::new(&interpreter)
        .args([
            "-c",
            "import sys; print('.'.join(map(str, sys.version_info[:3])))",
        ])
        .output()
        .with_context(|| format!("failed to resolve TL controller interpreter `{interpreter}`"))?;
    if !output.status.success() {
        anyhow::bail!(
            "resolved TL controller interpreter `{interpreter}` could not report its version"
        );
    }
    let version = String::from_utf8_lossy(&output.stdout);
    let mut parts = version.trim().split('.');
    let found = (
        parts
            .next()
            .context("interpreter reported no major version")?
            .parse()?,
        parts
            .next()
            .context("interpreter reported no minor version")?
            .parse()?,
        parts
            .next()
            .context("interpreter reported no patch version")?
            .parse()?,
    );
    let required = tl_loop_required_python()?;
    validate_tl_loop_python_version(found, required)?;
    info!(
        interpreter = %interpreter,
        version = %version.trim(),
        required = %format!("{}.{}", required.0, required.1),
        "Resolved TL controller interpreter"
    );
    Ok(interpreter)
}

fn run_tl_loop_preflight(
    cwd: &Path,
    package_root: &Path,
    allow_missing_plan: bool,
    expected_plan_digest: Option<&str>,
) -> Result<()> {
    let interpreter = check_tl_loop_python(cwd)?;
    let mut command = std::process::Command::new(interpreter);
    command.args([
        package_root
            .to_str()
            .context("TL archive path is not UTF-8")?,
        "preflight",
        "--project-root",
    ]);
    command.arg(cwd);
    if allow_missing_plan {
        command.arg("--allow-missing-plan");
    }
    if let Some(plan_digest) = expected_plan_digest {
        command.args(["--expected-plan-digest", plan_digest]);
    }
    command.args([
        "--expected-plan-compatibility-version",
        &PLAN_COMPATIBILITY_VERSION.to_string(),
    ]);
    let status = command
        .status()
        .context("failed to run TL controller preflight")?;
    if !status.success() {
        anyhow::bail!("TL controller preflight failed with {status}");
    }
    Ok(())
}

fn run_tl_loop_plan_compatibility_check(cwd: &Path, package_root: &Path) -> Result<()> {
    let interpreter = check_tl_loop_python(cwd)?;
    let compatibility_version = PLAN_COMPATIBILITY_VERSION.to_string();
    let status = std::process::Command::new(interpreter)
        .arg(package_root)
        .args(["plan-compatibility-check", "--project-root"])
        .arg(cwd)
        .arg("--expected-plan-compatibility-version")
        .arg(compatibility_version)
        .status()
        .context("failed to run TL plan compatibility check")?;
    if !status.success() {
        anyhow::bail!("TL plan compatibility check failed with {status}");
    }
    Ok(())
}

fn recover_tl_loop_plan_revision(cwd: &Path, package_root: &Path) -> Result<()> {
    if !plan_revision_recovery_needed(cwd)? {
        return Ok(());
    }
    let interpreter = check_tl_loop_python(cwd)?;
    let status = std::process::Command::new(interpreter)
        .arg(package_root)
        .args(["plan-revision-recover", "--project-root"])
        .arg(cwd)
        .status()
        .context("failed to run plan revision recovery")?;
    if !status.success() {
        anyhow::bail!("plan revision recovery failed with {status}");
    }
    Ok(())
}

fn plan_revision_recovery_needed(cwd: &Path) -> Result<bool> {
    let journal = cwd.join(".exo/tl-loop/plan-revision-transition.json");
    match std::fs::symlink_metadata(journal) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("failed to inspect plan revision journal"),
    }
}

fn plan_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn record_plan_snapshot_from_stdin(project_dir: &Path, expected_digest: &str) -> Result<()> {
    use std::io::Read;

    let mut plan_bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut plan_bytes)
        .context("failed to read accepted plan bytes")?;
    record_plan_snapshot_bytes(project_dir, &plan_bytes, expected_digest)
}

fn record_plan_snapshot_bytes(
    project_dir: &Path,
    plan_bytes: &[u8],
    expected_digest: &str,
) -> Result<()> {
    let actual_digest = plan_digest(plan_bytes);
    if actual_digest != expected_digest {
        anyhow::bail!(
            "accepted plan digest {actual_digest} does not match expected identity {expected_digest}"
        );
    }

    let _lock = acquire_plan_transition_lock(project_dir)?;
    if let Some((phase, archive_name)) = read_plan_transition(project_dir)? {
        let journal_path = plan_transition_path(project_dir);
        let archive = archive_name
            .map(|name| format!(" archive {name}"))
            .unwrap_or_default();
        anyhow::bail!(
            "cannot record recreate plan identity while plan transition is in progress at {}: phase {phase}{archive}",
            journal_path.display(),
        );
    }
    let previous_snapshot = read_plan_snapshot_bytes(project_dir)?;
    let previous_digest = read_plan_snapshot_digest(project_dir)?;
    if let Some(snapshot) = previous_snapshot.as_deref() {
        if snapshot != plan_bytes {
            anyhow::bail!("accepted plan differs from its immutable session snapshot");
        }
        return match previous_digest.as_deref() {
            Some(digest) if digest == expected_digest => Ok(()),
            Some(_) => anyhow::bail!("plan snapshot identity differs from its immutable bytes"),
            None => write_plan_snapshot_digest(project_dir, expected_digest),
        };
    }
    if previous_digest.is_some() {
        anyhow::bail!("cannot record plan identity without its snapshot");
    }

    let mut failure = None;
    begin_plan_transition_locked(project_dir, None, None, None)?;
    if let Err(error) = apply_plan_snapshot_locked(
        project_dir,
        Some(plan_bytes),
        Some(expected_digest),
        &mut failure,
    ) {
        return Err(rollback_plan_transition_locked(
            project_dir,
            error,
            &mut failure,
        ));
    }
    if let Err(error) = write_plan_transition(project_dir, PLAN_TRANSITION_PHASE_ARCHIVED, None) {
        return Err(rollback_plan_transition_locked(
            project_dir,
            error,
            &mut failure,
        ));
    }
    clear_plan_transition_locked(project_dir, &mut failure)
}

fn validate_publication_registry_schema(cwd: &Path) -> Result<()> {
    let path = cwd.join(".exo/published-heads.json");
    if !path.is_file() {
        return Ok(());
    }
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read publication registry {}", path.display()))?;
    let document: Value = serde_json::from_str(&contents)
        .with_context(|| format!("invalid publication registry {}", path.display()))?;
    let object = document.as_object().with_context(|| {
        format!(
            "publication registry {} must be a JSON object",
            path.display()
        )
    })?;
    let schema = object
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if schema > u64::from(PUBLICATION_REGISTRY_SCHEMA_VERSION) {
        anyhow::bail!(
            "publication registry {} uses unsupported schema version {}; supported through {}. Upgrade ExoMonad before restarting; --recreate does not migrate runtime artifacts",
            path.display(),
            schema,
            PUBLICATION_REGISTRY_SCHEMA_VERSION,
        );
    }
    Ok(())
}

fn validate_runtime_builds(server_build: &str, controller_build: &str) -> Result<()> {
    if server_build == "unknown" || controller_build == "unknown" {
        anyhow::bail!(
            "incompatible ExoMonad runtime artifacts: unknown ExoMonad build identity (server_build={}, controller_build={}). Rebuild and install synchronized artifacts with just install-all-dev; the managed project revision is unrelated",
            server_build,
            controller_build,
        );
    }
    if server_build != controller_build {
        anyhow::bail!(
            "incompatible ExoMonad runtime artifacts: server/controller build identities differ (server_build={}, controller_build={}). Rebuild and install synchronized artifacts with just install-all-dev; the managed project revision is unrelated",
            server_build,
            controller_build,
        );
    }
    Ok(())
}

fn validate_runtime_contract(
    protocol_version: u32,
    publication_registry_schema: u32,
) -> Result<()> {
    if protocol_version != RUNTIME_PROTOCOL_VERSION {
        anyhow::bail!(
            "unsupported ExoMonad runtime protocol version {}; supported version is {}. Rebuild and install synchronized artifacts with just install-all-dev",
            protocol_version,
            RUNTIME_PROTOCOL_VERSION,
        );
    }
    if publication_registry_schema > PUBLICATION_REGISTRY_SCHEMA_VERSION {
        anyhow::bail!(
            "unsupported publication registry schema version {}; supported through {}. Upgrade ExoMonad before restarting",
            publication_registry_schema,
            PUBLICATION_REGISTRY_SCHEMA_VERSION,
        );
    }
    Ok(())
}

fn validate_runtime_compatibility(cwd: &Path) -> Result<()> {
    validate_runtime_builds(EXOMONAD_BUILD_GIT_COMMIT, EXOMONAD_TL_LOOP_GIT_COMMIT)?;
    let controller_compatibility_version = EXOMONAD_TL_LOOP_PLAN_COMPATIBILITY_VERSION
        .parse::<u32>()
        .context("TL controller archive has invalid plan compatibility metadata")?;
    validate_plan_compatibility_versions(
        PLAN_COMPATIBILITY_VERSION,
        controller_compatibility_version,
    )?;
    validate_runtime_contract(
        RUNTIME_PROTOCOL_VERSION,
        PUBLICATION_REGISTRY_SCHEMA_VERSION,
    )?;
    validate_publication_registry_schema(cwd)?;
    info!(
        server_build = EXOMONAD_BUILD_GIT_COMMIT,
        controller_build = EXOMONAD_TL_LOOP_GIT_COMMIT,
        protocol_version = RUNTIME_PROTOCOL_VERSION,
        publication_registry_schema = PUBLICATION_REGISTRY_SCHEMA_VERSION,
        plan_compatibility_version = PLAN_COMPATIBILITY_VERSION,
        "Validated ExoMonad runtime compatibility"
    );
    Ok(())
}

fn validate_plan_compatibility_versions(server: u32, controller: u32) -> Result<()> {
    if controller != server {
        anyhow::bail!(
            "incompatible ExoMonad state compatibility metadata: server supports plan compatibility version {}, installed controller declares {}; rebuild and install synchronized artifacts with just install-all-dev",
            server,
            controller,
        );
    }
    Ok(())
}

pub(crate) fn tl_loop_package_root() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is required to install the TL controller")?;
    tl_loop_package_root_at(&PathBuf::from(home).join(".exo"))
}

fn tl_loop_package_root_at(install_dir: &Path) -> Result<PathBuf> {
    let archive = install_dir.join("tl_loop.pyz");
    if !archive.is_file() {
        anyhow::bail!(
            "installed TL controller archive is missing at {}; run just install-all-dev before restarting",
            archive.display()
        );
    }
    Ok(archive)
}

fn write_tl_loop_plan(cwd: &Path, initial_prompt: Option<&str>) -> Result<()> {
    let Some(prompt) = initial_prompt
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let value = serde_json::from_str::<Value>(prompt)
        .context("initial_prompt must be a JSON WorkPlan document for the programmatic TL")?;
    if !value.is_object() {
        anyhow::bail!("initial_prompt must be a JSON object containing the TL WorkPlan");
    }
    let plan_path = cwd.join(".exo/tl-loop/plan.json");
    if plan_path.exists() {
        return Ok(());
    }
    if let Some(parent) = plan_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(plan_path, serde_json::to_string_pretty(&value)?)?;
    info!("Wrote structured TL plan from initial_prompt");
    Ok(())
}

fn write_tl_loop_identity(cwd: &Path, branch: &str) -> Result<()> {
    let agent_dir = cwd.join(".exo/agents/root");
    std::fs::create_dir_all(&agent_dir)?;
    let identity = serde_json::json!({
        "agent_name": "root",
        "slug": "root",
        "agent_type": "codex",
        "birth_branch": branch,
        "parent_branch": branch,
        "working_dir": ".",
        "display_name": "TL loop",
        "topology": "shared_dir",
        "model": null,
        "effort": null,
        "ledger_owned": true,
    });
    std::fs::write(
        agent_dir.join("identity.json"),
        serde_json::to_string_pretty(&identity)?,
    )?;
    Ok(())
}

/// Bundled TL-loop timeout overrides threaded into the controller launch command.
struct TlLoopTimeouts {
    transport: f64,
    active_tail: f64,
    task: f64,
    worker_effort_level: String,
    role_route_configuration_fingerprint: String,
    dispatch_retry_limit: u32,
    dispatch_retry_base_delay: f64,
    dispatch_retry_max_delay: f64,
}

impl From<&Config> for TlLoopTimeouts {
    fn from(config: &Config) -> Self {
        Self {
            transport: config.tl_transport_timeout_seconds,
            active_tail: config.tl_active_tail_timeout_seconds,
            task: config.tl_task_timeout_seconds,
            worker_effort_level: config.worker_effort_level.level.to_string(),
            role_route_configuration_fingerprint: config.routing_configuration_fingerprint(),
            dispatch_retry_limit: config.tl_dispatch_retry_limit,
            dispatch_retry_base_delay: config.tl_dispatch_retry_base_delay_seconds,
            dispatch_retry_max_delay: config.tl_dispatch_retry_max_delay_seconds,
        }
    }
}

fn tl_loop_command(
    cwd: &Path,
    package_root: &Path,
    timeouts: &TlLoopTimeouts,
    expected_plan_digest: Option<&str>,
) -> String {
    let binary = shell_escape::escape(
        exomonad_core::find_exomonad_binary()
            .display()
            .to_string()
            .into(),
    );
    let package = shell_escape::escape(package_root.display().to_string().into());
    let project = shell_escape::escape(cwd.display().to_string().into());
    let plan = shell_escape::escape(
        cwd.join(".exo/tl-loop/plan.json")
            .display()
            .to_string()
            .into(),
    );
    let expected_plan_arg = expected_plan_digest
        .map(|digest| {
            format!(
                " --expected-plan-digest {}",
                shell_escape::escape(digest.into())
            )
        })
        .unwrap_or_default();
    let worker_effort = shell_escape::escape(timeouts.worker_effort_level.as_str().into());
    let route_configuration_fingerprint = shell_escape::escape(
        timeouts
            .role_route_configuration_fingerprint
            .as_str()
            .into(),
    );
    let controller = format!(
        "EXOMONAD_BINARY={binary} EXOMONAD_AGENT_ID=root EXOMONAD_ROLE=tl EXOMONAD_WORKER_EFFORT_LEVEL={worker_effort} EXOMONAD_ROLE_ROUTE_CONFIG_FINGERPRINT={route_configuration_fingerprint} {} {package} run --project-root {project} --plan {plan} --run-id root --wait-for-plan{expected_plan_arg} \
           --transport-timeout {} --active-tail-timeout {} --task-timeout {} \
           --dispatch-retry-limit {} --dispatch-retry-base-delay {} --dispatch-retry-max-delay {}",
        shell_escape::escape(tl_loop_python(cwd).into()),
        timeouts.transport,
        timeouts.active_tail,
          timeouts.task,
        timeouts.dispatch_retry_limit,
        timeouts.dispatch_retry_base_delay,
        timeouts.dispatch_retry_max_delay,
    );
    tl_controller_wrapper_command(cwd, &controller)
}

fn tl_controller_wrapper_command(cwd: &Path, controller: &str) -> String {
    let exit_marker = shell_escape::escape(controller_exit_path(cwd).display().to_string().into());
    let output_log = shell_escape::escape(controller_output_path(cwd).display().to_string().into());
    format!(
        "{{ {controller}; status=$?; if [ \"$status\" -ne 0 ] || [ -f {exit_marker} ]; then \
             tmux set-window-option -t \"${{TMUX_PANE}}\" remain-on-exit on 2>/dev/null || true; \
             printf '\\nTL controller exited unexpectedly (status %s).\\n' \"$status\"; \
             if [ -f {exit_marker} ]; then \
                 printf '%s\\n' 'Controller failure marker:' {exit_marker}; \
                 cat {exit_marker}; \
             else \
                 printf '%s %s.\\n' 'Controller failure reason: exit status' \"$status\"; \
             fi; \
             printf '%s\\n' 'Controller output log:' {output_log}; \
         fi; exit \"$status\"; }}"
    )
}

fn server_command(session: &str, config: &Config, verbose: bool) -> Result<String> {
    let model_env = agent_configuration_environment(config)?;
    let verbose_prefix = if verbose {
        "RUST_LOG=info EXOMONAD_HOOK_TRACE=1 EXOMONAD_CHAINLINK_TRACE=1 "
    } else {
        ""
    };
    // The compiled interruption acceptance pauses the real standalone server at
    // exact durable boundaries. `init` can replace that external server with the
    // one it starts in the Server window; carry the harness-only barrier
    // variables across that replacement so the boundary is still reached. In
    // production these variables are unset and this is empty.
    let interrupt: Vec<(&str, String)> = E2E_INTERRUPT_ENV_NAMES
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|value| (*name, value)))
        .collect();
    let (interrupt_guard, interrupt_env) = interrupt_env_block(&interrupt);
    let binary = shell_escape::escape(
        exomonad_core::find_exomonad_binary()
            .display()
            .to_string()
            .into(),
    );
    Ok(format!(
        "{}{}EXOMONAD_TMUX_SESSION={} EXOMONAD_ROOT_AGENT_TYPE={} EXOMONAD_ROOT_AGENT_TYPE_SOURCE={} EXOMONAD_SPAWN_AGENT_TYPE={} EXOMONAD_SPAWN_AGENT_TYPE_SOURCE={} EXOMONAD_REVIEWER_AGENT_TYPE={} EXOMONAD_REVIEWER_AGENT_TYPE_SOURCE={}{}{} {} serve",
        interrupt_guard,
        verbose_prefix,
        session,
        agent_type_str(config.root_agent_type),
        config.root_agent_type_source.as_str(),
        agent_type_str(config.spawn_agent_type),
        config.spawn_agent_type_source.as_str(),
        agent_type_str(config.reviewer.agent_type),
        config.reviewer_agent_type_source.as_str(),
        model_env,
        interrupt_env,
        binary,
    ))
}

/// Harness-only interruption variables carried into an `init`-started server.
const E2E_INTERRUPT_ENV_NAMES: [&str; 4] = [
    "EXOMONAD_E2E_INTERRUPT_AT",
    "EXOMONAD_E2E_INTERRUPT_SCOPE",
    "EXOMONAD_E2E_INTERRUPT_DIR",
    "EXOMONAD_E2E_INTERRUPT_ACTION",
];

/// Render the `env -u ...` guard and the assignment block for the harness-only
/// interruption variables.
///
/// The guard is needed because the tmux server's inherited environment can
/// still hold an earlier boundary value, and `std::env::var` reads the last
/// duplicate. The assignment block starts with a space because
/// `agent_configuration_environment` starts with a space but does not end with
/// one; without it the first assignment would merge into the preceding
/// fingerprint value.
fn interrupt_env_block(interrupt: &[(&str, String)]) -> (String, String) {
    if interrupt.is_empty() {
        return (String::new(), String::new());
    }
    let assignments = interrupt
        .iter()
        .map(|(name, value)| format!("{name}={} ", shell_escape::escape(value.as_str().into())))
        .collect::<String>();
    let guard = E2E_INTERRUPT_ENV_NAMES
        .iter()
        .map(|name| format!("-u {name} "))
        .fold("env ".to_string(), |mut guard, clear| {
            guard.push_str(&clear);
            guard
        });
    (guard, format!(" {assignments}"))
}

fn root_has_approved_ordered_recovery(value: &Value) -> bool {
    let Some(slices) = value.get("slices").and_then(Value::as_object) else {
        return false;
    };
    let Some(gates) = value.get("gates").and_then(Value::as_array) else {
        return false;
    };

    gates.iter().any(|gate| {
        let approved = gate.get("status").and_then(Value::as_str) == Some("approved");
        let child_name = gate
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| name.strip_prefix("tl-ordered-child-recovery-"));
        approved
            && child_name.is_some_and(|child_name| {
                slices
                    .get(child_name)
                    .and_then(|slice| slice.get("status"))
                    .and_then(Value::as_str)
                    == Some("failed")
            })
    })
}

fn root_tl_needs_resume(project_dir: &Path, continue_mode: bool) -> Result<bool> {
    let run_path = project_dir.join(".exo/tl-loop/root/run.json");
    if !run_path.exists() {
        return Ok(true);
    }
    let payload = std::fs::read_to_string(&run_path)
        .with_context(|| format!("failed to read {}", run_path.display()))?;
    let value: Value = serde_json::from_str(&payload)
        .with_context(|| format!("invalid TL checkpoint {}", run_path.display()))?;
    let phase = value
        .pointer("/fsm/phase")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unsupported TL checkpoint {}: missing string /fsm/phase",
                run_path.display()
            )
        })?;
    match phase {
        "tl_done" => Ok(false),
        // `--continue` always launches a fresh recovery invocation for a failed
        // root. The controller replays retained evidence and derives the current
        // verdict; it does not treat the previous TLFailed label as authority.
        "tl_failed" => Ok(continue_mode || root_has_approved_ordered_recovery(&value)),
        "tl_planning" | "tl_dispatching" | "tl_running" | "tl_waiting" | "tl_merging"
        | "tl_all_merged" | "tl_pr_filed" | "tl_finalizing" | "tl_parked" => Ok(true),
        other => Err(anyhow::anyhow!(
            "unsupported TL checkpoint {}: unknown phase '{other}'",
            run_path.display()
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StartupCheckpoint {
    Missing,
    Nonterminal {
        phase: String,
    },
    TerminalOrParked {
        phase: String,
        pending_gates: Vec<String>,
        dispatch_errors: Vec<(String, String)>,
    },
}

fn read_startup_checkpoint(project_dir: &Path) -> Result<StartupCheckpoint> {
    let run_path = project_dir.join(".exo/tl-loop/root/run.json");
    if !run_path.exists() {
        return Ok(StartupCheckpoint::Missing);
    }
    let payload = std::fs::read_to_string(&run_path)
        .with_context(|| format!("failed to read {}", run_path.display()))?;
    let value: Value = serde_json::from_str(&payload)
        .with_context(|| format!("invalid TL checkpoint {}", run_path.display()))?;
    let phase = value
        .pointer("/fsm/phase")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unsupported TL checkpoint {}: missing string /fsm/phase",
                run_path.display()
            )
        })?;
    let pending_gates = value
        .get("gates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|gate| gate.get("status").and_then(Value::as_str) == Some("pending"))
        .filter_map(|gate| {
            gate.get("name")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect::<Vec<_>>();
    let dispatch_errors = value
        .get("slices")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|slices| slices.iter())
        .filter_map(|(slice_id, slice)| {
            slice
                .get("dispatch_error")
                .and_then(Value::as_str)
                .filter(|error| !error.is_empty())
                .map(|error| (slice_id.clone(), error.to_string()))
        })
        .collect::<Vec<_>>();
    if matches!(phase, "tl_done" | "tl_failed") {
        return Ok(StartupCheckpoint::TerminalOrParked {
            phase: phase.to_string(),
            pending_gates,
            dispatch_errors,
        });
    }
    Ok(StartupCheckpoint::Nonterminal {
        phase: phase.to_string(),
    })
}

fn pending_gate_names(project_dir: &Path) -> Result<Option<Vec<String>>> {
    match read_startup_checkpoint(project_dir)? {
        StartupCheckpoint::TerminalOrParked { pending_gates, .. } if !pending_gates.is_empty() => {
            Ok(Some(pending_gates))
        }
        _ => Ok(None),
    }
}

fn ensure_recreate_allowed(project_dir: &Path, allow_pending_gate: bool) -> Result<()> {
    if allow_pending_gate {
        return Ok(());
    }
    if let Some(gates) = pending_gate_names(project_dir)? {
        anyhow::bail!(
            "refusing --recreate: unanswered human gate(s) {} would be archived; pass --allow-pending-gate to override",
            gates.join(", ")
        );
    }
    Ok(())
}

fn startup_checkpoint_message(checkpoint: &StartupCheckpoint) -> Option<String> {
    let StartupCheckpoint::TerminalOrParked {
        phase,
        pending_gates,
        dispatch_errors,
    } = checkpoint
    else {
        return None;
    };
    let mut message = format!("TL controller completed with durable checkpoint phase={phase}.");
    for gate in pending_gates {
        message.push_str(&format!(
            "\nHuman gate pending: {gate}. Answer with `python3 -m tl_loop gate --run-id root --name {gate} --approve|--reject`."
        ));
    }
    for (slice_id, error) in dispatch_errors {
        message.push_str(&format!("\nSlice {slice_id} dispatch_error: {error}"));
    }
    Some(message)
}

fn record_startup_checkpoint_classification(
    project_dir: &Path,
    checkpoint: &StartupCheckpoint,
) -> Result<()> {
    let Some(message) = startup_checkpoint_message(checkpoint) else {
        return Ok(());
    };
    let StartupCheckpoint::TerminalOrParked {
        phase,
        pending_gates,
        ..
    } = checkpoint
    else {
        unreachable!();
    };
    let path = project_dir.join(".exo/tl-loop/root/startup-classification.json");
    let parent = path
        .parent()
        .context("startup classification has no parent")?;
    std::fs::create_dir_all(parent)?;
    let payload = serde_json::json!({
        "classification": "terminal_or_parked",
        "phase": phase,
        "pending_gates": pending_gates,
        "message": message,
        "recorded_at": current_time_millis() as f64 / 1000.0,
    });
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_string_pretty(&payload)?)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn archive_controller_exit_reason(project_dir: &Path) -> Result<Option<PathBuf>> {
    let source = controller_exit_path(project_dir);
    if !source.exists() {
        return Ok(None);
    }
    let parent = source
        .parent()
        .context("controller exit marker has no parent directory")?;
    let stamp = current_time_millis();
    let mut suffix = 0u32;
    loop {
        let name = if suffix == 0 {
            format!("controller-exit-{stamp}.json")
        } else {
            format!("controller-exit-{stamp}-{suffix}.json")
        };
        let archive = parent.join(name);
        if archive.exists() {
            suffix = suffix
                .checked_add(1)
                .context("too many controller exit marker collisions")?;
            continue;
        }
        std::fs::rename(&source, &archive).with_context(|| {
            format!(
                "failed to archive controller exit marker {}",
                source.display()
            )
        })?;
        return Ok(Some(archive));
    }
}

pub(super) async fn server_socket_is_healthy(project_dir: &Path) -> bool {
    let socket_path = project_dir.join(".exo/server.sock");
    if !socket_path.exists() {
        return false;
    }
    uds_client::ServerClient::new(socket_path)
        .is_healthy()
        .await
}

/// Structured refusal for an init/server configuration disagreement.
///
/// `NotAccepted` is distinct from a role/model conflict: the values may be
/// individually valid while the running server still accepts a different
/// snapshot. `Unavailable` means the server could not prove its snapshot, so
/// init must not release a controller on an unaccepted configuration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RoleConfigurationPreflightError {
    #[error(
        "role configuration not accepted by the running server (kind=role_configuration_not_accepted): init resolved {expected} but the server accepts {received}; restart `exomonad serve` with the same role flags, or restore the configured role values, then rerun `exomonad init --continue`. No controller was released and no worker was touched"
    )]
    NotAccepted { expected: String, received: String },
    #[error(
        "the running server did not expose its accepted role configuration (kind=role_configuration_unavailable): {reason}; restart `exomonad serve` and rerun `exomonad init --continue`. No controller was released"
    )]
    Unavailable { reason: String },
}

impl RoleConfigurationPreflightError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotAccepted { .. } => "role_configuration_not_accepted",
            Self::Unavailable { .. } => "role_configuration_unavailable",
        }
    }
}

/// Proof-carrying handoff from the one server preflight to controller release.
///
/// The private field makes this type impossible to construct outside this
/// module, so `launch_tl_recovery` cannot be called on a configuration the
/// running server has not accepted. Removing either call site's preflight
/// therefore fails to compile instead of silently releasing a controller.
mod accepted_role_configuration {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AcceptedRoleConfiguration {
        identity: String,
    }

    impl AcceptedRoleConfiguration {
        pub fn identity(&self) -> &str {
            &self.identity
        }
    }

    /// Compare init's resolved effective role configuration with the identity
    /// the running server accepted. This runs before any controller release so
    /// a genuine override, a stale server, or a lost acceptance cannot turn
    /// into a late opaque launch rejection.
    pub async fn ensure_server_accepts_role_configuration(
        project_dir: &Path,
        config: &Config,
    ) -> Result<AcceptedRoleConfiguration> {
        let expected = config.routing_configuration_fingerprint();
        let init_provenance = config.routing_configuration_provenance();
        let client = uds_client::ServerClient::new(project_dir.join(".exo/server.sock"));
        let health = client.health_info().await.map_err(|error| {
            RoleConfigurationPreflightError::Unavailable {
                reason: format!("health request failed: {error}"),
            }
        })?;
        let accepted_identity = compare_role_configuration_identities(
            expected.clone(),
            health
                .role_route_configuration
                .as_ref()
                .map(|accepted| accepted.identity.clone()),
        )?;
        let server_provenance = health
            .role_route_configuration
            .map(|accepted| accepted.provenance)
            .unwrap_or(serde_json::Value::Null);
        info!(
            identity = %accepted_identity,
            provenance = %serde_json::to_string(&init_provenance)?,
            server_provenance = %server_provenance,
            "init agrees with the running server's accepted role configuration"
        );
        Ok(AcceptedRoleConfiguration {
            identity: accepted_identity,
        })
    }

    /// Test-only proof for the release-guard unit tests below; the production
    /// call sites must obtain their proof from the real preflight.
    #[cfg(test)]
    pub fn accepted_role_configuration_for_unit_test(identity: &str) -> AcceptedRoleConfiguration {
        AcceptedRoleConfiguration {
            identity: identity.to_string(),
        }
    }
}

#[cfg(test)]
use accepted_role_configuration::accepted_role_configuration_for_unit_test;
use accepted_role_configuration::{
    ensure_server_accepts_role_configuration, AcceptedRoleConfiguration,
};

/// The single acceptance rule shared by the server preflight and its unit
/// tests. An absent identity is a refusal, never a wildcard.
fn compare_role_configuration_identities(
    expected: String,
    observed: Option<String>,
) -> Result<String> {
    let Some(observed) = observed else {
        let error = RoleConfigurationPreflightError::Unavailable {
            reason: "the health response has no role_route_configuration identity".to_string(),
        };
        warn!(kind = error.kind(), reason = %error, "role configuration preflight refused");
        return Err(error.into());
    };
    if observed != expected {
        warn!(
            kind = "role_configuration_not_accepted",
            expected = %expected,
            received = %observed,
            "init and the running server disagree on the accepted role configuration"
        );
        return Err(RoleConfigurationPreflightError::NotAccepted {
            expected,
            received: observed,
        }
        .into());
    }
    Ok(observed)
}

async fn launch_server_recovery(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    shell: &str,
    session: &str,
    config: &Config,
    verbose: bool,
) -> Result<()> {
    prepare_server_socket_for_start(project_dir)?;
    let server_window = ipc
        .new_window(
            "Server",
            project_dir,
            shell,
            &server_command(session, config, verbose)?,
        )
        .await?;
    ipc.set_window_remain_on_exit(&server_window, true).await?;
    let routing = exomonad_core::domain::RoutingInfo::window(server_window.clone());
    wait_for_server_startup(
        project_dir,
        ServerProcessProbe::Window(&routing),
        ipc,
        &server_window,
    )
    .await?;
    report_observability_health(project_dir);
    Ok(())
}

/// Whether the startup wait can observe `exomonad serve` exiting directly.
///
/// The two ways `init` starts the server do not agree on whether tmux watches
/// the server or the shell around it, and only the first can report an exit
/// without consulting the server's artifacts.
enum ServerProcessProbe<'a> {
    /// The window's own process is `serve`, so a dead window is a dead server.
    /// `remain-on-exit` keeps that window addressable after it exits, which is
    /// what makes its captured output readable as the failure reason.
    Window(&'a exomonad_core::domain::RoutingInfo),
    /// The window runs a shell that `serve` was typed into, so the window's
    /// liveness tracks the shell and says nothing about the server. The pid
    /// record `serve` leaves behind carries the signal instead.
    ShellOnly,
}

impl ServerProcessProbe<'_> {
    fn routing(&self) -> Option<&exomonad_core::domain::RoutingInfo> {
        match self {
            Self::Window(routing) => Some(routing),
            Self::ShellOnly => None,
        }
    }
}

/// Wait for the server to be ready, reporting the window's output on failure.
///
/// `serve` reaps its socket when it exits and keeps its pid record, so a failed
/// start leaves the record that says so. Where the window watches `serve`
/// directly its exit is a second, independent signal; the window's retained
/// output is what carries the reason in either case.
async fn wait_for_server_startup(
    project_dir: &Path,
    probe: ServerProcessProbe<'_>,
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    window: &exomonad_core::services::tmux_ipc::WindowId,
) -> Result<()> {
    match wait_for_server_socket(project_dir).await {
        Ok(()) => Ok(()),
        Err(error) => Err(server_startup_error_with_pane_output(
            ipc,
            window,
            server_startup_reason(ipc, probe, error).await,
        )
        .await),
    }
}

/// Name what stopped the server, preferring what the wait already established.
///
/// The wait stops on a server that has exited, so the pane is only consulted to
/// recover the reason it exited. Where the window watches `serve` directly, that
/// window also says whether the server is still running, which distinguishes a
/// server that failed from a server that came up and then went unhealthy.
async fn server_startup_reason(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    probe: ServerProcessProbe<'_>,
    error: anyhow::Error,
) -> anyhow::Error {
    let Some(routing) = probe.routing() else {
        return error;
    };
    match ipc.routing_target_process_alive(routing).await {
        Ok(false) => {
            anyhow::anyhow!("exomonad serve exited before the server became healthy ({error})")
        }
        Ok(true) | Err(_) => error,
    }
}

async fn capture_or_warn(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    target: &str,
) -> Option<String> {
    match ipc.capture_pane(target).await {
        Ok(output) => Some(output),
        Err(error) => {
            warn!(%error, "Could not capture the Server window output");
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ControllerStartupPhase {
    Requested,
    TargetCreated,
    StateReconciled,
    Released,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ControllerStartupIntent {
    schema_version: u32,
    controller_epoch: String,
    #[serde(default)]
    previous_controller_epoch: Option<String>,
    tmux_session: String,
    tmux_server_pid: u32,
    tmux_server_start_ticks: u64,
    continue_mode: bool,
    root_run_id: Option<String>,
    target: Option<ControllerPaneTarget>,
    phase: ControllerStartupPhase,
}

impl ControllerStartupIntent {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.schema_version == 1
                && !self.controller_epoch.trim().is_empty()
                && self
                    .controller_epoch
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !self.tmux_session.trim().is_empty()
                && self.tmux_server_pid > 0
                && self.tmux_server_start_ticks > 0,
            "controller startup intent is incomplete or unsupported"
        );
        if let Some(previous) = self.previous_controller_epoch.as_deref() {
            anyhow::ensure!(
                !previous.trim().is_empty()
                    && previous
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-')
                    && previous != self.controller_epoch,
                "previous controller epoch is malformed or duplicates the new epoch"
            );
        }
        if self.continue_mode {
            anyhow::ensure!(
                self.root_run_id
                    .as_deref()
                    .is_some_and(|run_id| !run_id.trim().is_empty()),
                "continued controller startup has no accepted root RunStore identity"
            );
        }
        if let Some(run_id) = self.root_run_id.as_deref() {
            anyhow::ensure!(
                !run_id.trim().is_empty(),
                "controller startup RunStore identity is empty"
            );
        }
        match (&self.target, self.phase) {
            (None, ControllerStartupPhase::Requested) => {}
            (Some(target), ControllerStartupPhase::TargetCreated)
            | (Some(target), ControllerStartupPhase::StateReconciled)
            | (Some(target), ControllerStartupPhase::Released) => {
                target.validate()?;
                anyhow::ensure!(
                    target.controller_epoch == self.controller_epoch
                        && target.tmux_session == self.tmux_session
                        && target.tmux_server_pid == self.tmux_server_pid
                        && target.tmux_server_start_ticks == self.tmux_server_start_ticks,
                    "controller startup target conflicts with its durable session, epoch, or server identity"
                );
            }
            _ => anyhow::bail!("controller startup phase and target evidence disagree"),
        }
        Ok(())
    }
}

fn controller_startup_intent_path(project_dir: &Path) -> PathBuf {
    project_dir.join(CONTROLLER_STARTUP_INTENT_RELATIVE_PATH)
}

fn controller_start_release_path(project_dir: &Path, epoch: &str) -> PathBuf {
    project_dir
        .join(".exo/tl-loop/root/controller-startup")
        .join(format!("{epoch}.release"))
}

fn persist_controller_startup_intent(
    project_dir: &Path,
    intent: &ControllerStartupIntent,
) -> Result<()> {
    intent.validate()?;
    let path = controller_startup_intent_path(project_dir);
    let parent = path
        .parent()
        .context("controller startup intent path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("tmp");
    let bytes = serde_json::to_vec_pretty(intent)?;
    let mut file = std::fs::File::create(&temporary)
        .with_context(|| format!("create controller startup intent {}", temporary.display()))?;
    use std::io::Write as _;
    file.write_all(&bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, &path)
        .with_context(|| format!("replace controller startup intent {}", path.display()))?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn read_controller_startup_intent(project_dir: &Path) -> Result<Option<ControllerStartupIntent>> {
    let path = controller_startup_intent_path(project_dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let intent: ControllerStartupIntent = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse controller startup intent {}", path.display()))?;
    intent.validate()?;
    Ok(Some(intent))
}

async fn locate_controller_target_by_epoch(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    epoch: &str,
) -> Result<Option<ControllerPaneTarget>> {
    let mut matches = Vec::new();
    for pane in ipc
        .pane_snapshots()
        .await?
        .into_iter()
        .filter(|pane| !pane.dead)
    {
        let observed = match exomonad_core::services::tmux_ipc::process_environment_variable(
            pane.pid,
            "EXOMONAD_CONTROLLER_EPOCH",
        ) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "inspect managed pane {} for controller startup recovery",
                        pane.pane_id
                    )
                });
            }
        };
        if observed.as_deref() == Some(epoch) {
            matches.push(
                capture_controller_pane_target(ipc, epoch, pane.window_id, pane.pane_id).await?,
            );
        }
    }
    if matches.len() > 1 {
        anyhow::bail!("multiple managed panes claim the same controller startup epoch");
    }
    Ok(matches.pop())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InterruptedControllerStartup {
    None,
    Resumed,
    TargetStopped {
        original_continue_mode: bool,
        root_run_id: Option<String>,
    },
}

fn interrupted_startup_continue_mode(
    startup: &InterruptedControllerStartup,
    requested_continue_mode: bool,
) -> bool {
    match startup {
        InterruptedControllerStartup::TargetStopped {
            original_continue_mode: false,
            root_run_id: None,
        } => false,
        _ => requested_continue_mode,
    }
}

async fn reconcile_interrupted_controller_startup(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
) -> Result<InterruptedControllerStartup> {
    reconcile_interrupted_controller_startup_with_archive(
        ipc,
        project_dir,
        filesystem_workspace_shutdown_archive,
    )
    .await
}

async fn reconcile_interrupted_controller_startup_with_archive<A>(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    archive: A,
) -> Result<InterruptedControllerStartup>
where
    A: FnOnce(&Path, &ValidatedWorkspaceShutdownHandoff, &str, &str) -> Result<()>,
{
    let Some(mut intent) = read_controller_startup_intent(project_dir)? else {
        return Ok(InterruptedControllerStartup::None);
    };
    if intent.tmux_session != ipc.session_name() {
        anyhow::bail!("interrupted controller startup belongs to another tmux session");
    }
    ensure_controller_epoch_for_startup(project_dir, &intent)?;
    let server = ipc.server_identity().await?;
    if server.pid != intent.tmux_server_pid || server.start_ticks != intent.tmux_server_start_ticks
    {
        anyhow::bail!(
            "tmux server changed during controller startup; target recovery is uncertain"
        );
    }
    if intent.target.is_none() {
        intent.target = locate_controller_target_by_epoch(ipc, &intent.controller_epoch).await?;
        if let Some(target) = intent.target.as_ref() {
            intent.phase = ControllerStartupPhase::TargetCreated;
            persist_controller_startup_intent(project_dir, &intent)?;
            if intent.root_run_id.is_none() {
                intent.root_run_id = read_optional_root_run_id(project_dir)?;
            }
            if let Some(run_id) = intent.root_run_id.as_ref() {
                let ownership = target.with_run_id(run_id.clone());
                persist_pending_controller_ownership(project_dir, &ownership).await?;
            }
            persist_controller_startup_intent(project_dir, &intent)?;
        }
    }
    let Some(target) = intent.target.as_ref() else {
        let original_continue_mode = intent.continue_mode;
        let root_run_id = intent
            .root_run_id
            .clone()
            .or(read_optional_root_run_id(project_dir)?);
        clear_pending_controller_ownership(project_dir, &intent.controller_epoch).await?;
        clear_controller_startup_intent(project_dir, &intent.controller_epoch)?;
        return Ok(InterruptedControllerStartup::TargetStopped {
            original_continue_mode,
            root_run_id,
        });
    };
    if !controller_pane_target_is_live(project_dir, ipc, target).await? {
        let snapshot = ipc
            .pane_snapshot(&target.tmux_session, &target.window_id, &target.pane_id)
            .await?;
        if snapshot.as_ref().is_some_and(|pane| pane.dead) {
            ipc.kill_pane(&target.pane_id).await?;
        }
        let root_run_id = intent
            .root_run_id
            .clone()
            .or(read_optional_root_run_id(project_dir)?);
        if let Some(run_id) = root_run_id.as_ref() {
            let ownership = target.with_run_id(run_id.clone());
            persist_controller_ownership(project_dir, &ownership).await?;
        }
        clear_pending_controller_ownership(project_dir, &intent.controller_epoch).await?;
        // The stopped target is now recorded as the committed controller for
        // this epoch. Leaving the startup fence behind would make every retry
        // re-enter target recovery forever.
        clear_controller_startup_intent(project_dir, &intent.controller_epoch)?;
        return Ok(InterruptedControllerStartup::TargetStopped {
            original_continue_mode: intent.continue_mode,
            root_run_id,
        });
    }
    let workspace_shutdown_handoff = if intent.continue_mode {
        let run_id = intent
            .root_run_id
            .clone()
            .context("continued root startup has no accepted RunStore identity")?;
        let handoff = validate_completed_workspace_shutdown_handoff(
            ipc,
            project_dir,
            &run_id,
            &intent.controller_epoch,
        )
        .await?;
        let pending = target.with_run_id(run_id);
        persist_pending_controller_ownership(project_dir, &pending).await?;
        let released =
            controller_start_release_path(project_dir, &intent.controller_epoch).exists();
        if !released {
            reconcile_continue_state_before_controller(project_dir, ipc, target).await?;
            intent.phase = ControllerStartupPhase::StateReconciled;
            persist_controller_startup_intent(project_dir, &intent)?;
            release_controller_start(project_dir, &intent.controller_epoch)?;
            intent.phase = ControllerStartupPhase::Released;
            persist_controller_startup_intent(project_dir, &intent)?;
        }
        handoff
    } else {
        None
    };
    wait_for_tl_controller_startup(ipc, project_dir, target, &intent.controller_epoch).await?;
    commit_controller_startup_handoff(
        ipc,
        project_dir,
        target,
        &intent.controller_epoch,
        workspace_shutdown_handoff.as_ref(),
        archive,
    )
    .await?;
    Ok(InterruptedControllerStartup::Resumed)
}

fn release_controller_start(project_dir: &Path, epoch: &str) -> Result<()> {
    let path = controller_start_release_path(project_dir, epoch);
    let parent = path
        .parent()
        .context("controller release path has no parent")?;
    std::fs::create_dir_all(parent)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => {
            file.sync_all()?;
            std::fs::File::open(parent)?.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("release controller {}", epoch)),
    }
    Ok(())
}

fn clear_controller_startup_intent(project_dir: &Path, epoch: &str) -> Result<()> {
    let path = controller_startup_intent_path(project_dir);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let intent: ControllerStartupIntent = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse controller startup intent {}", path.display()))?;
            if intent.controller_epoch != epoch {
                anyhow::bail!("controller startup intent changed before completion");
            }
            std::fs::remove_file(&path)
                .with_context(|| format!("remove controller startup intent {}", path.display()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    }
    let release = controller_start_release_path(project_dir, epoch);
    match std::fs::remove_file(&release) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("remove {}", release.display())),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn launch_tl_recovery(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    shell: &str,
    tl_loop_root: &Path,
    config: &Config,
    accepted_role_configuration: &AcceptedRoleConfiguration,
    controller_plan_digest: Option<&str>,
    continue_mode: bool,
) -> Result<()> {
    debug!(
        identity = accepted_role_configuration.identity(),
        "releasing controller on the server-accepted role configuration"
    );
    if let Some(expected_digest) = controller_plan_digest {
        ensure_snapshot_digest_matches(project_dir, expected_digest)?;
    }
    let previous_controller_epoch = read_controller_epoch_state(project_dir)?;
    let controller_epoch = allocate_controller_epoch();
    let root_run_id = if continue_mode {
        Some(read_root_run_id(project_dir)?)
    } else {
        None
    };
    // The shutdown handoff is validated before the epoch marker, the startup
    // fence, or the controller pane exist, so a rejected handoff cannot leave a
    // released controller behind.
    let workspace_shutdown_handoff = match root_run_id.as_deref() {
        Some(run_id) if continue_mode => {
            validate_completed_workspace_shutdown_handoff(
                ipc,
                project_dir,
                run_id,
                &controller_epoch,
            )
            .await?
        }
        _ => None,
    };
    let server = ipc.server_identity().await?;
    let mut startup_intent = ControllerStartupIntent {
        schema_version: 1,
        controller_epoch: controller_epoch.clone(),
        previous_controller_epoch,
        tmux_session: ipc.session_name().to_owned(),
        tmux_server_pid: server.pid,
        tmux_server_start_ticks: server.start_ticks,
        continue_mode,
        root_run_id,
        target: None,
        phase: ControllerStartupPhase::Requested,
    };
    persist_controller_startup_intent(project_dir, &startup_intent)?;
    prepare_controller_spawn_for_epoch(project_dir, &controller_epoch)?;
    let command = tl_loop_command(
        project_dir,
        tl_loop_root,
        &TlLoopTimeouts::from(config),
        controller_plan_digest,
    );
    let command = if continue_mode {
        gate_controller_start(
            &command,
            &controller_start_release_path(project_dir, &controller_epoch),
        )
    } else {
        command
    };
    let command = match config.shell_command.as_ref() {
        Some(shell_command) => {
            format!("{} -c \"{}\"", shell_command, command.replace('"', "\\\""))
        }
        None => command,
    };
    let target_ids = ipc
        .new_window_with_environment(
            "TL",
            project_dir,
            shell,
            &command,
            &[("EXOMONAD_CONTROLLER_EPOCH", &controller_epoch)],
        )
        .await?;
    let tl_window = target_ids.window_id.clone();
    ipc.set_window_remain_on_exit(&tl_window, true).await?;
    let target = capture_controller_pane_target(
        ipc,
        &controller_epoch,
        target_ids.window_id,
        target_ids.pane_id,
    )
    .await?;
    startup_intent.target = Some(target.clone());
    startup_intent.phase = ControllerStartupPhase::TargetCreated;
    persist_controller_startup_intent(project_dir, &startup_intent)?;
    if continue_mode {
        let pending = target.with_run_id(
            startup_intent
                .root_run_id
                .clone()
                .context("continued root RunStore identity disappeared")?,
        );
        persist_pending_controller_ownership(project_dir, &pending).await?;
        if let Err(error) =
            reconcile_continue_state_before_controller(project_dir, ipc, &target).await
        {
            return Err(error).context(
                "continuation preflight remains recoverable in the exact gated controller pane",
            );
        }
        startup_intent.phase = ControllerStartupPhase::StateReconciled;
        persist_controller_startup_intent(project_dir, &startup_intent)?;
        release_controller_start(project_dir, &controller_epoch)?;
        startup_intent.phase = ControllerStartupPhase::Released;
        persist_controller_startup_intent(project_dir, &startup_intent)?;
    }
    let startup =
        wait_for_tl_controller_startup(ipc, project_dir, &target, &controller_epoch).await;
    if startup.is_ok() {
        commit_controller_startup_handoff(
            ipc,
            project_dir,
            &target,
            &controller_epoch,
            workspace_shutdown_handoff.as_ref(),
            filesystem_workspace_shutdown_archive,
        )
        .await?;
    }
    startup
}

fn gate_controller_start(command: &str, release_path: &Path) -> String {
    let release = shell_escape::escape(release_path.display().to_string().into());
    format!("while [ ! -f {release} ]; do sleep 0.1; done; {command}")
}

async fn reconcile_continue_state_before_controller(
    project_dir: &Path,
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    controller_target: &ControllerPaneTarget,
) -> Result<()> {
    let socket_path = project_dir.join(".exo/server.sock");
    let repaired = repair_ordered_sub_tl_invocations(
        project_dir,
        &socket_path,
        &controller_target.window_id,
        &controller_target.pane_id,
    )
    .await?;
    let (preserved, recreated) = reconcile_agent_continuations(project_dir).await?;
    let target = read_controller_target_for_routing(project_dir).await?;
    if !controller_ownership_is_live(project_dir, ipc, &target).await? {
        anyhow::bail!("pending root controller pane stopped before startup handoff completed");
    }
    info!(
        repaired,
        preserved, recreated, "Reconciled agent provenance before TL controller startup"
    );
    Ok(())
}

const WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE: &str =
    "workspace shutdown handoff is incomplete or belongs to another root scope";
const WORKSPACE_SHUTDOWN_ARCHIVE_CONFLICT_MESSAGE: &str =
    "workspace shutdown archive conflicts with its active intent";
const WORKSPACE_SHUTDOWN_ARCHIVE_RELATIVE_DIR: &str = ".exo/controller-lifecycle/archive";
const WORKSPACE_SHUTDOWN_ARCHIVE_EVIDENCE_SCHEMA_VERSION: u32 = 1;

/// A completed workspace-shutdown handoff that has been proven to belong to the
/// current root run and to describe an earlier controller lifetime. The
/// retained bytes are exactly what archival moves, so the archived record stays
/// byte-identical to the intent it replaces and the operation stays idempotent.
#[derive(Debug)]
struct ValidatedWorkspaceShutdownHandoff {
    intent: WorkspaceShutdownIntent,
    active_path: PathBuf,
    bytes: Vec<u8>,
}

fn workspace_shutdown_archive_path(archive_dir: &Path, operation_id: &str) -> PathBuf {
    archive_dir.join(format!("{operation_id}.json"))
}

async fn read_optional_controller_ownership(
    project_dir: &Path,
) -> Result<Option<ControllerPaneOwnership>> {
    match read_controller_ownership(project_dir).await {
        Ok(ownership) => Ok(Some(ownership)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("root controller ownership is malformed"),
    }
}

async fn read_optional_pending_controller_ownership(
    project_dir: &Path,
) -> Result<Option<ControllerPaneOwnership>> {
    let path = project_dir.join(ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH);
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let target: ControllerPaneOwnership = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse pending root controller target {}", path.display()))?;
    target.validate()?;
    Ok(Some(target))
}

/// Observe one recorded controller target without consulting the epoch marker.
/// The caller already knows who owns which epoch; this only answers whether the
/// exact recorded pane is still live on the exact recorded tmux server
/// lifetime. A different server lifetime means the recorded pane cannot be live
/// because numeric window/pane ids can be recycled by a fresh server.
async fn controller_target_is_live_on_recorded_server(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    target: &ControllerPaneOwnership,
) -> Result<bool> {
    target.validate()?;
    if target.tmux_session != ipc.session_name() {
        return Ok(false);
    }
    let server = ipc.server_identity().await?;
    if server.pid != target.tmux_server_pid || server.start_ticks != target.tmux_server_start_ticks
    {
        return Ok(false);
    }
    let Some(pane) = ipc
        .pane_snapshot(&target.tmux_session, &target.window_id, &target.pane_id)
        .await?
    else {
        return Ok(false);
    };
    Ok(!pane.dead && pane.pid == target.pane_pid)
}

/// Prove a durable workspace-shutdown handoff is complete, belongs to the run
/// this startup is continuing, describes an already-ended controller lifetime,
/// and can be archived. The tmux session name is recorded evidence, not
/// identity: a `--session` override must still be able to adopt the same run's
/// completed handoff.
///
/// Epoch scope: the handoff epoch is compared by equality (never by parsing or
/// ordering) against the epoch this startup is about to release, against any
/// pending target epoch, and against the epoch of a committed controller target
/// whose exact pane is still live on its recorded tmux server. It is
/// deliberately NOT compared with the latest epoch marker: a later failed
/// `init --continue` may have advanced that marker while the completed handoff
/// still names the earlier stopped lifetime, and a retry must adopt it. A
/// committed target that is no longer live is retained historical evidence of a
/// lifetime that already ended, including the very lifetime this handoff names
/// after a supported `shutdown --workspace`.
async fn validate_completed_workspace_shutdown_handoff(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    expected_run_id: &str,
    starting_controller_epoch: &str,
) -> Result<Option<ValidatedWorkspaceShutdownHandoff>> {
    let active_path = project_dir.join(WORKSPACE_SHUTDOWN_RELATIVE_PATH);
    let bytes = match std::fs::read(&active_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", active_path.display())),
    };
    let intent: WorkspaceShutdownIntent = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse workspace shutdown intent {}", active_path.display()))?;
    anyhow::ensure!(
        intent.schema_version == 1
            && intent.phase == WorkspaceShutdownPhase::Complete
            && intent.target.run_id == expected_run_id,
        WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE
    );
    anyhow::ensure!(
        intent.target.validate().is_ok(),
        WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE
    );
    anyhow::ensure!(
        !intent.operation_id.trim().is_empty()
            && intent
                .operation_id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '-'),
        "workspace shutdown operation ID is unsafe for archival"
    );
    // A conflicting archive is a validation failure, not a post-release
    // discovery: the same bytes may already be archived (idempotent) but a
    // different record under the same operation id can never be adopted.
    let archive = workspace_shutdown_archive_path(
        &project_dir.join(WORKSPACE_SHUTDOWN_ARCHIVE_RELATIVE_DIR),
        &intent.operation_id,
    );
    match std::fs::read(&archive) {
        Ok(retained) => anyhow::ensure!(
            retained == bytes,
            WORKSPACE_SHUTDOWN_ARCHIVE_CONFLICT_MESSAGE
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", archive.display()));
        }
    }
    // The handoff describes a controller lifetime that already ended. It can
    // never describe the controller this startup is about to release, and it
    // can never describe an uncommitted startup target.
    anyhow::ensure!(
        intent.target.controller_epoch != starting_controller_epoch,
        WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE
    );
    if let Some(pending) = read_optional_pending_controller_ownership(project_dir).await? {
        anyhow::ensure!(
            pending.controller_epoch != intent.target.controller_epoch,
            WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE
        );
    }
    if let Some(committed) = read_optional_controller_ownership(project_dir).await? {
        if committed.controller_epoch == intent.target.controller_epoch
            && controller_target_is_live_on_recorded_server(ipc, &committed).await?
        {
            anyhow::bail!(WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE);
        }
    }
    Ok(Some(ValidatedWorkspaceShutdownHandoff {
        intent,
        active_path,
        bytes,
    }))
}

/// Adjacent evidence for one archived handoff. It records the adopting session
/// and controller epoch without touching the archived bytes, so idempotence
/// keeps comparing the exact retained intent.
#[derive(Serialize)]
struct WorkspaceShutdownArchiveEvidence<'a> {
    schema_version: u32,
    operation_id: &'a str,
    run_id: &'a str,
    recorded_tmux_session: &'a str,
    adopting_tmux_session: &'a str,
    recorded_controller_epoch: &'a str,
    adopting_controller_epoch: &'a str,
    archived_at: u64,
}

fn workspace_shutdown_archive_evidence_path(archive_dir: &Path, operation_id: &str) -> PathBuf {
    archive_dir.join(format!("{operation_id}.evidence.json"))
}

fn write_workspace_shutdown_archive_evidence(
    archive_dir: &Path,
    handoff: &ValidatedWorkspaceShutdownHandoff,
    adopting_tmux_session: &str,
    adopting_controller_epoch: &str,
) -> Result<()> {
    let path =
        workspace_shutdown_archive_evidence_path(archive_dir, handoff.intent.operation_id.as_str());
    if path.exists() {
        // A previous attempt recorded this archive's adoption evidence; the
        // archived bytes are what prove identity, so leave it untouched.
        return Ok(());
    }
    let evidence = WorkspaceShutdownArchiveEvidence {
        schema_version: WORKSPACE_SHUTDOWN_ARCHIVE_EVIDENCE_SCHEMA_VERSION,
        operation_id: handoff.intent.operation_id.as_str(),
        run_id: handoff.intent.target.run_id.as_str(),
        recorded_tmux_session: handoff.intent.target.tmux_session.as_str(),
        adopting_tmux_session,
        recorded_controller_epoch: handoff.intent.target.controller_epoch.as_str(),
        adopting_controller_epoch,
        archived_at: (current_time_millis() / 1000) as u64,
    };
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(&evidence)?).with_context(|| {
        format!(
            "write workspace shutdown archive evidence {}",
            temporary.display()
        )
    })?;
    std::fs::rename(&temporary, &path).with_context(|| {
        format!(
            "record workspace shutdown archive evidence {}",
            path.display()
        )
    })?;
    Ok(())
}

/// Move one validated, completed handoff into the operation-keyed archive.
///
/// The archive is keyed by operation id and the retained bytes must match the
/// active intent exactly; a conflicting archive still fails. An existing
/// identical archive only removes the active intent, so a retried archival has
/// no duplicate effect.
fn filesystem_workspace_shutdown_archive(
    project_dir: &Path,
    handoff: &ValidatedWorkspaceShutdownHandoff,
    adopting_tmux_session: &str,
    adopting_controller_epoch: &str,
) -> Result<()> {
    let archive_dir = project_dir.join(WORKSPACE_SHUTDOWN_ARCHIVE_RELATIVE_DIR);
    std::fs::create_dir_all(&archive_dir)?;
    let archive = workspace_shutdown_archive_path(&archive_dir, &handoff.intent.operation_id);
    let archive_exists = archive.exists();
    if archive_exists {
        // Validation already proved this cannot conflict; keep the check so a
        // direct caller can never overwrite a different retained record.
        let retained = std::fs::read(&archive)?;
        if retained != handoff.bytes {
            anyhow::bail!(WORKSPACE_SHUTDOWN_ARCHIVE_CONFLICT_MESSAGE);
        }
    }
    write_workspace_shutdown_archive_evidence(
        &archive_dir,
        handoff,
        adopting_tmux_session,
        adopting_controller_epoch,
    )?;
    if archive_exists {
        std::fs::remove_file(&handoff.active_path)?;
    } else {
        std::fs::rename(&handoff.active_path, &archive).with_context(|| {
            format!(
                "archive completed workspace shutdown intent {}",
                handoff.active_path.display()
            )
        })?;
    }
    std::fs::File::open(&archive_dir)?.sync_all()?;
    Ok(())
}

/// Finish one controller startup exactly once: commit its ownership, archive a
/// validated workspace-shutdown handoff, then retire the pending target and
/// startup fence.
///
/// Every error after controller release leaves the pending target and startup
/// fence intact with the controller pane retained, which is the state
/// [`reconcile_interrupted_controller_startup`] re-adopts on `init --continue`.
async fn commit_controller_startup_handoff<A>(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    target: &ControllerPaneTarget,
    controller_epoch: &str,
    workspace_shutdown_handoff: Option<&ValidatedWorkspaceShutdownHandoff>,
    archive: A,
) -> Result<()>
where
    A: FnOnce(&Path, &ValidatedWorkspaceShutdownHandoff, &str, &str) -> Result<()>,
{
    let run_id = read_root_run_id(project_dir)?;
    let ownership = target.with_run_id(run_id);
    persist_controller_ownership(project_dir, &ownership).await?;
    if let Some(handoff) = workspace_shutdown_handoff {
        archive(
            project_dir,
            handoff,
            target.tmux_session.as_str(),
            controller_epoch,
        )
        .with_context(|| {
            "workspace shutdown handoff could not be archived after the controller committed; \
             the retained startup fence and pending target stay resumable for init --continue"
        })?;
    }
    clear_pending_controller_ownership(project_dir, controller_epoch).await?;
    clear_controller_startup_intent(project_dir, controller_epoch)?;
    ipc.set_window_remain_on_exit(&target.window_id, false)
        .await?;
    Ok(())
}

/// Serializes concurrent `exomonad init` invocations against the same
/// project so two processes never race between inspecting session health
/// and creating repair windows. The lock target need not exist; `FileLock`
/// only ever touches the sibling `.lock` path.
async fn acquire_init_lifecycle_lock_async(
    project_dir: &Path,
) -> Result<claude_teams_bridge::file_lock::FileLock> {
    let project_dir = project_dir.to_path_buf();
    tokio::task::spawn_blocking(move || acquire_init_lifecycle_lock(&project_dir))
        .await
        .context("init lifecycle lock task panicked")?
}

async fn acquire_plan_transition_lock_async(
    project_dir: &Path,
) -> Result<claude_teams_bridge::file_lock::FileLock> {
    let project_dir = project_dir.to_path_buf();
    tokio::task::spawn_blocking(move || acquire_plan_transition_lock(&project_dir))
        .await
        .context("plan transition lock task panicked")?
}

#[allow(clippy::too_many_arguments)]
async fn reconcile_existing_session(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    shell: &str,
    session: &str,
    config: &Config,
    tl_loop_root: &Path,
    verbose: bool,
    restart_tl: bool,
    controller_plan_digest: Option<&str>,
    continue_mode: bool,
) -> Result<()> {
    // Held for the whole inspect-then-create sequence below so a second
    // concurrent `init` cannot observe the same dead window and race to
    // create a duplicate repair window.
    let windows = ipc.list_windows().await?;
    let server_window = windows.iter().find(|window| window.window_name == "Server");
    let server_healthy = server_socket_is_healthy(project_dir).await;
    if !server_healthy {
        let server_alive = match server_window {
            Some(window) => {
                let routing = exomonad_core::domain::RoutingInfo::window(window.window_id.clone());
                ipc.routing_target_process_alive(&routing).await?
            }
            None => false,
        };
        if let (true, Some(window)) = (server_alive, server_window) {
            // The window watches `serve` directly, so its exit is observable.
            let routing = exomonad_core::domain::RoutingInfo::window(window.window_id.clone());
            wait_for_server_startup(
                project_dir,
                ServerProcessProbe::Window(&routing),
                ipc,
                &window.window_id,
            )
            .await?;
        } else {
            if let Some(window) = server_window {
                info!(window = %window.window_id, "Server window is dead, removing before recovery");
                ipc.kill_window(&window.window_id).await?;
            }
            launch_server_recovery(ipc, project_dir, shell, session, config, verbose).await?;
        }
    }

    // An existing same-build server is not enough: its accepted role
    // configuration must equal the one init just resolved before any
    // controller is kept, restarted, or released.
    let accepted_role_configuration =
        ensure_server_accepts_role_configuration(project_dir, config).await?;
    ensure_watcher_dashboard_window(ipc, project_dir, shell).await?;
    let interrupted_startup = reconcile_interrupted_controller_startup(ipc, project_dir).await?;
    if interrupted_startup == InterruptedControllerStartup::Resumed {
        return Ok(());
    }
    let root_needs_resume = root_tl_needs_resume(project_dir, continue_mode)?;
    let owner_path = project_dir.join(ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH);
    let mut ownership = match read_controller_ownership(project_dir).await {
        Ok(ownership) => Some(ownership),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(error) => return Err(error).context("root controller ownership is malformed"),
    };
    if ownership.as_ref().is_some_and(|target| {
        read_controller_epoch(project_dir).as_deref() != Some(target.controller_epoch.as_str())
    }) {
        if matches!(
            &interrupted_startup,
            InterruptedControllerStartup::TargetStopped { .. }
        ) && workspace_shutdown_phase(project_dir)? == Some(WorkspaceShutdownPhase::Complete)
        {
            ownership = None;
        } else {
            anyhow::bail!("root controller ownership does not match the current startup epoch; refusing target replacement");
        }
    }
    if ownership.is_none()
        && matches!(
            &interrupted_startup,
            InterruptedControllerStartup::TargetStopped { .. }
        )
        && (workspace_shutdown_phase(project_dir)? == Some(WorkspaceShutdownPhase::Complete)
            || !project_dir.join(".exo/tl-loop/root/run.json").is_file())
    {
        if !root_needs_resume {
            return Ok(());
        }
        let relaunch_continue_mode =
            interrupted_startup_continue_mode(&interrupted_startup, continue_mode);
        return launch_tl_recovery(
            ipc,
            project_dir,
            shell,
            tl_loop_root,
            config,
            &accepted_role_configuration,
            controller_plan_digest,
            relaunch_continue_mode,
        )
        .await;
    }
    let tl_alive = match ownership.as_ref() {
        Some(target) => {
            if target.tmux_session != session {
                anyhow::bail!(
                    "root controller ownership names another tmux session; refusing replacement"
                );
            }
            controller_ownership_is_live_for_startup(project_dir, ipc, target).await?
        }
        None => false,
    };
    if matches!(
        tl_window_recovery_action(restart_tl, tl_alive, root_needs_resume),
        TlWindowRecoveryAction::Keep
    ) {
        if continue_mode {
            let Some(target) = ownership.as_ref() else {
                info!(
                    path = %owner_path.display(),
                    "Keeping the existing session without retargeting an unowned legacy TL process"
                );
                return Ok(());
            };
            let socket_path = project_dir.join(".exo/server.sock");
            let repaired = repair_ordered_sub_tl_invocations(
                project_dir,
                &socket_path,
                &target.window_id,
                &target.pane_id,
            )
            .await?;
            let (preserved, recreated) = reconcile_agent_continuations(project_dir).await?;
            info!(
                repaired,
                preserved,
                recreated,
                "Reconciled continuation provenance for the existing TL window"
            );
        }
        return Ok(());
    }

    let Some(target) = ownership.as_ref() else {
        anyhow::bail!(
            "cannot replace or recover the TL controller: exact pane ownership is missing at {}; refusing to infer it from a window name or index",
            owner_path.display()
        );
    };
    info!(pane = %target.pane_id, restart_tl, "Reconciling exact root controller target before replacement");
    if workspace_shutdown_phase(project_dir)?
        .is_none_or(|phase| phase != WorkspaceShutdownPhase::Complete)
    {
        shutdown_and_restart_server(ipc, project_dir, shell, session, config, verbose).await?;
    } else if tl_alive {
        anyhow::bail!("workspace shutdown is already complete but the recorded root controller pane is live; refusing replacement");
    }

    launch_tl_recovery(
        ipc,
        project_dir,
        shell,
        tl_loop_root,
        config,
        &accepted_role_configuration,
        controller_plan_digest,
        continue_mode,
    )
    .await
}

fn workspace_shutdown_phase(project_dir: &Path) -> Result<Option<WorkspaceShutdownPhase>> {
    let path = project_dir.join(WORKSPACE_SHUTDOWN_RELATIVE_PATH);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let intent: WorkspaceShutdownIntent = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse workspace shutdown intent {}", path.display()))?;
    anyhow::ensure!(
        intent.schema_version == 1 && !intent.operation_id.trim().is_empty(),
        "workspace shutdown intent is malformed"
    );
    Ok(Some(intent.phase))
}

async fn shutdown_and_restart_server(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    shell: &str,
    session: &str,
    config: &Config,
    verbose: bool,
) -> Result<()> {
    let client = uds_client::ServerClient::new(project_dir.join(".exo/server.sock"));
    let result = client
        .post_json::<_, Value>("/shutdown/workspace", &serde_json::json!({}))
        .await;
    if let Err(error) = result {
        if workspace_shutdown_phase(project_dir)? != Some(WorkspaceShutdownPhase::Complete) {
            return Err(error).context("workspace controller shutdown handoff did not complete");
        }
    }
    if workspace_shutdown_phase(project_dir)? != Some(WorkspaceShutdownPhase::Complete) {
        anyhow::bail!("workspace controller shutdown did not reach its durable complete phase");
    }
    wait_for_server_socket_shutdown(project_dir).await?;
    if let Some(server) = ipc
        .list_windows()
        .await?
        .into_iter()
        .find(|window| window.window_name == "Server")
    {
        ipc.kill_window(&server.window_id).await?;
    }
    // Killing the window or completing the shutdown request does not mean the
    // old server process has released its pid record and socket yet. Starting
    // the replacement while the old pid is still alive leaves
    // `prepare_server_socket_for_start` believing a server owns the artifacts,
    // so the replacement can exit before it ever binds. Wait for the exact
    // recorded process to be gone before launching the new server.
    wait_for_server_process_exit(project_dir).await?;
    launch_server_recovery(ipc, project_dir, shell, session, config, verbose).await?;
    ensure_watcher_dashboard_window(ipc, project_dir, shell).await?;
    Ok(())
}

async fn wait_for_server_socket_shutdown(project_dir: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while server_socket_is_healthy(project_dir).await {
        if Instant::now() >= deadline {
            anyhow::bail!("server did not stop after the completed workspace controller shutdown");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Wait for the recorded server process to release its artifacts before a restart.
///
/// The socket can stop answering before the process has fully exited (and a
/// killed tmux window can leave the process finishing its own cleanup). Starting
/// a replacement in that window makes `prepare_server_socket_for_start` treat
/// the dying pid as a live owner and the replacement exits before binding.
async fn wait_for_server_process_exit(project_dir: &Path) -> Result<()> {
    let pid_path = project_dir.join(".exo/server.pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    while server_pid_is_alive(&pid_path) {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "recorded server process did not exit before the replacement server started"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

fn controller_exit_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/root/controller-exit.json")
}

fn controller_output_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/root/controller-output.log")
}

#[cfg(test)]
fn controller_exit_reason(project_dir: &Path) -> Option<String> {
    let payload = std::fs::read_to_string(controller_exit_path(project_dir)).ok()?;
    let value = serde_json::from_str::<Value>(&payload).ok()?;
    render_controller_exit_reason(&value)
}

fn controller_epoch_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo/tl-loop/root.controller-epoch")
}

fn read_root_run_id(project_dir: &Path) -> Result<String> {
    let path = project_dir.join(".exo/tl-loop/root/run.json");
    let bytes = std::fs::read(&path)
        .with_context(|| format!("read root controller RunStore {}", path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse root controller RunStore {}", path.display()))?;
    value
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|run_id| !run_id.trim().is_empty())
        .map(str::to_owned)
        .with_context(|| format!("root controller RunStore {} has no run_id", path.display()))
}

fn read_optional_root_run_id(project_dir: &Path) -> Result<Option<String>> {
    let path = project_dir.join(".exo/tl-loop/root/run.json");
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => read_root_run_id(project_dir).map(Some),
        Ok(_) => anyhow::bail!("root RunStore {} is not a regular file", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("inspect root RunStore {}", path.display()))
        }
    }
}

fn read_controller_epoch(project_dir: &Path) -> Option<String> {
    std::fs::read_to_string(controller_epoch_path(project_dir))
        .ok()
        .map(|epoch| epoch.trim().to_string())
        .filter(|epoch| !epoch.is_empty())
}

fn read_controller_epoch_state(project_dir: &Path) -> Result<Option<String>> {
    let path = controller_epoch_path(project_dir);
    match std::fs::read_to_string(&path) {
        Ok(epoch) => {
            let epoch = epoch.trim();
            anyhow::ensure!(!epoch.is_empty(), "controller epoch marker is empty");
            Ok(Some(epoch.to_owned()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("read controller epoch {}", path.display()))
        }
    }
}

fn ensure_controller_epoch_for_startup(
    project_dir: &Path,
    intent: &ControllerStartupIntent,
) -> Result<()> {
    let current_epoch = read_controller_epoch_state(project_dir)?;
    if current_epoch.as_deref() == Some(intent.controller_epoch.as_str()) {
        if intent.phase == ControllerStartupPhase::Requested && intent.target.is_none() {
            prepare_controller_spawn_for_epoch(project_dir, &intent.controller_epoch)?;
        }
        return Ok(());
    }
    if intent.phase == ControllerStartupPhase::Requested
        && intent.target.is_none()
        && current_epoch == intent.previous_controller_epoch
    {
        prepare_controller_spawn_for_epoch(project_dir, &intent.controller_epoch)?;
        return Ok(());
    }
    anyhow::bail!(
        "interrupted controller startup epoch conflicts with the current marker; refusing target recovery"
    )
}

fn render_controller_exit_reason(value: &Value) -> Option<String> {
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .map(ToString::to_string)?;
    let output = value
        .get("recent_output")
        .and_then(Value::as_str)
        .filter(|output| !output.is_empty());
    Some(match output {
        Some(output) => format!("{reason}; recent controller output: {output}"),
        None => reason,
    })
}

fn controller_exit_reason_for_attempt(
    project_dir: &Path,
    controller_epoch: &str,
) -> Result<Option<String>> {
    let path = controller_exit_path(project_dir);
    let payload = match std::fs::read_to_string(&path) {
        Ok(payload) => payload,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let value = match serde_json::from_str::<Value>(&payload) {
        Ok(value) => value,
        Err(error) => {
            if let Some(archive) = archive_controller_exit_reason(project_dir)? {
                info!(
                    archive = %archive.display(),
                    %error,
                    "Archived invalid controller exit marker before a new spawn attempt"
                );
            }
            return Ok(None);
        }
    };
    let marker_epoch = value.get("controller_epoch").and_then(Value::as_str);
    if marker_epoch != Some(controller_epoch) {
        if let Some(archive) = archive_controller_exit_reason(project_dir)? {
            info!(
                archive = %archive.display(),
                expected_epoch = controller_epoch,
                marker_epoch = ?marker_epoch,
                "Archived controller exit marker from an earlier spawn attempt"
            );
        }
        return Ok(None);
    }
    Ok(render_controller_exit_reason(&value))
}

#[cfg(test)]
fn clear_controller_exit_reason(project_dir: &Path) -> Result<()> {
    let path = controller_exit_path(project_dir);
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("failed to clear {}", path.display()))?;
    }
    Ok(())
}

fn allocate_controller_epoch() -> String {
    format!(
        "controller-{}-{}",
        current_time_millis(),
        std::process::id()
    )
}

fn write_controller_epoch(project_dir: &Path, epoch: &str) -> Result<()> {
    let marker = controller_epoch_path(project_dir);
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let temporary = marker.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)
        .with_context(|| format!("create controller epoch marker {}", temporary.display()))?;
    use std::io::Write as _;
    file.write_all(format!("{epoch}\n").as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temporary, &marker)
        .with_context(|| format!("replace controller epoch marker {}", marker.display()))?;
    if let Some(parent) = marker.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    info!(path = %marker.display(), %epoch, "Wrote new controller spawn epoch");
    Ok(())
}

#[cfg(test)]
fn prepare_controller_spawn(project_dir: &Path) -> Result<String> {
    let controller_epoch = allocate_controller_epoch();
    prepare_controller_spawn_for_epoch(project_dir, &controller_epoch)?;
    Ok(controller_epoch)
}

fn prepare_controller_spawn_for_epoch(project_dir: &Path, controller_epoch: &str) -> Result<()> {
    write_controller_epoch(project_dir, controller_epoch)?;
    // A marker without this epoch belongs to an older controller process. Archive it
    // before creating the new window so the first liveness poll cannot misattribute it.
    let _ = controller_exit_reason_for_attempt(project_dir, &controller_epoch)?;
    Ok(())
}

fn root_archive_path_at(project_dir: &Path, timestamp_ms: u128) -> Result<Option<PathBuf>> {
    let root_dir = project_dir.join(".exo/tl-loop/root");
    if !root_dir.exists() {
        return Ok(None);
    }
    let parent = root_dir
        .parent()
        .context("TL root checkpoint has no parent directory")?;
    let stem = format!("root.invalid-{timestamp_ms}");
    let mut suffix = 0u32;
    loop {
        let name = if suffix == 0 {
            stem.clone()
        } else {
            format!("{stem}-{suffix}")
        };
        let archive = parent.join(name);
        if archive.exists() {
            suffix = suffix
                .checked_add(1)
                .context("too many TL root checkpoint archive collisions")?;
            continue;
        }
        return Ok(Some(archive));
    }
}

#[cfg(test)]
fn archive_root_tl_run_at(project_dir: &Path, timestamp_ms: u128) -> Result<Option<PathBuf>> {
    let Some(archive) = root_archive_path_at(project_dir, timestamp_ms)? else {
        return Ok(None);
    };
    archive_root_tl_run_to(project_dir, &archive)?;
    Ok(Some(archive))
}

fn archive_root_tl_run_to(project_dir: &Path, archive: &Path) -> Result<()> {
    let root_dir = project_dir.join(".exo/tl-loop/root");
    if !root_dir.is_dir() {
        anyhow::bail!(
            "cannot recreate TL run: expected {} to be a directory",
            root_dir.display()
        );
    }
    match std::fs::rename(&root_dir, archive) {
        Ok(()) => {
            info!(
                source = %root_dir.display(),
                archive = %archive.display(),
                "Archived prior TL root checkpoint for a new run"
            );
            Ok(())
        }
        Err(error) if archive.exists() => anyhow::bail!(
            "failed to archive prior TL root checkpoint {}: archive {} already exists ({error})",
            root_dir.display(),
            archive.display()
        ),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to archive prior TL root checkpoint {}",
                root_dir.display()
            )
        }),
    }
}

#[cfg(test)]
fn record_controller_exit_reason(project_dir: &Path, reason: &str) -> Result<()> {
    let controller_epoch = read_controller_epoch(project_dir);
    record_controller_exit_reason_for_attempt(project_dir, reason, controller_epoch.as_deref())
}

fn record_controller_exit_reason_for_attempt(
    project_dir: &Path,
    reason: &str,
    controller_epoch: Option<&str>,
) -> Result<()> {
    let path = controller_exit_path(project_dir);
    if path.exists() {
        return Ok(());
    }
    let parent = path
        .parent()
        .context("controller exit path has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let mut payload = serde_json::json!({
        "reason": reason,
        "recorded_at": current_time_millis() as f64 / 1000.0,
        "source": "exomonad init",
    });
    if let Some(controller_epoch) = controller_epoch {
        payload["controller_epoch"] = Value::String(controller_epoch.to_string());
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_string(&payload)?)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

async fn wait_for_tl_controller_startup(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    target: &ControllerPaneTarget,
    controller_epoch: &str,
) -> Result<()> {
    let deadline = Instant::now() + TL_CONTROLLER_STARTUP_TIMEOUT;
    let mut observed_alive = false;

    loop {
        let process_alive = controller_pane_target_is_live(project_dir, ipc, target).await?;
        if process_alive {
            observed_alive = true;
        } else {
            match read_startup_checkpoint(project_dir) {
                Ok(checkpoint @ StartupCheckpoint::TerminalOrParked { .. }) => {
                    if let Some(message) = startup_checkpoint_message(&checkpoint) {
                        println!("{message}");
                        if let Err(error) =
                            record_startup_checkpoint_classification(project_dir, &checkpoint)
                        {
                            warn!(%error, "Failed to persist TL startup classification");
                        }
                        return Ok(());
                    }
                }
                Ok(StartupCheckpoint::Missing) => {
                    debug!(
                        project_dir = %project_dir.display(),
                        "No durable TL checkpoint found while classifying startup exit"
                    );
                }
                Ok(StartupCheckpoint::Nonterminal { phase }) => {
                    debug!(phase, "TL startup exited with a nonterminal checkpoint");
                }
                Err(error) => {
                    warn!(%error, "Failed to read TL startup checkpoint; retaining diagnostic");
                }
            }
            if let Some(reason) = controller_exit_reason_for_attempt(project_dir, controller_epoch)?
            {
                return tl_controller_startup_failure(
                    ipc,
                    project_dir,
                    &target.window_id,
                    controller_epoch,
                    reason,
                )
                .await;
            }
            if observed_alive {
                return tl_controller_startup_failure(
                    ipc,
                    project_dir,
                    &target.window_id,
                    controller_epoch,
                    format!(
                        "tmux controller pane {} exited before TL startup completed",
                        target.pane_id
                    ),
                )
                .await;
            }
        }

        if process_alive {
            if let Some(reason) = controller_exit_reason_for_attempt(project_dir, controller_epoch)?
            {
                return tl_controller_startup_failure(
                    ipc,
                    project_dir,
                    &target.window_id,
                    controller_epoch,
                    reason,
                )
                .await;
            }
        }

        if Instant::now() >= deadline {
            if observed_alive {
                return Ok(());
            }
            return tl_controller_startup_failure(
                ipc,
                project_dir,
                &target.window_id,
                controller_epoch,
                format!(
                    "tmux controller pane {} never became live during TL startup",
                    target.pane_id
                ),
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn tl_controller_startup_failure(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    project_dir: &Path,
    window_id: &exomonad_core::services::tmux_ipc::WindowId,
    controller_epoch: &str,
    fallback_reason: String,
) -> Result<()> {
    let reason = match controller_exit_reason_for_attempt(project_dir, controller_epoch)? {
        Some(reason) => reason,
        None => match ipc.capture_pane(window_id.as_str()).await {
            Ok(output) => startup_failure_with_pane_output(fallback_reason, &output),
            Err(error) => {
                format!("{fallback_reason}; unable to capture controller output: {error}")
            }
        },
    };
    if let Err(error) =
        record_controller_exit_reason_for_attempt(project_dir, &reason, Some(controller_epoch))
    {
        warn!(%error, "Failed to persist TL controller startup failure");
    }
    anyhow::bail!("TL controller failed during startup in tmux window {window_id}: {reason}");
}

/// Attach the Server window's own output to a server startup failure.
///
/// `serve` runs as a command inside the Server window's shell, so its exit
/// status and stderr land in that pane rather than in `init`. The pane is the
/// only place the actual reason -- a contended port, a missing plugin -- is
/// written down, so a failure reported without it is a failure the operator
/// still cannot act on.
async fn server_startup_error_with_pane_output(
    ipc: &exomonad_core::services::tmux_ipc::TmuxIpc,
    server_target: &exomonad_core::services::tmux_ipc::WindowId,
    error: anyhow::Error,
) -> anyhow::Error {
    let reason = format!("{error}; output of the Server window:");
    match capture_or_warn(ipc, server_target.as_str()).await {
        Some(output) => anyhow::anyhow!("{}", startup_failure_with_pane_output(reason, &output)),
        None => error,
    }
}

fn startup_failure_with_pane_output(fallback_reason: String, output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let tail = lines
        .into_iter()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();
    if tail.is_empty() {
        return format!("{fallback_reason}; controller produced no captured output");
    }
    let captured = tail.join(" | ");
    format!("{fallback_reason}; controller output: {captured}")
}

/// Run the init command: create or attach to tmux session.
// The CLI exposes these independent initialization options as separate flags.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    session_override: Option<String>,
    mode: SessionMode,
    allow_pending_gate: bool,
    confirm_recreate: bool,
    force_recreate: bool,
    recreate_dry_run: bool,
    openrouter: bool,
    worker: Option<String>,
    worker_model: Option<String>,
    worker_effort_level: Option<EffortLevel>,
    reviewer_effort_level: Option<EffortLevel>,
    reviewer: Option<String>,
    reviewer_model: Option<String>,
    reviewer_max_rounds: Option<u32>,
    verbose: bool,
    skip_preflight: bool,
    set_git_remote: Option<String>,
    reset_inbox: bool,
    import_legacy: Vec<PathBuf>,
    import_legacy_dry_run: bool,
    retire_stale_codex_root_config: bool,
) -> Result<()> {
    use exomonad_core::services::tmux_ipc::TmuxIpc;
    use exomonad_core::services::{resolve_role_context_path, AgentType, InboxStore};
    use std::io::{IsTerminal, Write};
    let cwd = std::env::current_dir()?;
    if reviewer_max_rounds == Some(0) {
        anyhow::bail!("--reviewer-max-rounds must be at least 1, got 0");
    }
    let config_path = cwd.join(".exo/config.toml");
    if !config_path.exists() {
        anyhow::bail!("No exomonad project found. Run `exomonad new` first.");
    }

    // Before any configuration, inbox, capability, plan, or orchestration side
    // effect: an older ExoMonad's project-root `.codex/config.toml` applies to
    // every Codex session opened in this project, not just to the agent it was
    // written for (chainlink #1145).
    exomonad_core::codex_stale_root_config::enforce(&cwd, retire_stale_codex_root_config)?;

    // Validate ExoMonad-owned runtime artifacts before any configuration,
    // inbox, capability, plan, or orchestration side effect.
    let mut config = Config::discover()?;
    validate_runtime_compatibility(&cwd)?;
    let tl_loop_root = tl_loop_package_root()?;
    let init_lifecycle_lock = acquire_init_lifecycle_lock_async(&cwd).await?;
    if !recreate_dry_run {
        match ensure_init_git_mutation_readiness(&cwd, INIT_GIT_READINESS_WAIT)? {
            InitGitReadiness::Clear => {}
            InitGitReadiness::Recovered(receipt) => info!(
                quarantine_file = %receipt.quarantine_file,
                proof_event_id = %receipt.proof_event_id,
                receipt_event_id = %receipt.receipt_event_id,
                "Recovered a proven orphan native Git lock before init"
            ),
        }
    }
    let mut no_transition_failure = None;
    {
        let _plan_transition_lock = acquire_plan_transition_lock_async(&cwd).await?;
        recover_plan_transition_locked(&cwd, &mut no_transition_failure)?;
        recover_tl_loop_plan_revision(&cwd, &tl_loop_root)?;
        if mode == SessionMode::Continue {
            run_tl_loop_plan_compatibility_check(&cwd, &tl_loop_root)?;
        }
    }
    let mut mode = mode;
    let recreate = mode.is_recreate();
    report_legacy_session(&cwd, mode);
    if !recreate && (confirm_recreate || force_recreate || recreate_dry_run) {
        anyhow::bail!(
            "--confirm-recreate, --force-recreate, and --recreate-dry-run require --recreate"
        );
    }
    let start_plan_decision = if mode == SessionMode::Start {
        write_tl_loop_plan(&cwd, config.initial_prompt.as_deref())?;
        Some(prepare_start_plan(&cwd)?)
    } else {
        None
    };
    let recreate_plan = if recreate {
        prepare_recreate(
            &cwd,
            &config,
            confirm_recreate,
            force_recreate,
            recreate_dry_run,
            allow_pending_gate,
        )
        .await?
    } else {
        None
    };
    if recreate_dry_run {
        return Ok(());
    }

    if let Some(ref remote_name) = set_git_remote {
        set_git_remote_override(&cwd, remote_name)?;
    }

    if reset_inbox {
        InboxStore::open(&cwd)?.clear_all()?;
        info!("cleared inbox messages and metadata");
    }

    // Resolve runtime paths and capability configuration after compatibility
    // has been established.
    let runtime_paths = config.tl_preflight_runtime_paths.join(",");
    std::env::set_var(TL_PREFLIGHT_RUNTIME_PATHS_ENV, &runtime_paths);
    ensure_harness_capability(&cwd)?;
    let controller_plan_digest;
    if let Some(decision) = start_plan_decision {
        let expected_plan_digest = decision.validated_plan().map(plan_digest);
        let plan_transition_lock = acquire_plan_transition_lock_async(&cwd).await?;
        mode = apply_start_plan_after_validation_locked(
            &cwd,
            decision,
            || {
                if skip_preflight {
                    if expected_plan_digest.is_some() {
                        anyhow::bail!(
                            "--skip-preflight cannot be used with --start when plan.json exists; the requested plan must be validated before replacing runtime state"
                        );
                    }
                    warn!("Skipping TL controller preflight for --start without a plan");
                    return Ok(());
                }
                run_tl_loop_preflight(&cwd, &tl_loop_root, true, expected_plan_digest.as_deref())
            },
            &plan_transition_lock,
            &mut no_transition_failure,
        )?;
        controller_plan_digest = expected_plan_digest;
    } else if mode == SessionMode::Recreate {
        write_tl_loop_plan(&cwd, config.initial_prompt.as_deref())?;
        let recreate_plan = requested_plan_bytes(&cwd)?;
        let expected_plan_digest = recreate_plan.as_deref().map(plan_digest);
        let plan_transition_lock = acquire_plan_transition_lock_async(&cwd).await?;
        controller_plan_digest = apply_recreate_plan_after_validation_locked(
            &cwd,
            recreate_plan.as_deref(),
            || {
                if skip_preflight {
                    if expected_plan_digest.is_some() {
                        anyhow::bail!(
                            "--skip-preflight cannot be used with --recreate when plan.json exists; the requested plan must be validated before replacing runtime state"
                        );
                    }
                    warn!("Skipping TL controller preflight for --recreate without a plan");
                    return Ok(());
                }
                run_tl_loop_preflight(&cwd, &tl_loop_root, false, expected_plan_digest.as_deref())
            },
            &plan_transition_lock,
            &mut no_transition_failure,
        )?;
    } else {
        let _plan_transition_lock = acquire_plan_transition_lock_async(&cwd).await?;
        validate_or_record_plan_snapshot_locked(&cwd, mode)?;
        controller_plan_digest = capture_validated_plan_digest(&cwd)?;
        if skip_preflight {
            warn!("Skipping TL controller preflight by explicit request");
        } else {
            run_tl_loop_preflight(
                &cwd,
                &tl_loop_root,
                false,
                controller_plan_digest.as_deref(),
            )?;
        }
    }

    if !import_legacy.is_empty() {
        crate::logs::run(
            &cwd,
            import_legacy,
            "auto".to_string(),
            import_legacy_dry_run,
            false,
            false,
        )?;
        info!(
            dry_run = import_legacy_dry_run,
            "explicit legacy observability import completed before init"
        );
    }

    // CLI flags override config
    apply_worker_route_overrides(
        &mut config,
        worker.as_deref(),
        worker_model,
        worker_effort_level,
    )?;
    if let Some(level) = reviewer_effort_level {
        config.reviewer_effort_level = ResolvedEffort::from_cli(level);
    }
    if let Some(ref reviewer_type) = reviewer {
        config.reviewer.agent_type = parse_agent_type(reviewer_type)?;
        config.reviewer_agent_type_source = crate::config::RouteValueSource::Cli;
    }
    if let Some(m) = reviewer_model {
        config.reviewer.model = Some(m);
        config.reviewer_model_source = crate::config::RouteValueSource::Cli;
    }
    if openrouter {
        config.openrouter.enabled = true;
    }

    validate_opencode_model_owner(
        config.spawn_agent_type,
        config.opencode.worker_model.as_deref(),
        "[opencode].worker_model",
        "spawn_agent_type",
    )?;

    let tl_effort = config.tl_effort_level.level.to_string();
    let worker_effort = config.worker_effort_level.level.to_string();
    let reviewer_effort = config.reviewer_effort_level.level.to_string();
    log_ignored_effort("tl", config.root_agent_type, &tl_effort);
    log_ignored_effort("worker", config.spawn_agent_type, &worker_effort);
    log_ignored_effort("reviewer", config.reviewer.agent_type, &reviewer_effort);
    let root_route = config.resolve_role_route(
        "tl",
        None,
        &crate::config::RoleRouteOverrides::default(),
        None,
    )?;
    let worker_route = config.resolve_role_route(
        "worker",
        None,
        &crate::config::RoleRouteOverrides::default(),
        None,
    )?;
    // A disagreement between the config.toml route and the role's policy
    // allow list is a hard error before any controller side effect.
    validate_configured_harness_policy(&cwd, &config)?;
    // Catalog-validate only the roles init launches. TL is deliberately absent:
    // `root_agent_type` is legacy and the controller resolves its own roles.tl
    // route at startup (docs/decisions/tl-model-validation.md).
    for target in init_model_validation_targets(&config, &worker_effort, &reviewer_effort)? {
        validate_harness_model(
            target.agent_type,
            target.model.as_deref(),
            Some(&target.effort),
        )
        .await
        .with_context(|| format!("validating the {} role model route", target.role))?;
    }
    // An OpenCode companion that has no task is launched as an interactive
    // session, and the form that selects its model/agent differs between
    // supported CLI versions. Detect it once, before any session side effect,
    // and fail closed for a version whose interactive form is not known. A
    // task-having companion uses `opencode run`, whose form is version-stable.
    let opencode_companion_version = if config.companions.iter().any(|companion| {
        companion.agent_type == Some(AgentType::OpenCode) && companion.task.is_none()
    }) {
        let version = detect_opencode_version(Path::new("opencode"), OPENCODE_PROBE_TIMEOUT)
            .await
            .context("detecting the OpenCode version for the interactive companion launch form")?;
        // Resolve the form now, before a session is created, so a version with
        // no known interactive launch form fails init instead of leaving a
        // half-started session behind. The command builder resolves it again
        // from the same version string.
        opencode_companion_launch_form(&version).with_context(|| {
            format!("selecting the interactive launch form for OpenCode {version}")
        })?;
        Some(version)
    } else {
        None
    };
    let init_argv = redact_init_argv(std::env::args().collect::<Vec<_>>());
    if let Err(e) = append_init_invocation_log(&cwd, &config, &init_argv, mode) {
        warn!(error = %e, "Failed to append init invocation log");
    } else {
        info!(
            root_agent_type = agent_type_str(config.root_agent_type),
            spawn_agent_type = agent_type_str(config.spawn_agent_type),
            reviewer_agent_type = agent_type_str(config.reviewer.agent_type),
            root_model = ?root_route.model,
            root_model_source = ?root_route.model_source,
            worker_model = ?worker_route.model,
            worker_model_source = ?worker_route.model_source,
            reviewer_model = ?config.reviewer.model,
            tl_effort = %config.tl_effort_level.level,
            tl_effort_source = %config.tl_effort_level.source,
            worker_effort = %config.worker_effort_level.level,
            worker_effort_source = %config.worker_effort_level.source,
            reviewer_effort = %config.reviewer_effort_level.level,
            reviewer_effort_source = %config.reviewer_effort_level.source,
            "Resolved exomonad init agent configuration"
        );
    }
    if config.uses_codex_anywhere() {
        crate::new::warn_if_codex_sandbox_unavailable();
    }
    record_session_mode(&cwd, mode)?;

    if mode == SessionMode::Continue {
        let (preserved, recreated) = reconcile_agent_continuations(&cwd).await?;
        info!(
            preserved,
            recreated, "Reconciled existing agent invocation identities for --continue"
        );
    }

    // Check OTel endpoint reachability if configured
    if let Some(ref endpoint) = config.otlp_endpoint {
        if let Some(host_port) = endpoint
            .strip_prefix("http://")
            .or_else(|| endpoint.strip_prefix("https://"))
        {
            let hp = host_port.to_string();
            let reachable = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                match hp.to_socket_addrs() {
                    Ok(mut addrs) => {
                        if let Some(addr) = addrs.next() {
                            std::net::TcpStream::connect_timeout(
                                &addr,
                                std::time::Duration::from_secs(2),
                            )
                            .is_ok()
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                }
            })
            .await
            .unwrap_or(false);

            if reachable {
                info!(endpoint = %endpoint, "OTel endpoint reachable");
            } else if config.yolo || !std::io::stdin().is_terminal() {
                warn!(
                    endpoint = %endpoint,
                    "OTel endpoint unreachable — proceeding without tracing (YOLO or headless)"
                );
            } else {
                eprint!(
                    "OTel endpoint {} unreachable — continue without tracing? [y/N] ",
                    endpoint
                );
                std::io::stderr().flush().ok();
                let input = tokio::task::spawn_blocking(|| {
                    let mut buf = String::new();
                    std::io::stdin().read_line(&mut buf).ok();
                    buf
                })
                .await
                .unwrap_or_default();
                if !input.trim().eq_ignore_ascii_case("y") {
                    anyhow::bail!(
                        "OTel endpoint unreachable. Start it with:\n  docker compose -f ~/.exo/otel/docker-compose.yml up -d"
                    );
                }
            }
        }
    }

    // A `--session` override reaches tmux directly while the server reads
    // `tmux_session` from config, so an over-long override is a name the server
    // can never probe. Validate it at the same boundary.
    let session = match session_override {
        Some(override_name) => {
            let validated = crate::config::validate_session_name(
                override_name,
                crate::config::SessionNameSource::CommandLine,
                std::path::PathBuf::from("--session"),
            )?;
            validated.name
        }
        None => config.tmux_session.clone(),
    };
    let session_alive = TmuxIpc::has_session(&session).await?;
    let session_transition = if recreate {
        exomonad_core::services::SessionTransition::Recreate
    } else if session_alive {
        exomonad_core::services::SessionTransition::Attach
    } else {
        exomonad_core::services::SessionTransition::Fresh
    };
    exomonad_core::services::transition_session(&cwd, session_transition, "exomonad init")?;
    if should_attach_existing_session(recreate, session_alive) {
        if reviewer_max_rounds.is_some() {
            anyhow::bail!(
                "--reviewer-max-rounds applies when starting a server; use --recreate to restart the existing session"
            );
        }
        if reset_inbox {
            warn!(
                session = %session,
                "--reset-inbox cleared the inbox while an existing session was alive; attaching without restarting it"
            );
        }
        let ipc = TmuxIpc::new(&session);
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        reconcile_existing_session(
            &ipc,
            &cwd,
            &shell,
            &session,
            &config,
            &tl_loop_root,
            verbose,
            mode == SessionMode::Start,
            controller_plan_digest.as_deref(),
            mode == SessionMode::Continue,
        )
        .await?;
        if mode == SessionMode::Continue {
            clean::report_continue_cleanup(&cwd).await;
        }
        report_orphaned_agent_windows(&session, &cwd).await;
        info!(session = %session, "Attaching to existing session");
        drop(init_lifecycle_lock);
        return TmuxIpc::attach_session(&session).await;
    }

    let reset_count = refresh_agent_session_timestamps(&cwd)?;
    if reset_count > 0 {
        info!(
            agents = reset_count,
            "Reset orphan reconciler session timers for existing agents"
        );
    }

    // Auto-build or copy WASM if it doesn't exist yet
    let wasm_filename = format!("wasm-guest-{}.wasm", config.wasm_name);
    let wasm_path = config.wasm_dir.join(&wasm_filename);
    let roles_dir = cwd.join(".exo/roles");
    let has_roles = roles_dir.is_dir();

    if !wasm_path.exists() {
        if has_roles {
            info!(path = %wasm_path.display(), "WASM not found, building...");
            exomonad::recompile::run_recompile(
                &config.wasm_name,
                &cwd,
                config.flake_ref.as_deref(),
            )
            .await?;
        } else if let Ok(home) = std::env::var("HOME") {
            let home = PathBuf::from(home);
            // Fall back to globally installed WASM from ~/.exo/wasm/
            let global_wasm = home.join(".exo/wasm").join(&wasm_filename);
            if global_wasm.exists() {
                info!(
                    src = %global_wasm.display(),
                    dst = %wasm_path.display(),
                    "Copying WASM from global install"
                );
                std::fs::create_dir_all(&config.wasm_dir)?;
                std::fs::copy(&global_wasm, &wasm_path)?;
            } else {
                warn!(
                    path = %wasm_path.display(),
                    "No WASM found locally or at ~/.exo/wasm/. Run 'just install-all' in the exomonad repo, or copy roles: cp -r /path/to/exomonad/.exo/roles .exo/roles"
                );
            }
        } else {
            warn!(
                path = %wasm_path.display(),
                "No WASM found locally or at ~/.exo/wasm/. Run 'just install-all' in the exomonad repo, or copy roles: cp -r /path/to/exomonad/.exo/roles .exo/roles"
            );
        }
    } else if !has_roles {
        // Refresh stale WASM from global install if it's newer
        if let Ok(home) = std::env::var("HOME") {
            let global_wasm = PathBuf::from(home).join(".exo/wasm").join(&wasm_filename);
            if global_wasm.exists() {
                let local_mtime = std::fs::metadata(&wasm_path).and_then(|m| m.modified());
                let global_mtime = std::fs::metadata(&global_wasm).and_then(|m| m.modified());

                match (local_mtime, global_mtime) {
                    (Ok(local), Ok(global)) if global > local => {
                        info!(
                            src = %global_wasm.display(),
                            dst = %wasm_path.display(),
                            local_mtime = ?local,
                            global_mtime = ?global,
                            "Refreshing project WASM from global install (global is newer)"
                        );
                        std::fs::copy(&global_wasm, &wasm_path)?;
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        debug!(error = %e, "Failed to compare WASM mtimes, skipping refresh");
                    }
                    _ => {}
                }
            }
        }
    }

    // Write root agent birth branch so child spawning resolves the correct parent prefix.
    // Without this, BirthBranch::root() falls back to `git branch --show-current` in the
    // server process CWD, which may differ from the TL's actual branch.
    {
        let root_agent_dir = cwd.join(".exo/agents/root");
        std::fs::create_dir_all(&root_agent_dir)?;
        let current_branch = std::process::Command::new("git")
            .args(["branch", "--show-current"])
            .current_dir(&cwd)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| "main".to_string());
        write_tl_loop_identity(&cwd, &current_branch)?;
        std::fs::write(root_agent_dir.join(".birth_branch"), &current_branch)?;
        info!(branch = %current_branch, "Wrote root agent birth branch");
    }

    if let (Some(forgejo_url), Some(forgejo_token)) = (
        config.forgejo_url.as_deref(),
        config.forgejo_token.as_deref(),
    ) {
        let git_remote = resolve_git_remote(&cwd);
        if let Err(e) = configure_forgejo_remote(&cwd, forgejo_url, forgejo_token, &git_remote) {
            warn!(error = %e, "Failed to auto-configure Forgejo remote URL (non-fatal)");
        }
    } else if config.forgejo_url.is_none() && config.forgejo_token.is_none() {
        check_fj_cli_configuration(&cwd);
    }

    // Hooks remain available to Claude workers and companions; the root TL is
    // the Python controller below and never launches an interactive harness.
    let binary_path = exomonad_core::find_exomonad_binary();
    exomonad_core::hooks::HookConfig::write_persistent(&cwd, &binary_path, None, None)
        .context("Failed to write hook configuration")?;
    info!("Hook configuration written to .claude/settings.local.json");

    // Copy Claude rules template if available and not already present
    {
        let rules_dest = cwd.join(".claude/rules/exomonad.md");
        if !rules_dest.exists() {
            // Resolution: project-local .exo/rules/ → global ~/.exo/rules/
            let local_template = cwd.join(".exo/rules/exomonad.md");
            let global_template = std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".exo/rules/exomonad.md"));

            let source = if local_template.exists() {
                Some(local_template)
            } else {
                global_template.filter(|p| p.exists())
            };

            if let Some(src) = source {
                std::fs::create_dir_all(cwd.join(".claude/rules"))?;
                std::fs::copy(&src, &rules_dest)?;
                info!(
                    src = %src.display(),
                    "Copied Claude rules to .claude/rules/exomonad.md"
                );
            }
        }
    }

    // Validate tmux is available
    let tmux_check = std::process::Command::new("tmux").arg("-V").output();
    match tmux_check {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            info!("tmux version: {}", version.trim());
        }
        Ok(output) => {
            anyhow::bail!(
                "tmux -V failed (status {}). Is tmux installed correctly?",
                output.status
            );
        }
        Err(e) => {
            anyhow::bail!(
                "tmux not found: {}. Install tmux before running exomonad init.",
                e
            );
        }
    }

    if recreate {
        let recreate_plan = recreate_plan
            .as_ref()
            .context("recreate plan was not prepared before destructive transition")?;
        // Stop the running server and verify termination before any destructive
        // cleanup so it cannot provision ordered controllers during
        // revalidation or disposal.
        stop_server_for_recreate(&cwd).await?;

        destroy_recreate_resources(&cwd, &config, recreate_plan, force_recreate).await?;

        if session_alive {
            info!(session = %session, "Deleting session (--recreate)");
            TmuxIpc::kill_session(&session).await?;
        }

        let _plan_transition_lock = acquire_plan_transition_lock_async(&cwd).await?;
        complete_recreate_plan_transition_locked(&cwd, &mut no_transition_failure)?;
    }

    // Create fresh session
    info!(session = %session, "Creating session");

    // 1. Write .mcp.json (for Claude Code discovery)
    let mut mcp_servers = serde_json::Map::new();
    mcp_servers.insert(
        "exomonad".to_string(),
        exomonad_mcp_server(&binary_path, "tl", "root"),
    );

    // Add extra MCP servers from config
    for (name, server) in &config.extra_mcp_servers {
        let entry = match server {
            exomonad::config::McpServerConfig::Http { url, headers } => {
                let mut e = serde_json::json!({"type": "http", "url": url});
                if !headers.is_empty() {
                    e["headers"] = serde_json::to_value(headers)?;
                }
                e
            }
            exomonad::config::McpServerConfig::Stdio { command, args } => {
                serde_json::json!({"type": "stdio", "command": command, "args": args})
            }
        };
        mcp_servers.insert(name.clone(), entry);
    }

    let mcp_json = serde_json::json!({ "mcpServers": mcp_servers });
    std::fs::write(
        cwd.join(".mcp.json"),
        serde_json::to_string_pretty(&mcp_json)?,
    )?;
    info!("Wrote .mcp.json with {} MCP server(s)", mcp_servers.len());

    // 2. Create session in background
    let codex_home = operator_codex_home();
    let server_window_id = TmuxIpc::new_session(
        &session,
        &cwd,
        &first_window_environment(codex_home.as_deref()),
    )
    .await?;
    verify_first_window_codex_home(server_window_id.as_str(), codex_home.as_deref()).await?;

    // Verify session
    if !TmuxIpc::has_session(&session).await? {
        anyhow::bail!(
            "tmux session '{}' was created but is not responding.",
            session
        );
    }

    set_reviewer_max_rounds_environment(&session, reviewer_max_rounds)?;

    if let Some(forgejo_url) = config.forgejo_url.as_deref() {
        for (var, value) in forgejo_env_vars(
            forgejo_url,
            config.forgejo_token.as_deref().unwrap_or(""),
            config.forgejo_reviewer_token.as_deref(),
        ) {
            std::env::set_var(var, &value);
            let _ = std::process::Command::new("tmux")
                .args(["set-environment", "-t", &session, var, &value])
                .status();
        }
    }

    let mailbox_protocol_available = if mailbox_protocol_available_for_config(&config) {
        "1"
    } else {
        "0"
    };
    std::env::set_var(
        "EXOMONAD_MAILBOX_PROTOCOL_AVAILABLE",
        mailbox_protocol_available,
    );
    let _ = std::process::Command::new("tmux")
        .args([
            "set-environment",
            "-t",
            &session,
            "EXOMONAD_MAILBOX_PROTOCOL_AVAILABLE",
            mailbox_protocol_available,
        ])
        .status();

    let _ = std::process::Command::new("tmux")
        .args([
            "set-environment",
            "-t",
            &session,
            TL_PREFLIGHT_RUNTIME_PATHS_ENV,
            &runtime_paths,
        ])
        .status();

    // Set EXOMONAD_TMUX_SESSION
    let env_output = std::process::Command::new("tmux")
        .args([
            "set-environment",
            "-t",
            &session,
            "EXOMONAD_TMUX_SESSION",
            &session,
        ])
        .output()
        .context("Failed to set EXOMONAD_TMUX_SESSION in tmux session")?;
    if !env_output.status.success() {
        warn!(
            "tmux set-environment failed: {}",
            String::from_utf8_lossy(&env_output.stderr)
        );
    }

    // Anchor chainlink to the root workspace DB so worktree windows don't create their own.
    // Use the directory form (no /issues.db suffix) to match every spawn-site propagation —
    // build_spawn_env in services/agent_control/internal.rs is the canonical form, this is the
    // tmux-level fallback for any process that does not go through build_spawn_env.
    let chainlink_db = cwd.join(".chainlink");
    let _ = std::process::Command::new("tmux")
        .args([
            "set-environment",
            "-t",
            &session,
            "CHAINLINK_DB",
            chainlink_db.to_str().unwrap_or_default(),
        ])
        .status();

    // Set EXOMONAD_ROLE=root so hook CLI passes &role=root to server
    let role_output = std::process::Command::new("tmux")
        .args(["set-environment", "-t", &session, "EXOMONAD_ROLE", "root"])
        .output()
        .context("Failed to set EXOMONAD_ROLE in tmux session")?;
    if !role_output.status.success() {
        warn!(
            "tmux set-environment EXOMONAD_ROLE failed: {}",
            String::from_utf8_lossy(&role_output.stderr)
        );
    }

    // Propagate verbose trace flags session-wide so spawned worktrees inherit them
    if verbose {
        for (var, val) in [
            ("EXOMONAD_VERBOSE", "1"),
            ("EXOMONAD_HOOK_TRACE", "1"),
            ("EXOMONAD_CHAINLINK_TRACE", "1"),
        ] {
            let _ = std::process::Command::new("tmux")
                .args(["set-environment", "-t", &session, var, val])
                .status();
        }
        info!("Verbose mode enabled: EXOMONAD_VERBOSE=1 EXOMONAD_HOOK_TRACE=1 EXOMONAD_CHAINLINK_TRACE=1 set in session environment");
    }

    // Set terminal window title to project/session name
    let _ = std::process::Command::new("tmux")
        .args(["set-option", "-t", &session, "set-titles", "on"])
        .output();
    let _ = std::process::Command::new("tmux")
        .args([
            "set-option",
            "-t",
            &session,
            "set-titles-string",
            "#{session_name}:#{window_name}",
        ])
        .output();

    // 3. Setup windows
    let ipc = TmuxIpc::new(&session);
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());

    let server_target = server_window_id;
    let rename_status = std::process::Command::new("tmux")
        .args(["rename-window", "-t", server_target.as_str(), "Server"])
        .status()
        .context("Failed to rename server window")?;
    if !rename_status.success() {
        warn!("tmux rename-window failed with status {}", rename_status);
    }
    // Set env vars via tmux set-environment so they're inherited cleanly
    // (avoids inlining secrets in send-keys command strings / terminal scrollback)
    for var in ["FORGEJO_TOKEN", "FORGEJO_API_URL"] {
        if let Ok(val) = std::env::var(var) {
            let _ = std::process::Command::new("tmux")
                .args(["set-environment", "-t", &session, var, &val])
                .status();
        }
    }

    // OpenRouter: propagate LLM routing env vars to all windows in this session.
    if config.openrouter.enabled {
        if let Some(ref api_key) = config.openrouter.resolved_api_key() {
            for (var, val) in [
                ("ANTHROPIC_BASE_URL", "https://openrouter.ai/api"),
                ("ANTHROPIC_AUTH_TOKEN", api_key.as_str()),
                ("ANTHROPIC_API_KEY", ""),
            ] {
                let _ = std::process::Command::new("tmux")
                    .args(["set-environment", "-t", &session, var, val])
                    .status();
            }
            info!("OpenRouter routing enabled: session env vars injected");
        } else {
            warn!("openrouter.enabled = true but no API key found (set openrouter.api_key or OPENROUTER_API_KEY)");
        }
    }

    prepare_server_socket_for_start(&cwd)?;

    let serve_cmd = server_command(&session, &config, verbose)?;
    let send_status = std::process::Command::new("tmux")
        .args([
            "send-keys",
            "-t",
            server_target.as_str(),
            &serve_cmd,
            "Enter",
        ])
        .status()
        .context("Failed to send server start command to tmux")?;
    if !send_status.success() {
        anyhow::bail!(
            "Failed to start server in tmux (send-keys exited with {})",
            send_status
        );
    }

    // 4. Wait for the server before launching the controller or Watcher.
    //
    // The Server window runs a shell, so its pane liveness cannot report that
    // `serve` exited -- only the shell's exit would. `wait_for_server_socket`
    // decides that from the server's own artifacts, and the pane is read for the
    // reason once it has.
    wait_for_server_startup(&cwd, ServerProcessProbe::ShellOnly, &ipc, &server_target).await?;
    report_observability_health(&cwd);
    if mode == SessionMode::Continue {
        clean::report_continue_cleanup(&cwd).await;
    }
    ensure_watcher_dashboard_window(&ipc, &cwd, &shell).await?;

    // A freshly started server must accept init's resolved role configuration
    // before this call site may release a controller.
    let accepted_role_configuration =
        ensure_server_accepts_role_configuration(&cwd, &config).await?;
    launch_tl_recovery(
        &ipc,
        &cwd,
        &shell,
        &tl_loop_root,
        &config,
        &accepted_role_configuration,
        controller_plan_digest.as_deref(),
        mode == SessionMode::Continue,
    )
    .await?;
    drop(init_lifecycle_lock);

    // 5. Spawn companion agents
    let companions_to_spawn: Vec<&crate::config::CompanionConfig> =
        config.companions.iter().collect();

    for companion in companions_to_spawn {
        // Validate companion name (alphanumeric, hyphens, underscores only)
        if !companion
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!(
                "Invalid companion name '{}': must contain only [A-Za-z0-9_-]",
                companion.name
            );
        }

        // Resolve agent_type: explicit or default to Claude with warning
        let agent_type = match companion.agent_type {
            Some(t) => t,
            None => {
                warn!(
                    name = %companion.name,
                    "Companion '{}' missing agent_type, defaulting to claude. Add agent_type = \"claude\" to silence this warning.",
                    companion.name
                );
                AgentType::Claude
            }
        };

        // Process companions: plain command in a tmux window, no agent infrastructure
        if agent_type == AgentType::Process {
            let companion_cmd = &companion.command;
            info!(
                name = %companion.name,
                cmd = %companion_cmd,
                "Spawning companion process"
            );
            let window_id = ipc
                .new_window(&companion.name, &cwd, &shell, companion_cmd)
                .await?;
            info!(
                name = %companion.name,
                window = %window_id.as_str(),
                cmd = %companion_cmd,
                "Companion process spawned"
            );
            continue;
        }

        info!(name = %companion.name, role = %companion.role, agent_type = ?agent_type, "Spawning companion agent");

        // Create agent identity directory
        let agent_dir = cwd.join(".exo/agents").join(&companion.name);
        std::fs::create_dir_all(&agent_dir)?;

        // Write birth_branch identity
        std::fs::write(agent_dir.join(".birth_branch"), &companion.name)?;

        // Determine CWD for the companion window
        let companion_cwd = if agent_type == AgentType::Claude {
            // Claude companions get their own git worktree for isolated .mcp.json discovery
            let worktree_path = cwd.join(".exo/companions").join(&companion.name);
            let branch_name = format!("companion/{}", companion.name);

            if !worktree_path.exists() {
                // Ensure HEAD exists — worktree creation needs a valid ref
                let head_valid = std::process::Command::new("git")
                    .args(["rev-parse", "--verify", "HEAD"])
                    .current_dir(&cwd)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);

                if !head_valid {
                    info!("No commits in repo, creating initial commit for worktree support");
                    let _ = std::process::Command::new("git")
                        .args(["commit", "--allow-empty", "-m", "initial commit"])
                        .current_dir(&cwd)
                        .output();
                }

                // Create worktree (reuse branch if it already exists)
                let branch_exists = std::process::Command::new("git")
                    .args(["rev-parse", "--verify", &branch_name])
                    .current_dir(&cwd)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);

                std::fs::create_dir_all(cwd.join(".exo/companions"))?;

                let worktree_result = if branch_exists {
                    std::process::Command::new("git")
                        .args(["worktree", "add"])
                        .arg(&worktree_path)
                        .arg(&branch_name)
                        .current_dir(&cwd)
                        .output()
                } else {
                    std::process::Command::new("git")
                        .args(["worktree", "add", "-b", &branch_name])
                        .arg(&worktree_path)
                        .arg("HEAD")
                        .current_dir(&cwd)
                        .output()
                };

                match worktree_result {
                    Ok(output) if output.status.success() => {
                        info!(
                            name = %companion.name,
                            path = %worktree_path.display(),
                            branch = %branch_name,
                            "Created companion worktree"
                        );
                    }
                    Ok(output) => {
                        anyhow::bail!(
                            "Failed to create worktree for companion '{}': {}",
                            companion.name,
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                    Err(e) => {
                        anyhow::bail!(
                            "Failed to run git worktree add for companion '{}': {}",
                            companion.name,
                            e
                        );
                    }
                }
            } else {
                info!(
                    name = %companion.name,
                    path = %worktree_path.display(),
                    "Reusing existing companion worktree"
                );
            }

            // Write .mcp.json to worktree root — Claude discovers via CWD
            let mut companion_mcp_servers = serde_json::Map::new();
            companion_mcp_servers.insert(
                "exomonad".to_string(),
                exomonad_mcp_server(&binary_path, &companion.role, &companion.name),
            );
            // Include extra MCP servers from config
            for (name, server) in &config.extra_mcp_servers {
                let entry = match server {
                    exomonad::config::McpServerConfig::Http { url, headers } => {
                        let mut e = serde_json::json!({"type": "http", "url": url});
                        if !headers.is_empty() {
                            e["headers"] = serde_json::to_value(headers)?;
                        }
                        e
                    }
                    exomonad::config::McpServerConfig::Stdio { command, args } => {
                        serde_json::json!({"type": "stdio", "command": command, "args": args})
                    }
                };
                companion_mcp_servers.insert(name.clone(), entry);
            }
            let companion_mcp_json = serde_json::json!({ "mcpServers": companion_mcp_servers });
            std::fs::write(
                worktree_path.join(".mcp.json"),
                serde_json::to_string_pretty(&companion_mcp_json)?,
            )?;

            // Write .claude/settings.local.json to worktree root (hooks)
            exomonad_core::hooks::HookConfig::write_persistent(
                &worktree_path,
                &binary_path,
                None,
                Some(&cwd),
            )
            .context("Failed to write companion hook configuration")?;

            // Copy role context into companion's rules dir.
            // Must be a copy, not a symlink — symlinks escape the worktree boundary
            // and cause Claude Code to discover parent context files.
            {
                let context_source =
                    resolve_role_context_path(&cwd, &config.wasm_name, &companion.role);
                if let Some(src) = context_source {
                    let rules_dir = worktree_path.join(".claude/rules");
                    let _ = std::fs::create_dir_all(&rules_dir);
                    let dest = rules_dir.join("exomonad_role.md");
                    let _ = std::fs::remove_file(&dest); // idempotent
                    match std::fs::copy(&src, &dest) {
                        Ok(_) => {
                            info!(name = %companion.name, src = %src.display(), dest = %dest.display(), "Copied role context for companion")
                        }
                        Err(e) => {
                            warn!(name = %companion.name, error = %e, "Failed to copy role context (non-fatal)")
                        }
                    }
                }
            }

            // Symlink server socket into worktree's .exo/
            let worktree_exo = worktree_path.join(".exo");
            std::fs::create_dir_all(&worktree_exo)?;
            let socket_target = worktree_exo.join("server.sock");
            let _ = std::fs::remove_file(&socket_target);
            let socket_source = cwd.join(".exo/server.sock");
            std::os::unix::fs::symlink(&socket_source, &socket_target)?;
            info!(
                source = %socket_source.display(),
                target = %socket_target.display(),
                created_at_ms = current_time_millis(),
                "Symlinked server socket into companion worktree"
            );

            worktree_path
        } else if agent_type == AgentType::OpenCode {
            use exomonad_core::services::agent_control::AgentControlService;
            use exomonad_core::services::Services;
            let exo_dir = agent_dir.join(".exo");
            std::fs::create_dir_all(&exo_dir)?;
            let socket_target = exo_dir.join("server.sock");
            let _ = std::fs::remove_file(&socket_target);
            std::os::unix::fs::symlink(cwd.join(".exo/server.sock"), &socket_target)?;
            let extra_mcp = extra_mcp_servers_to_json(&config.extra_mcp_servers)?;
            let effort = config.worker_effort_level.level.to_string();
            let opencode_config =
                AgentControlService::<Services>::generate_opencode_tl_settings_with_effort(
                    &companion.name,
                    &companion.role,
                    &extra_mcp,
                    Some(&effort),
                );
            std::fs::write(
                agent_dir.join("opencode.json"),
                serde_json::to_string_pretty(&opencode_config)?,
            )?;
            AgentControlService::<Services>::write_opencode_plugin_files(&agent_dir)
                .await
                .context("Failed to write companion OpenCode plugin files")?;
            agent_dir.clone()
        } else if agent_type == AgentType::Codex {
            let exo_dir = agent_dir.join(".exo");
            std::fs::create_dir_all(&exo_dir)?;
            let socket_target = exo_dir.join("server.sock");
            let _ = std::fs::remove_file(&socket_target);
            std::os::unix::fs::symlink(cwd.join(".exo/server.sock"), &socket_target)?;
            write_codex_companion_config(
                &config,
                &cwd,
                &agent_dir,
                &companion.name,
                &companion.role,
                companion.model.as_deref(),
            )?;
            agent_dir.clone()
        } else {
            // Shoal companions use the project root CWD.
            cwd.clone()
        };

        // Build command per agent type.
        // Prefix with identity env vars so hook CLI resolves the correct agent.
        let escaped_task = companion.task.as_deref().map(|t| t.replace('\'', "'\\''"));
        let model_flag = companion
            .model
            .as_ref()
            .map(|m| format!(" --model {}", m))
            .unwrap_or_default();
        let worker_effort_flag = format!(
            " --effort {}",
            shell_escape::escape(config.worker_effort_level.level.to_string().into())
        );
        let worker_variant = config.worker_effort_level.level.to_string();
        let env_prefix = format!(
            "EXOMONAD_AGENT_ID={} EXOMONAD_ROLE={} ",
            companion.name, companion.role
        );
        let companion_cmd = match agent_type {
            AgentType::Claude => {
                // Pure CWD discovery — no --mcp-config, no --strict-mcp-config
                let task_part = match &escaped_task {
                    Some(t) => format!(" '{}'", t),
                    None => String::new(),
                };
                format!(
                    "{env_prefix}{}{model_flag}{worker_effort_flag}{task_part}; echo; echo '[{} exited]'; exec bash -l",
                    companion.command, companion.name
                )
            }
            AgentType::Shoal => {
                let task_part = match &escaped_task {
                    Some(t) => format!(" '{}'", t),
                    None => String::new(),
                };
                format!("{env_prefix}{}{}", companion.command, task_part)
            }
            AgentType::OpenCode => {
                let yolo = if config.yolo { " --auto" } else { "" };
                let task_part = match &escaped_task {
                    Some(t) => format!(" '{}'", t),
                    None => String::new(),
                };
                if escaped_task.is_some() {
                    let model_flag =
                        opencode_model_flag(companion.model.as_deref(), &worker_variant);
                    format!("{env_prefix}opencode run --standalone{yolo}{model_flag}{task_part}")
                } else {
                    let Some(version) = opencode_companion_version.as_deref() else {
                        anyhow::bail!(
                            "OpenCode companion `{}` was reached without a detected OpenCode version",
                            companion.name
                        );
                    };
                    opencode_companion_command(
                        version,
                        &env_prefix,
                        companion.model.as_deref(),
                        &worker_variant,
                        &companion.role,
                    )?
                }
            }
            AgentType::Codex => {
                let task_part = match &escaped_task {
                    Some(task) => format!(" '{}'", task),
                    None => String::new(),
                };
                let configured_effort = config.worker_effort_level.level.to_string();
                let effort = configured_effort.as_str();
                let codex_model_flag = companion
                    .model
                    .as_deref()
                    .map(|model| format!(" --model {}", shell_escape::escape(model.into())))
                    .unwrap_or_default();
                let effort_flag = format!(" -c model_reasoning_effort=\"{}\"", effort);
                format!(
                    "{env_prefix}{} --dangerously-bypass-approvals-and-sandbox --cd {}{codex_model_flag}{effort_flag}{task_part}",
                    agent_type.command(),
                    shell_escape::escape(companion_cwd.display().to_string().into())
                )
            }
            AgentType::Process => unreachable!("Process companions handled above"),
        };
        let window_id = ipc
            .new_window(&companion.name, &companion_cwd, &shell, &companion_cmd)
            .await?;

        // Write routing.json with window_id
        let routing = serde_json::json!({
            "window_id": window_id.as_str()
        });
        std::fs::write(
            agent_dir.join("routing.json"),
            serde_json::to_string_pretty(&routing)?,
        )?;

        info!(name = %companion.name, window = %window_id.as_str(), "Companion agent spawned");
    }

    // 6. Attach
    info!(session = %session, "Attaching to session");
    TmuxIpc::attach_session(&session).await
}

fn should_attach_existing_session(recreate: bool, session_alive: bool) -> bool {
    session_alive && !recreate
}

#[derive(Debug, PartialEq, Eq)]
enum TlWindowRecoveryAction {
    Keep,
    RemoveAndRelaunch,
}

fn tl_window_recovery_action(
    force_restart: bool,
    tl_alive: bool,
    root_needs_resume: bool,
) -> TlWindowRecoveryAction {
    if force_restart || (!tl_alive && root_needs_resume) {
        return TlWindowRecoveryAction::RemoveAndRelaunch;
    }
    TlWindowRecoveryAction::Keep
}

/// Refresh orphan timeout baselines for agents that predate this `exomonad init` session.
fn refresh_agent_session_timestamps(cwd: &Path) -> Result<usize> {
    let agents_dir = cwd.join(".exo/agents");
    if !agents_dir.is_dir() {
        return Ok(0);
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();
    let mut updated = 0;

    for entry in std::fs::read_dir(&agents_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if entry.file_name().to_string_lossy() == "root" {
            continue;
        }

        std::fs::write(entry.path().join("spawned_at"), &now_secs)?;
        updated += 1;
    }

    Ok(updated)
}

async fn report_orphaned_agent_windows(session: &str, cwd: &Path) {
    let output = std::process::Command::new("tmux")
        .args([
            "list-windows",
            "-t",
            session,
            "-F",
            "#{window_name}\t#{pane_current_command}",
        ])
        .output();

    let output = match output {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            warn!(
                session,
                stderr = %String::from_utf8_lossy(&o.stderr),
                "Could not list tmux windows for orphan report"
            );
            return;
        }
        Err(error) => {
            warn!(session, error = %error, "tmux list-windows failed for orphan report");
            return;
        }
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut rows: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.split('\t');
        let window_name = match parts.next() {
            Some(name) => name.trim(),
            None => continue,
        };
        let pane_cmd = parts.next().unwrap_or("").trim();

        if window_name.is_empty() || window_name == "Server" || window_name == "TL" {
            continue;
        }

        let is_shell_prompt = matches!(pane_cmd, "bash" | "zsh" | "fish" | "sh");
        if !is_shell_prompt {
            continue;
        }

        let agent_dir = cwd.join(".exo/agents").join(window_name);
        if !agent_dir.exists() {
            continue;
        }

        let issue = std::fs::read_to_string(agent_dir.join("active_issue"))
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "(none)".to_string());

        let age = std::fs::read_to_string(agent_dir.join("spawned_at"))
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|spawned| format!("{}m", now.saturating_sub(spawned) / 60))
            .unwrap_or_else(|| "unknown".to_string());

        rows.push(format!("- {window_name}: issue={issue}, age={age}"));
    }

    if rows.is_empty() {
        return;
    }

    warn!(
        session,
        count = rows.len(),
        "Orphaned agent windows detected (not auto-killed)"
    );
    for row in rows {
        warn!(session, "{}", row);
    }
}

pub fn ensure_gitignore(project_dir: &Path) -> Result<()> {
    let gitignore_path = project_dir.join(".gitignore");
    let content = if gitignore_path.exists() {
        std::fs::read_to_string(&gitignore_path)?
    } else {
        String::new()
    };

    let has_line = |line: &str| content.lines().any(|l| l.trim() == line);
    let needed: Vec<&str> = [
        ".exo/*",
        "!.exo/config.toml",
        "!.exo/roles/",
        "!.exo/lib/",
        "!.exo/rules/",
        ".codex/",
        ".claude/settings.local.json",
        ".opencode/",
        "opencode.json",
        ".chainlink/issues.db",
    ]
    .into_iter()
    .filter(|line| !has_line(line))
    .collect();

    if needed.is_empty() {
        return Ok(());
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&gitignore_path)?;
    use std::io::Write;
    if !content.is_empty() && !content.ends_with('\n') {
        writeln!(file)?;
    }
    if !has_line(".exo/*") {
        writeln!(
            file,
            "# ExoMonad - track config and source, ignore runtime artifacts"
        )?;
    }
    for line in &needed {
        writeln!(file, "{}", line)?;
    }
    Ok(())
}

const SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const SERVER_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
const SERVER_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The recorded server pid, preserving the distinction between "no record" and
/// "record that cannot be trusted".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerPidRecord {
    /// No pid file exists; there is nothing to stop or verify.
    Absent,
    /// A pid file exists but is unreadable, malformed, or carries an unsafe pid.
    Unreadable,
    /// A plausible server pid.
    Pid(i32),
}

fn read_server_pid_record(pid_path: &Path) -> ServerPidRecord {
    let content = match std::fs::read_to_string(pid_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ServerPidRecord::Absent
        }
        Err(_) => return ServerPidRecord::Unreadable,
    };
    let parsed = match serde_json::from_str::<Value>(&content) {
        Ok(value) => value,
        Err(_) => return ServerPidRecord::Unreadable,
    };
    match parsed
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| i32::try_from(pid).ok())
    {
        // PID 0 signals the caller's whole process group and PID 1 is init;
        // neither can be a recorded exomonad server.
        Some(pid) if pid > 1 => ServerPidRecord::Pid(pid),
        _ => ServerPidRecord::Unreadable,
    }
}

fn server_pid_is_alive(pid_path: &Path) -> bool {
    match read_server_pid_record(pid_path) {
        ServerPidRecord::Pid(pid) => !pid_is_dead(pid),
        ServerPidRecord::Absent => false,
        // Fail closed: an unusable record may still describe a live server.
        ServerPidRecord::Unreadable => true,
    }
}

fn server_socket_is_live(socket_path: &Path) -> bool {
    // A local Unix connect completes or fails immediately; a stale socket file
    // yields ECONNREFUSED, while a live listener accepts the connection.
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

fn process_is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit(')').next().map(str::to_owned))
        .and_then(|rest| rest.split_whitespace().next().map(str::to_owned))
        .is_some_and(|state| state == "Z")
}

fn pid_is_dead(pid: i32) -> bool {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Err(nix::errno::Errno::ESRCH) => true,
        // A zombie has not been reaped yet but will not run again.
        Ok(()) => process_is_zombie(pid),
        Err(_) => false,
    }
}

/// Verify that a recorded pid still names an exomonad server process.
///
/// A stale pid file can be reused by an unrelated process, and signalling that
/// process would be destructive. The recorded pid is the `exomonad serve`
/// process, so require both an `exomonad` argv[0] and the `serve` subcommand
/// before any signal is sent. Argument text alone is forgeable, so the caller
/// must also confirm the process works in this workspace.
fn process_looks_like_exomonad_server(pid: i32) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let args = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .filter_map(|arg| std::str::from_utf8(arg).ok())
        .collect::<Vec<_>>();
    let names_exomonad = args.iter().any(|arg| {
        Path::new(arg)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "exomonad")
    });
    names_exomonad && args.contains(&"serve")
}

/// Confirm a live process works in this recreate workspace.
///
/// `/proc/<pid>/cwd` is kernel-resolved, so a server that reused the pid from
/// another project cannot masquerade as this workspace's server.
fn pid_cwd_matches_workspace(pid: i32, project_dir: &Path) -> bool {
    let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
        return false;
    };
    let Ok(expected) = project_dir.canonicalize() else {
        return false;
    };
    cwd.canonicalize()
        .is_ok_and(|resolved| resolved == expected)
}

/// Verify that the recorded pid is this workspace's exomonad server.
fn process_matches_server_record(pid: i32, project_dir: &Path) -> bool {
    process_looks_like_exomonad_server(pid) && pid_cwd_matches_workspace(pid, project_dir)
}

async fn wait_until_pid_dead(pid: i32, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if pid_is_dead(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    pid_is_dead(pid)
}

/// Stop any running server and verify termination before destructive cleanup.
///
/// `--recreate` may only proceed once the previous server is provably gone: a
/// live, unidentifiable, or unresponsive server would otherwise race the
/// cleanup and re-provision the resources being removed.
async fn stop_server_for_recreate(project_dir: &Path) -> Result<()> {
    let pid_path = project_dir.join(".exo/server.pid");
    let socket_path = project_dir.join(".exo/server.sock");
    match read_server_pid_record(&pid_path) {
        ServerPidRecord::Unreadable => {
            anyhow::bail!(
                "refusing --recreate: the server pid record at {} is unreadable or invalid; \
                 remove it manually and retry",
                pid_path.display()
            );
        }
        ServerPidRecord::Pid(pid) => {
            if pid_is_dead(pid) {
                // The recorded server is already gone; the record is stale.
            } else if process_matches_server_record(pid, project_dir) {
                info!(pid, "Stopping server before --recreate");
                let target = nix::unistd::Pid::from_raw(pid);
                let _ = nix::sys::signal::kill(target, nix::sys::signal::Signal::SIGTERM);
                if !wait_until_pid_dead(pid, Instant::now() + Duration::from_secs(2)).await {
                    let _ = nix::sys::signal::kill(target, nix::sys::signal::Signal::SIGKILL);
                    if !wait_until_pid_dead(pid, Instant::now() + Duration::from_secs(2)).await {
                        anyhow::bail!(
                            "refusing --recreate: server pid {pid} did not terminate; \
                             stop it manually and retry"
                        );
                    }
                }
            } else {
                // The pid was reused by an unrelated process or belongs to a
                // different workspace; never signal it and refuse cleanup.
                anyhow::bail!(
                    "refusing --recreate: recorded server pid {pid} does not belong to \
                     this workspace; remove {} manually and retry",
                    pid_path.display()
                );
            }
        }
        ServerPidRecord::Absent => {}
    }
    if server_socket_is_live(&socket_path) {
        anyhow::bail!(
            "refusing --recreate: a server is still listening on {}; \
             stop it manually and retry",
            socket_path.display()
        );
    }
    remove_server_artifact(&socket_path)?;
    remove_server_artifact(&pid_path)?;
    info!("Cleaned up server socket and pid");
    Ok(())
}

fn remove_server_artifact(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

/// Clear server artifacts that no live server owns.
///
/// `serve` keeps its pid record after exiting, so a record naming a dead process
/// is the tombstone a failed start leaves behind rather than a leftover. Clearing
/// it here -- even when no socket is present -- is what keeps the previous run's
/// tombstone from being read as this run's server dying during startup.
fn prepare_server_socket_for_start(project_dir: &Path) -> Result<()> {
    let pid_path = project_dir.join(".exo/server.pid");
    if server_pid_is_alive(&pid_path) {
        return Ok(());
    }

    remove_server_artifact(&project_dir.join(".exo/server.sock"))?;
    remove_server_artifact(&pid_path)?;
    Ok(())
}

/// Why a waiting `init` can stop waiting: the server is already gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerStartupFailure {
    /// The server process has exited, so no socket will ever answer.
    ProcessExited(i32),
    /// A socket exists but nothing is listening, so it is a dead server's
    /// leftover rather than a server still coming up.
    SocketNotListening,
}

impl ServerStartupFailure {
    /// The report a human needs, rather than a budget timeout that hides it.
    fn describe(&self, project_dir: &Path) -> String {
        match self {
            Self::ProcessExited(pid) => format!(
                "exomonad serve (pid {pid}) exited before the server became healthy. \
                 Read the Server window of the ExoMonad tmux session for the reason it exited."
            ),
            Self::SocketNotListening => format!(
                "A server socket exists at {} but nothing is listening on it, so the server \
                 that created it is gone. Run `exomonad init --recreate` to clear it.",
                project_dir.join(".exo/server.sock").display()
            ),
        }
    }
}

/// Watches the `exomonad serve` process a startup wait is waiting for.
///
/// The pid is latched so it survives a server that exits and a successor that
/// overwrites the record mid-wait: `serve` keeps its record on exit, so a dead
/// pid read from disk is already decisive, and latching additionally decides the
/// case where the record changes under us while the server we were watching is
/// the one that died.
#[derive(Debug, Default)]
struct ServerStartupWatch {
    /// The first live server pid this wait saw, held for the rest of the wait.
    observed_pid: Option<i32>,
}

impl ServerStartupWatch {
    /// Note the server pid if one is recorded and nothing has been latched yet.
    ///
    /// `init` clears a stale record before it starts a server, so a pid seen
    /// here belongs to the server this wait is watching.
    fn observe(&mut self, project_dir: &Path) {
        if self.observed_pid.is_some() {
            return;
        }
        if let ServerPidRecord::Pid(pid) =
            read_server_pid_record(&project_dir.join(".exo/server.pid"))
        {
            self.observed_pid = Some(pid);
        }
    }

    /// Detect a server that has already given up.
    ///
    /// The latched pid's death is decisive. So is a socket file that nothing
    /// accepts on, which is a dead server's leftover from a run that was killed
    /// rather than one that exited. Neither an absent nor an unreadable record
    /// proves anything on its own: the server may not have written a parsable
    /// record yet, and the socket may not exist yet either.
    fn failure(&mut self, project_dir: &Path) -> Option<ServerStartupFailure> {
        self.observe(project_dir);
        if let Some(pid) = self.observed_pid.filter(|pid| pid_is_dead(*pid)) {
            return Some(ServerStartupFailure::ProcessExited(pid));
        }
        let socket_path = project_dir.join(".exo/server.sock");
        (socket_path.exists() && !server_socket_is_live(&socket_path))
            .then_some(ServerStartupFailure::SocketNotListening)
    }
}

/// Sleep until the next health poll, or fail once the deadline has passed.
async fn sleep_until_next_poll(deadline: Instant) -> Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let sleep_duration = SERVER_HEALTH_POLL_INTERVAL.min(remaining);
    anyhow::ensure!(
        !sleep_duration.is_zero(),
        "startup budget elapsed before the next poll"
    );
    tokio::time::sleep(sleep_duration).await;
    Ok(())
}

/// Report why the server will never come up, rather than a budget timeout.
///
/// The failure is logged before it is returned so the reason survives in the
/// run's log even where only a terse exit status is reported.
fn server_startup_failure_error(
    failure: &ServerStartupFailure,
    project_dir: &Path,
) -> anyhow::Error {
    let reason = failure.describe(project_dir);
    error!(reason = %reason, "Server startup failed");
    anyhow::anyhow!("{reason}")
}

pub async fn wait_for_server_socket(project_dir: &Path) -> Result<()> {
    let deadline = Instant::now() + SERVER_STARTUP_TIMEOUT;
    wait_for_server_socket_until(project_dir, deadline, SERVER_STARTUP_TIMEOUT).await
}

/// The wait `wait_for_server_socket` performs, with an explicit deadline.
///
/// A server that exits during startup leaves a socket nothing will answer on, so
/// both the socket-appearance wait and the health wait stop as soon as the
/// server is provably gone. Waiting out the budget in that case reported a
/// timeout for a process that had already exited, which is what made a dead
/// server indistinguishable from a slow one.
async fn wait_for_server_socket_until(
    project_dir: &Path,
    deadline: Instant,
    timeout_dur: Duration,
) -> Result<()> {
    let socket_path = project_dir.join(".exo/server.sock");
    let mut watch = ServerStartupWatch::default();
    while Instant::now() < deadline {
        // Observe before branching on the socket: the socket appearing is exactly
        // when the server has finished starting, so that is the last poll at which
        // a live pid can be latched for a server that dies moments later.
        watch.observe(project_dir);
        if socket_path.exists() {
            return wait_for_server_health_until(project_dir, &mut watch, deadline).await;
        }
        if let Some(failure) = watch.failure(project_dir) {
            return Err(server_startup_failure_error(&failure, project_dir));
        }
        let _ = sleep_until_next_poll(deadline).await;
    }

    anyhow::bail!(
        "Server socket not found at {} after {}s.",
        socket_path.display(),
        timeout_dur.as_secs()
    )
}

/// Wait for the server to answer `/health` over its socket.
///
/// The health endpoint does real work — resolving the WASM plugin — so a socket
/// that is up can still take seconds to answer. The budget covers that; it does
/// not cover a server that has already exited, which is reported on sight.
async fn wait_for_server_health_until(
    project_dir: &Path,
    watch: &mut ServerStartupWatch,
    deadline: Instant,
) -> Result<()> {
    let socket_path = project_dir.join(".exo/server.sock");
    let client = uds_client::ServerClient::new(socket_path.to_path_buf());
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let check_timeout = remaining.min(SERVER_HEALTH_CHECK_TIMEOUT);
        if tokio::time::timeout(check_timeout, client.is_healthy())
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        if let Some(failure) = watch.failure(project_dir) {
            return Err(server_startup_failure_error(&failure, project_dir));
        }
        if sleep_until_next_poll(deadline).await.is_err() {
            break;
        }
    }

    anyhow::bail!(
        "Server socket exists but health check failed after {}s. The server is running but not \
         answering /health; check its log in .exo/logs/ and the Server window.",
        SERVER_STARTUP_TIMEOUT.as_secs()
    )
}

fn report_observability_health(project_dir: &Path) {
    match exomonad_core::services::read_sink_health(project_dir) {
        Ok(Some(health)) => info!(
            status = %health.measurement_status,
            accepted_events = health.accepted_event_count,
            rejected_events = health.rejected_event_count,
            write_failures = health.write_failure_count,
            last_successful_seq = ?health.last_successful_seq,
            "structured observability startup health"
        ),
        Ok(None) => warn!(
            "structured observability startup health is unknown; sink-health.json is not available yet"
        ),
        Err(error) => warn!(%error, "could not read structured observability startup health"),
    }
}

/// Parse agent type from CLI string.
fn parse_agent_type(s: &str) -> Result<AgentType> {
    let value = s.trim().to_lowercase();
    if value == ["ge", "mini"].concat() {
        anyhow::bail!(
            "{}",
            exomonad_core::services::agent_control::AGENT_TYPE_DEPRECATION_MESSAGE
        );
    }
    match value.as_str() {
        "claude" | "claude-code" => Ok(AgentType::Claude),
        "opencode" | "opencode-cli" => Ok(AgentType::OpenCode),
        "codex" => Ok(AgentType::Codex),
        "shoal" => Ok(AgentType::Shoal),
        _ => anyhow::bail!(
            "Unknown agent type: {}. Valid values: claude, opencode, codex, shoal",
            s
        ),
    }
}

fn apply_worker_route_overrides(
    config: &mut Config,
    worker_harness: Option<&str>,
    worker_model: Option<String>,
    worker_effort: Option<EffortLevel>,
) -> Result<()> {
    if let Some(harness) = worker_harness {
        config.spawn_agent_type = parse_agent_type(harness)?;
        config.spawn_agent_type_source = crate::config::RouteValueSource::Cli;
    }
    if let Some(model) = worker_model {
        let model = model.trim().to_string();
        if model.is_empty() {
            anyhow::bail!("--worker-model must contain a non-empty model identifier");
        }
        config.worker_model = Some(model);
        config.worker_model_source = crate::config::RouteValueSource::Cli;
    }
    if let Some(effort) = worker_effort {
        config.worker_effort_level = ResolvedEffort::from_cli(effort);
    }
    Ok(())
}

fn agent_type_str(t: AgentType) -> &'static str {
    match t {
        AgentType::Claude => "claude",
        AgentType::OpenCode => "opencode",
        AgentType::Codex => "codex",
        AgentType::Shoal => "shoal",
        AgentType::Process => "process",
    }
}

fn log_ignored_effort(role: &str, agent_type: AgentType, effort: &str) {
    if matches!(agent_type, AgentType::Shoal) {
        info!(
            role,
            harness = agent_type_str(agent_type),
            effort,
            "Configured effort is ignored because this harness has no stable effort interface"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_model::REJECTED_SCAFFOLD_MODEL;
    use crate::config::{
        validate_session_name, SessionNameSource, SessionNameTooLong,
        DEFAULT_TL_DISPATCH_RETRY_BASE_DELAY_SECONDS, DEFAULT_TL_DISPATCH_RETRY_LIMIT,
        DEFAULT_TL_DISPATCH_RETRY_MAX_DELAY_SECONDS, TMUX_SESSION_MAX_CHARS,
    };
    use crate::stale_invocation::{ProcessObservation, TmuxObservation};
    use exomonad_test_support::{
        assert_fixture_git_root, init_fixture_git_repository, run_fixture_git_command,
        TmuxTestServer,
    };
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    const LIVE_PROJECT_CONFIG: &str = "root_agent_type = 'opencode'\nmodel = 'opencode-go/glm-5.3-flash'\ntl_effort_level = 'high'\nspawn_agent_type = 'opencode'\nworker_model = 'opencode-go/deepseek-v4.1-flash'\nworker_effort_level = 'high'\n[reviewer]\nagent_type = 'opencode'\nmodel = 'opencode-go/glm-5.3-flash'\neffort_level = 'high'\n";

    fn load_project_config() -> (tempfile::TempDir, Config) {
        let project = tempfile::tempdir().unwrap();
        let exo = project.path().join(".exo");
        std::fs::create_dir_all(&exo).unwrap();
        std::fs::write(exo.join("config.toml"), LIVE_PROJECT_CONFIG).unwrap();
        let config = Config::discover_from(project.path(), &|_| None).unwrap();
        (project, config)
    }

    fn apply_repeated_reviewer_flags(config: &mut Config) {
        config.reviewer.agent_type = AgentType::OpenCode;
        config.reviewer_agent_type_source = RouteValueSource::Cli;
        config.reviewer.model = Some("opencode-go/glm-5.3-flash".to_string());
        config.reviewer_model_source = RouteValueSource::Cli;
        config.reviewer_effort_level = ResolvedEffort::from_cli(EffortLevel::High);
    }

    #[test]
    fn init_repeating_project_values_as_flags_agrees_with_the_served_identity() {
        let (_project, serve_config) = load_project_config();
        let mut init_config = serve_config.clone();
        apply_worker_route_overrides(
            &mut init_config,
            Some("opencode"),
            Some("opencode-go/deepseek-v4.1-flash".to_string()),
            Some(EffortLevel::High),
        )
        .unwrap();
        apply_repeated_reviewer_flags(&mut init_config);

        assert_eq!(
            serve_config.routing_configuration_fingerprint(),
            init_config.routing_configuration_fingerprint()
        );
        let serve_worker = serve_config
            .resolve_role_route(
                "worker",
                None,
                &crate::config::RoleRouteOverrides::default(),
                None,
            )
            .unwrap();
        let init_worker = init_config
            .resolve_role_route(
                "worker",
                None,
                &crate::config::RoleRouteOverrides::default(),
                None,
            )
            .unwrap();
        assert_eq!(
            serve_worker.configuration_fingerprint,
            init_worker.configuration_fingerprint
        );
        assert_eq!(serve_worker.agent_type, init_worker.agent_type);
        assert_eq!(serve_worker.model, init_worker.model);
        assert_eq!(serve_worker.effort.level, init_worker.effort.level);
    }

    #[test]
    fn genuine_worker_overrides_change_the_init_identity() {
        let (_project, serve_config) = load_project_config();
        let baseline = serve_config.routing_configuration_fingerprint();
        for (name, harness, model, effort) in [
            (
                "model-only",
                "opencode",
                "opencode-go/other-model",
                EffortLevel::High,
            ),
            (
                "effort-only",
                "opencode",
                "opencode-go/deepseek-v4.1-flash",
                EffortLevel::Max,
            ),
            (
                "harness-only",
                "codex",
                "opencode-go/deepseek-v4.1-flash",
                EffortLevel::High,
            ),
        ] {
            let mut overridden = serve_config.clone();
            apply_worker_route_overrides(
                &mut overridden,
                Some(harness),
                Some(model.to_string()),
                Some(effort),
            )
            .unwrap();
            assert_ne!(
                baseline,
                overridden.routing_configuration_fingerprint(),
                "{name} override must not reuse the served identity"
            );
        }
    }

    #[test]
    fn preflight_accepts_only_the_exact_accepted_identity() {
        assert_eq!(
            compare_role_configuration_identities(
                "sha256:v2:same".to_string(),
                Some("sha256:v2:same".to_string())
            )
            .unwrap(),
            "sha256:v2:same"
        );
        for observed in [
            Some(
                "sha256:v1:0381301c6d4d364fd4a3de0a062c65d5fcda0f850d4d7013bf4422f63bd345a4"
                    .to_string(),
            ),
            Some("sha256:v2:different".to_string()),
            None,
        ] {
            let error =
                compare_role_configuration_identities("sha256:v2:expected".to_string(), observed)
                    .unwrap_err();
            let preflight = error
                .downcast_ref::<RoleConfigurationPreflightError>()
                .expect("preflight errors stay structured");
            assert!(matches!(
                preflight.kind(),
                "role_configuration_not_accepted" | "role_configuration_unavailable"
            ));
        }
    }

    #[test]
    fn preflight_mismatch_kind_is_distinct_from_a_role_model_conflict() {
        let error = compare_role_configuration_identities(
            "sha256:v2:expected".to_string(),
            Some("sha256:v2:received".to_string()),
        )
        .unwrap_err();
        let preflight = error
            .downcast_ref::<RoleConfigurationPreflightError>()
            .unwrap();
        assert_eq!(preflight.kind(), "role_configuration_not_accepted");
        assert!(preflight.to_string().contains("sha256:v2:expected"));
        assert!(preflight.to_string().contains("sha256:v2:received"));
        assert!(!preflight
            .to_string()
            .contains("conflicts with the accepted role route"));
    }

    #[test]
    fn preflight_absent_server_identity_is_an_explicit_refusal() {
        let error = compare_role_configuration_identities("sha256:v2:expected".to_string(), None)
            .unwrap_err();
        let preflight = error
            .downcast_ref::<RoleConfigurationPreflightError>()
            .unwrap();
        assert_eq!(preflight.kind(), "role_configuration_unavailable");
    }

    // --- R1: the preflight proof is the only way to release a controller ---

    const INIT_SOURCE: &str = include_str!("init.rs");

    fn production_source() -> &'static str {
        let tests = INIT_SOURCE
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("the test module must follow the production source");
        &INIT_SOURCE[..tests]
    }

    async fn serve_health_once(
        socket: &Path,
        body: serde_json::Value,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let body = serde_json::to_string(&body).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        })
    }

    fn accepted_health(identity: &str) -> serde_json::Value {
        serde_json::json!({
            "wasm_hash": "unit-test",
            "role_route_configuration": {
                "identity": identity,
                "provenance": {
                    "worker": {"harness": "project_config", "model": "project_config", "effort": "config"}
                }
            }
        })
    }

    async fn project_with_socket() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".exo")).unwrap();
        project
    }

    #[tokio::test]
    async fn preflight_returns_a_proof_when_the_server_identity_matches() {
        let project = project_with_socket().await;
        let config = Config::default();
        let expected = config.routing_configuration_fingerprint();
        let server = serve_health_once(
            &project.path().join(".exo/server.sock"),
            accepted_health(&expected),
        )
        .await;

        let accepted = ensure_server_accepts_role_configuration(project.path(), &config)
            .await
            .expect("matching identity must produce a proof");

        assert_eq!(accepted.identity(), expected);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn preflight_yields_no_proof_for_a_different_server_identity() {
        let project = project_with_socket().await;
        let config = Config::default();
        let server = serve_health_once(
            &project.path().join(".exo/server.sock"),
            accepted_health("sha256:v2:some-other-configuration"),
        )
        .await;

        let error = ensure_server_accepts_role_configuration(project.path(), &config)
            .await
            .expect_err("a different identity must not produce a proof");
        server.await.unwrap();

        let preflight = error
            .downcast_ref::<RoleConfigurationPreflightError>()
            .unwrap();
        assert_eq!(preflight.kind(), "role_configuration_not_accepted");
        assert!(preflight
            .to_string()
            .contains(&config.routing_configuration_fingerprint()));
        assert!(preflight
            .to_string()
            .contains("sha256:v2:some-other-configuration"));
    }

    #[tokio::test]
    async fn preflight_yields_no_proof_when_the_server_omits_its_identity() {
        let project = project_with_socket().await;
        let config = Config::default();
        let server = serve_health_once(
            &project.path().join(".exo/server.sock"),
            serde_json::json!({"wasm_hash": "old-binary"}),
        )
        .await;

        let error = ensure_server_accepts_role_configuration(project.path(), &config)
            .await
            .expect_err("an absent identity must not produce a proof");
        server.await.unwrap();

        let preflight = error
            .downcast_ref::<RoleConfigurationPreflightError>()
            .unwrap();
        assert_eq!(preflight.kind(), "role_configuration_unavailable");
    }

    #[tokio::test]
    async fn preflight_yields_no_proof_when_the_health_transport_fails() {
        let project = project_with_socket().await;
        let config = Config::default();

        let error = ensure_server_accepts_role_configuration(project.path(), &config)
            .await
            .expect_err("an unreachable server must not produce a proof");
        let preflight = error
            .downcast_ref::<RoleConfigurationPreflightError>()
            .unwrap();
        assert_eq!(preflight.kind(), "role_configuration_unavailable");
        assert!(preflight.to_string().contains("health request failed"));
    }

    #[test]
    fn controller_release_requires_the_accepted_role_configuration_proof() {
        assert!(
            production_source()
                .contains("accepted_role_configuration: &AcceptedRoleConfiguration,"),
            "launch_tl_recovery must take the proof value so a missing preflight cannot compile"
        );
    }

    #[test]
    fn the_preflight_is_invoked_exactly_at_the_two_release_entry_points() {
        // One definition plus the existing-session and fresh-session call
        // sites. A deletion or an extra bypass call changes this count.
        assert_eq!(
            production_source()
                .matches("ensure_server_accepts_role_configuration(")
                .count(),
            3,
            "expected the definition and exactly two controller-release preflights"
        );
    }

    #[test]
    fn the_proof_type_is_only_constructed_inside_the_preflight_module() {
        let source = production_source();
        let start = source
            .find("mod accepted_role_configuration {")
            .expect("the preflight proof module must exist");
        let end = source[start..]
            .find("/// The single acceptance rule")
            .expect("the proof module must end before the comparison rule")
            + start;
        let constructions: Vec<usize> = source
            .match_indices("AcceptedRoleConfiguration {")
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            constructions.len(),
            5,
            "expected the struct/impl headers, the preflight construction, and the test-only helper"
        );
        for index in constructions {
            assert!(
                (start..end).contains(&index),
                "AcceptedRoleConfiguration must not be constructed outside its proof module"
            );
        }
    }

    #[test]
    fn the_preflight_compares_before_it_can_produce_a_proof() {
        let source = production_source();
        let start = source
            .find("pub async fn ensure_server_accepts_role_configuration")
            .unwrap();
        let end = start
            + source[start..]
                .find("/// Test-only proof")
                .expect("the preflight body must precede the test-only helper");
        let body = &source[start..end];
        let compare = body
            .find("compare_role_configuration_identities(")
            .expect("the preflight must call the one comparison rule");
        let construct = body
            .find("Ok(AcceptedRoleConfiguration {")
            .expect("the preflight must construct the proof");
        assert!(
            compare < construct,
            "the proof must be built only after the identities agree"
        );
    }

    #[test]
    fn preflight_never_accepts_a_case_or_prefix_variant_of_the_identity() {
        for observed in [
            "SHA256:V2:expected",
            "sha256:v2:expecte",
            "sha256:v2:expected ",
            "sha256:v2:expected\n",
        ] {
            assert!(
                compare_role_configuration_identities(
                    "sha256:v2:expected".to_string(),
                    Some(observed.to_string())
                )
                .is_err(),
                "{observed:?} must never be accepted as the exact identity"
            );
        }
    }

    #[test]
    fn preflight_v1_receipts_are_never_the_current_identity() {
        for observed in [
            "sha256:v1:0381301c6d4d364fd4a3de0a062c65d5fcda0f850d4d7013bf4422f63bd345a4",
            "sha256:v1:73ef11c4b8f80a2e599e13d7a045e6a819a868034a6fccd84e740d2a2715e041",
        ] {
            assert!(compare_role_configuration_identities(
                "sha256:v2:0381301c6d4d364fd4a3de0a062c65d5fcda0f850d4d7013bf4422f63bd345a4"
                    .to_string(),
                Some(observed.to_string())
            )
            .is_err());
        }
    }

    #[test]
    fn accepted_proof_reports_exactly_the_identity_the_server_accepted() {
        let proof = accepted_role_configuration_for_unit_test("sha256:v2:accepted");
        assert_eq!(proof.identity(), "sha256:v2:accepted");
        assert_eq!(
            proof,
            accepted_role_configuration_for_unit_test("sha256:v2:accepted")
        );
        assert_ne!(
            proof,
            accepted_role_configuration_for_unit_test("sha256:v2:different")
        );
    }

    #[test]
    fn backfilled_capability_covers_the_models_the_policy_names() {
        // A policy the operator widened past the scaffold's model is the case
        // this exists for: rating only one hard-coded model left the project
        // stuck at `missing capability entry for codex/<model>`.
        let dir = tempfile::tempdir().unwrap();
        let policy = dir.path().join(".exo/harness_policy.toml");
        std::fs::create_dir_all(policy.parent().unwrap()).unwrap();
        std::fs::write(
            &policy,
            "[roles.worker]\nallow = [\"codex/resolved-model\", \"claude/sonnet\"]\n",
        )
        .unwrap();

        ensure_harness_capability(dir.path()).unwrap();

        let content =
            std::fs::read_to_string(dir.path().join(".exo/harness_capability.toml")).unwrap();
        let ratings: toml::Value = toml::from_str(&content).unwrap();
        let table = ratings.get("capabilities").unwrap().as_table().unwrap();
        for harness in ["codex/resolved-model", "claude/sonnet"] {
            assert!(table.contains_key(harness), "no rating for {harness}");
        }
    }

    #[test]
    fn backfill_is_idempotent_and_leaves_an_existing_map_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".exo")).unwrap();
        std::fs::write(
            dir.path().join(".exo/harness_policy.toml"),
            "[roles.tl]\nallow = [\"codex/some-model\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".exo/harness_capability.toml"),
            "hand-rated = true\n",
        )
        .unwrap();

        ensure_harness_capability(dir.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join(".exo/harness_capability.toml")).unwrap(),
            "hand-rated = true\n"
        );
    }

    #[test]
    fn backfill_refuses_a_policy_with_no_harness_to_rate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".exo")).unwrap();
        std::fs::write(
            dir.path().join(".exo/harness_policy.toml"),
            "min_rounds = 1\n",
        )
        .unwrap();

        let error = ensure_harness_capability(dir.path())
            .unwrap_err()
            .to_string();

        assert!(error.contains("no [roles] table"), "{error}");
        assert!(
            !dir.path().join(".exo/harness_capability.toml").exists(),
            "a refused backfill must not leave a half-written map"
        );
    }

    #[test]
    fn backfill_never_introduces_the_rejected_model() {
        // The backfill must rate what the policy names. If the policy does name
        // the rejected model, that is the operator's hand-authored file and
        // `exomonad new` refuses it; what must never happen is the backfill
        // substituting one of its own.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".exo")).unwrap();
        std::fs::write(
            dir.path().join(".exo/harness_policy.toml"),
            "[roles.tl]\nallow = [\"codex/supported-model\"]\n",
        )
        .unwrap();

        ensure_harness_capability(dir.path()).unwrap();

        let content =
            std::fs::read_to_string(dir.path().join(".exo/harness_capability.toml")).unwrap();
        assert!(!content.contains(REJECTED_SCAFFOLD_MODEL), "{content}");
    }

    #[test]
    fn codex_protocol_delivery_is_prompt_independent() {
        for role in ["dev", "worker", "reviewer", "tl"] {
            let protocol = exomonad_core::services::agent_control::codex_role_instructions(
                role,
                Some("SENTINEL ROOT PROTOCOL"),
            );
            assert!(protocol.contains("SENTINEL ROOT PROTOCOL"), "role {role}");
            assert!(protocol.contains("ExoMonad"), "role {role}");
            assert!(!protocol.contains("task-only initial prompt"));
        }
    }

    /// The Python TL controller is the project's root controller. It consumes
    /// `.exo/tl-loop/plan.json` and dispatches children, so normal startup must
    /// not generate an interactive Codex root TL configuration in the project
    /// root — there is no Codex root agent to configure.
    #[test]
    fn python_controller_startup_generates_no_codex_root_tl_config() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path();

        // The only init-owned writer of a Codex config is the companion path.
        // With no companions configured, nothing provisions a Codex agent.
        let config = Config {
            companions: Vec::new(),
            root_agent_type: AgentType::Codex,
            ..Config::default()
        };
        write_tl_loop_identity(project_dir, "main").unwrap();
        append_init_invocation_log(
            project_dir,
            &config,
            &["exomonad".to_string(), "init".to_string()],
            SessionMode::Continue,
        )
        .unwrap();

        assert!(
            !project_dir.join(".codex/config.toml").exists(),
            "the Python TL controller must not be given a Codex root configuration"
        );
        assert!(
            !project_dir
                .join(".exo/agents/root/.codex/config.toml")
                .exists(),
            "the root TL identity must not be given a Codex configuration"
        );
    }

    fn codex_companion_config(
        role: &str,
        codex_home: &std::path::Path,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path();
        std::env::set_var("CODEX_HOME", codex_home);
        let role_dir = project_dir.join(".exo/roles/sentinel/context");
        std::fs::create_dir_all(&role_dir).unwrap();
        std::fs::write(role_dir.join(format!("{role}.md")), "SENTINEL ROLE CONTEXT").unwrap();

        let agent_dir = project_dir.join(format!(".exo/agents/companion-{role}"));
        std::fs::create_dir_all(&agent_dir).unwrap();
        let config = Config {
            wasm_name: "sentinel".to_string(),
            ..Config::default()
        };
        write_codex_companion_config(
            &config,
            project_dir,
            &agent_dir,
            &format!("companion-{role}"),
            role,
            None,
        )
        .unwrap();
        (tmp, agent_dir)
    }

    /// The companion path used to write `.codex/config.toml` and stop, leaving
    /// the companion's Codex project and hooks untrusted for its whole life.
    #[test]
    #[serial_test::serial]
    fn codex_companion_config_creates_matching_trust_state() {
        let codex_home = tempfile::tempdir().unwrap();
        let home = codex_home.path().to_path_buf();
        for role in ["dev", "worker", "reviewer"] {
            let (tmp, agent_dir) = codex_companion_config(role, &home);
            let config_path = agent_dir.join(".codex/config.toml");
            assert!(config_path.exists(), "role {role} wrote no Codex config");

            let user: toml::Value = toml::from_str(
                &std::fs::read_to_string(home.join("config.toml")).expect("user config written"),
            )
            .expect("valid Codex user config TOML");
            let project = agent_dir.display().to_string();
            assert_eq!(
                user["projects"][&project]["trust_level"].as_str(),
                Some("trusted"),
                "role {role} companion must be a trusted Codex project"
            );
            let key_source = config_path.display().to_string();
            for event in ["pre_tool_use", "post_tool_use", "stop"] {
                let key = format!("{key_source}:{event}:0:0");
                assert!(
                    user["hooks"]["state"][&key]["trusted_hash"]
                        .as_str()
                        .is_some_and(|hash| hash.starts_with("sha256:")),
                    "role {role} companion is missing hook trust under {key}"
                );
            }
            drop(tmp);
        }
        std::env::remove_var("CODEX_HOME");
    }

    /// A companion receives the same role protocol and role context a spawned
    /// agent of that role receives, because both go through one lifecycle.
    #[test]
    #[serial_test::serial]
    fn codex_companion_uses_the_shared_role_instructions() {
        let codex_home = tempfile::tempdir().unwrap();
        let home = codex_home.path().to_path_buf();
        let (_tmp, agent_dir) = codex_companion_config("worker", &home);
        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(agent_dir.join(".codex/config.toml")).unwrap())
                .expect("valid Codex config TOML");
        let instructions = parsed["developer_instructions"]
            .as_str()
            .expect("developer instructions are rendered");

        let expected = exomonad_core::services::agent_control::codex_role_instructions(
            "worker",
            Some("SENTINEL ROLE CONTEXT"),
        );
        assert_eq!(instructions.trim(), expected.trim());
        assert!(instructions.contains("SENTINEL ROLE CONTEXT"));
        std::env::remove_var("CODEX_HOME");
    }

    #[test]
    fn reviewer_max_rounds_tmux_args_set_or_clear_session_override() {
        assert_eq!(
            reviewer_max_rounds_tmux_args("demo", Some(7)),
            vec![
                "set-environment",
                "-t",
                "demo",
                REVIEWER_MAX_ROUNDS_ENV,
                "7"
            ]
        );
        assert_eq!(
            reviewer_max_rounds_tmux_args("demo", None),
            vec![
                "set-environment",
                "-t",
                "demo",
                "-u",
                REVIEWER_MAX_ROUNDS_ENV
            ]
        );
    }

    #[test]
    fn a_session_override_is_held_to_the_same_limit_as_the_config() {
        // `--session` creates the session under a name the server never reads,
        // so an over-long override is refused here rather than accepted into a
        // session the server cannot probe.
        let accepted = validate_session_name(
            "a".repeat(TMUX_SESSION_MAX_CHARS),
            SessionNameSource::CommandLine,
            std::path::PathBuf::from("--session"),
        )
        .expect("an override exactly at the limit is valid");
        assert_eq!(accepted.name.len(), TMUX_SESSION_MAX_CHARS);

        let failure = validate_session_name(
            "a".repeat(TMUX_SESSION_MAX_CHARS + 1),
            SessionNameSource::CommandLine,
            std::path::PathBuf::from("--session"),
        )
        .expect_err("an over-long override must fail closed");
        let error = failure
            .downcast_ref::<SessionNameTooLong>()
            .expect("the override reports the typed session-name error");
        assert_eq!(error.source, SessionNameSource::CommandLine);
        assert!(error.to_string().contains("--session"));
    }

    #[test]
    fn watcher_dashboard_command_creates_log_file() {
        let tmp = tempfile::tempdir().unwrap();
        let command = watcher_dashboard_command(tmp.path()).unwrap();
        let log_path = tmp.path().join(".exo/logs/watcher.log");

        assert!(log_path.exists());
        assert_eq!(command, "exomonad watch");
    }

    #[test]
    fn redact_init_argv_redacts_sensitive_flag_values() {
        let redacted = redact_init_argv(vec![
            "exomonad".to_string(),
            "init".to_string(),
            "--worker".to_string(),
            "opencode".to_string(),
            "--api-key".to_string(),
            "secret-value".to_string(),
            "--token=abc123".to_string(),
        ]);

        assert_eq!(
            redacted,
            vec![
                "exomonad".to_string(),
                "init".to_string(),
                "--worker".to_string(),
                "opencode".to_string(),
                "--api-key".to_string(),
                "<redacted>".to_string(),
                "--token=<redacted>".to_string(),
            ]
        );
    }

    #[test]
    fn append_init_invocation_log_records_resolved_worker_type() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config {
            tmux_session: "RustDebuggerRepo".to_string(),
            root_agent_type: AgentType::Claude,
            spawn_agent_type: AgentType::OpenCode,
            model: Some("sonnet".to_string()),
            ..Config::default()
        };
        config.reviewer.agent_type = AgentType::Codex;
        config.opencode.worker_model = Some("opencode-go/deepseek-v4-pro".to_string());

        append_init_invocation_log(
            tmp.path(),
            &config,
            &[
                "exomonad".to_string(),
                "init".to_string(),
                "--worker".to_string(),
                "opencode".to_string(),
            ],
            SessionMode::Continue,
        )
        .unwrap();

        let log = std::fs::read_to_string(tmp.path().join(".exo/logs/init.jsonl")).unwrap();
        let value: serde_json::Value = serde_json::from_str(log.trim()).unwrap();

        assert_eq!(value["resolved"]["root_agent_type"], "claude");
        assert_eq!(value["resolved"]["spawn_agent_type"], "opencode");
        assert_eq!(value["resolved"]["reviewer_agent_type"], "codex");
        assert_eq!(value["session_mode"], "continue");
        assert_eq!(
            value["resolved"]["opencode_worker_model"],
            "opencode-go/deepseek-v4-pro"
        );
        assert_eq!(value["argv"][2], "--worker");
    }

    #[test]
    fn session_mode_resolves_default_and_explicit_choices() {
        assert_eq!(
            SessionMode::resolve(false, false, false).unwrap(),
            SessionMode::Continue
        );
        assert_eq!(
            SessionMode::resolve(true, false, false).unwrap(),
            SessionMode::Start
        );
        assert_eq!(
            SessionMode::resolve(false, true, false).unwrap(),
            SessionMode::Continue
        );
        assert_eq!(
            SessionMode::resolve(false, false, true).unwrap(),
            SessionMode::Recreate
        );
    }

    #[test]
    fn session_mode_rejects_conflicting_flags_by_name() {
        let error = SessionMode::resolve(true, true, false).unwrap_err();
        assert!(error.to_string().contains("--start"));
        assert!(error.to_string().contains("--continue"));
    }

    #[test]
    fn session_mode_record_is_atomic_and_readable() {
        let tmp = tempfile::tempdir().unwrap();
        record_session_mode(tmp.path(), SessionMode::Start).unwrap();
        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join(".exo/tl-loop/session-mode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(value["session_mode"], "start");
        assert!(!tmp.path().join(".exo/tl-loop/session-mode.tmp").exists());
    }

    #[test]
    fn continue_cleanup_suggestion_is_advisory_and_cannot_apply() {
        let request = clean::continue_cleanup_request();
        assert_eq!(request.target, None);
        assert!(request.sweep);
        assert!(!request.apply);

        let receipt = exomonad_core::services::CleanupReceipt {
            schema_version: 1,
            operation_id: "operation".to_string(),
            plan_id: "plan".to_string(),
            started_at: 1,
            finished_at: 2,
            dry_run: true,
            operator_reason: None,
            preserve_unique_commits: false,
            entries: vec![exomonad_core::services::CleanupReceiptEntry {
                candidate_id: "candidate".to_string(),
                agent_name: "leaf".to_string(),
                agent_slug: "leaf-slug".to_string(),
                identity_snapshot: None,
                recovered_provenance: None,
                pull_request: None,
                branch: None,
                status: exomonad_core::services::CleanupReceiptStatus::WouldClean,
                actions: Vec::new(),
                reason: None,
                dirty_evidence: None,
                codex_trust: None,
            }],
        };
        let suggestion = clean::continue_suggestion(&receipt).unwrap();
        assert!(suggestion.contains("1 verified cleanup candidate(s)"));
        assert!(suggestion.contains("exomonad clean --sweep --apply"));
    }

    fn write_test_invocation(
        agent_dir: &Path,
        invocation_id: &str,
        runtime_agent_id: &str,
        branch: &str,
        slice_id: &str,
    ) {
        std::fs::create_dir_all(agent_dir).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let record = runtime
            .block_on(exomonad_core::services::agent_control::start_invocation(
                agent_dir,
                AgentType::Codex,
                exomonad_core::services::agent_control::InvocationTrigger::Spawn,
                exomonad_core::domain::RoutingInfo::window(
                    exomonad_core::services::tmux_ipc::WindowId::parse("@42").unwrap(),
                ),
                None,
                None,
            ))
            .unwrap();
        let mut value = serde_json::to_value(record).unwrap();
        value["invocation_id"] = serde_json::json!(invocation_id);
        value["runtime_agent_id"] = serde_json::json!(runtime_agent_id);
        value["branch"] = serde_json::json!(branch);
        value["slice_id"] = serde_json::json!(slice_id);
        std::fs::write(
            agent_dir.join(exomonad_core::services::agent_control::INVOCATION_FILENAME),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn test_publication(
        agent_name: &str,
        invocation_id: &str,
        branch: &str,
        slice_id: &str,
    ) -> PublishedHead {
        PublishedHead {
            pr_number: 43,
            head_branch: branch.to_owned(),
            base_branch: "main".to_owned(),
            head_sha: "head-sha".to_owned(),
            author_agent: Some(agent_name.to_owned()),
            author_role: Some("dev".to_owned()),
            provenance: exomonad_core::services::pr_registry::PublicationProvenance::LedgerOwned,
            slice_id: Some(slice_id.to_owned()),
            invocation_id: Some(invocation_id.to_owned()),
            invocation_trigger: None,
            invocation_runtime: None,
            invocation_succession: Vec::new(),
        }
    }

    #[test]
    fn continue_preserves_matching_invocation_identity_even_when_pane_is_dead() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("leaf-codex");
        write_test_invocation(
            &agent_dir,
            "invocation-1",
            "leaf-codex",
            "feature/leaf",
            "slice-a",
        );

        let decision = classify_agent(
            &agent_dir,
            &[test_publication(
                "leaf-codex",
                "invocation-1",
                "feature/leaf",
                "slice-a",
            )],
        );
        assert_eq!(
            decision,
            AgentContinuation::Preserve {
                invocation_id: "invocation-1".to_owned()
            }
        );
        write_continuation_decision(&agent_dir, &decision).unwrap();
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(agent_dir.join("continuation.json")).unwrap())
                .unwrap();
        assert_eq!(persisted["classification"], "preserve");
        assert_eq!(persisted["invocation_id"], "invocation-1");
    }

    #[test]
    fn continue_recreates_missing_or_unverifiable_invocation_with_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing-agent");
        std::fs::create_dir_all(&missing).unwrap();
        assert_eq!(
            classify_agent(&missing, &[]),
            AgentContinuation::Recreate {
                reason: "invocation record is missing"
            }
        );

        let malformed = tmp.path().join("malformed-agent");
        std::fs::create_dir_all(&malformed).unwrap();
        std::fs::write(malformed.join("invocation.json"), b"{not-json").unwrap();
        assert_eq!(
            classify_agent(&malformed, &[]),
            AgentContinuation::Recreate {
                reason: "invocation record is malformed"
            }
        );

        let unmatched = tmp.path().join("unmatched-agent");
        write_test_invocation(
            &unmatched,
            "invocation-2",
            "unmatched-agent",
            "feature/other",
            "slice-b",
        );
        let decision = classify_agent(&unmatched, &[]);
        assert!(matches!(
            decision,
            AgentContinuation::Recreate {
                reason: "invocation has no matching verified publication ownership"
            }
        ));
        write_continuation_decision(&unmatched, &decision).unwrap();
        let first = std::fs::read(unmatched.join("continuation.json")).unwrap();
        write_continuation_decision(&unmatched, &decision).unwrap();
        assert_eq!(
            first,
            std::fs::read(unmatched.join("continuation.json")).unwrap()
        );
    }

    #[tokio::test]
    async fn continue_repairs_a_recordless_ordered_sub_tl_before_classification() {
        use exomonad_core::services::agent_control::{
            start_invocation_with_provenance_and_context_and_mode, InvocationIdentityContext,
            InvocationMode, InvocationTrigger,
        };
        use exomonad_core::services::tmux_ipc::{PaneId, WindowId};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let project = tempfile::tempdir().unwrap();
        let project_dir = project.path();
        let exo_dir = project_dir.join(".exo");
        std::fs::create_dir_all(exo_dir.join("agents/root")).unwrap();
        std::fs::create_dir_all(exo_dir.join("tl-loop")).unwrap();
        std::fs::write(
            exo_dir.join("agents/root/identity.json"),
            r#"{"birth_branch":"main"}"#,
        )
        .unwrap();
        std::fs::write(
            exo_dir.join("tl-loop/plan.snapshot"),
            br#"{"plan":{"sub_tls":[{"name":"stage","agent_id":"stage","plan":{}}]}}"#,
        )
        .unwrap();
        let spec = ordered_branch_specs(project_dir).unwrap().remove(0);
        write_matching_ordered_identity(project_dir, &spec);
        let agent_dir = exo_dir.join("agents/stage");
        assert!(!agent_dir.join("invocation.json").exists());
        let (preserved, recreated) = reconcile_agent_continuations(project_dir).await.unwrap();
        assert_eq!((preserved, recreated), (0, 0));
        assert!(!agent_dir.join("continuation.json").exists());

        let socket_path = exo_dir.join("server.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let project_for_server = project_dir.to_path_buf();
        let expected_worktree = spec.identity_worktree.to_string_lossy().into_owned();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            let body_start = loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "client closed before completing its request");
                request.extend_from_slice(&chunk[..read]);
                if let Some(index) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..body_start]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap();
            while request.len() < body_start + content_length {
                let read = stream.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "client closed before completing its request body");
                request.extend_from_slice(&chunk[..read]);
            }
            let request_text = String::from_utf8_lossy(&request);
            assert!(request_text.starts_with("POST /agents/tl/root/provision-sub-tl "));
            let body: serde_json::Value =
                serde_json::from_slice(&request[body_start..body_start + content_length]).unwrap();
            assert_eq!(body["agent_name"], "stage");
            assert_eq!(body["birth_branch"], "main.stage");
            assert_eq!(body["parent_branch"], "main");
            assert_eq!(body["slice_id"], "stage");
            assert_eq!(
                body["working_dir"],
                project_for_server
                    .join(".exo/worktrees/stage")
                    .to_string_lossy()
                    .as_ref()
            );

            let routing = exomonad_core::domain::RoutingInfo::window_pane(
                WindowId::parse("@71").unwrap(),
                PaneId::parse("%71").unwrap(),
            );
            let invocation = start_invocation_with_provenance_and_context_and_mode(
                &project_for_server.join(".exo/agents/stage"),
                AgentType::Codex,
                InvocationTrigger::Spawn,
                routing,
                None,
                None,
                None,
                None,
                Some(InvocationIdentityContext {
                    runtime_agent_id: Some("stage".to_owned()),
                    slice_id: Some("stage".to_owned()),
                    branch: Some("main.stage".to_owned()),
                    worktree: Some(expected_worktree),
                }),
                None,
                InvocationMode::Interactive,
            )
            .await
            .unwrap();
            let response = serde_json::to_vec(&serde_json::json!({
                "provisioned": true,
                "agent_name": "stage",
                "invocation_id": invocation.invocation_id,
            }))
            .unwrap();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        response.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.write_all(&response).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let controller_window = WindowId::parse("@71").unwrap();
        let controller_pane = PaneId::parse("%71").unwrap();
        assert_eq!(
            repair_ordered_sub_tl_invocations(
                project_dir,
                &socket_path,
                &controller_window,
                &controller_pane,
            )
            .await
            .unwrap(),
            1
        );
        server.await.unwrap();

        let invocation = read_invocation_conservatively(&agent_dir)
            .await
            .expect("repair must leave a valid invocation record");
        assert_eq!(invocation.trigger, InvocationTrigger::Spawn);
        assert_eq!(invocation.mode, InvocationMode::Interactive);
        assert_eq!(invocation.generation, 1);
        let (preserved, recreated) = reconcile_agent_continuations(project_dir).await.unwrap();
        assert_eq!((preserved, recreated), (1, 0));
        let continuation: serde_json::Value =
            serde_json::from_slice(&std::fs::read(agent_dir.join("continuation.json")).unwrap())
                .unwrap();
        assert_eq!(continuation["classification"], "preserve");
        assert_eq!(continuation["invocation_id"], invocation.invocation_id);
        assert!(!project_dir.join(".exo/tl-loop/plan.json").exists());
    }

    #[test]
    fn continue_accepts_invocation_succession_without_rewriting_current_id() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("leaf-codex");
        write_test_invocation(
            &agent_dir,
            "invocation-2",
            "leaf-codex",
            "feature/leaf",
            "slice-a",
        );
        let mut publication =
            test_publication("leaf-codex", "invocation-1", "feature/leaf", "slice-a");
        publication.invocation_succession.push(
            exomonad_core::services::pr_registry::InvocationSuccession {
                from_invocation_id: "invocation-1".to_owned(),
                to_invocation_id: "invocation-2".to_owned(),
                reason: exomonad_core::services::pr_registry::SuccessionReason::SessionRecreate,
                recorded_at: 1,
            },
        );
        assert_eq!(
            classify_agent(&agent_dir, &[publication]),
            AgentContinuation::Preserve {
                invocation_id: "invocation-2".to_owned()
            }
        );
    }

    #[test]
    fn continue_refuses_modified_plan_bytes_and_keeps_snapshot_stable() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = tmp.path().join(".exo/tl-loop/plan.json");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        let original = serde_json::to_vec(&serde_json::json!({
            "plan": {"leaves": []}
        }))
        .unwrap();
        std::fs::write(&plan, &original).unwrap();
        validate_or_record_plan_snapshot(tmp.path(), SessionMode::Start).unwrap();
        let snapshot = std::fs::read(plan_snapshot_path(tmp.path())).unwrap();
        assert_eq!(snapshot, std::fs::read(&plan).unwrap());

        let changed = serde_json::to_vec(&serde_json::json!({
            "plan": {"leaves": [{"name": "changed"}]}
        }))
        .unwrap();
        std::fs::write(&plan, changed).unwrap();
        let error =
            validate_or_record_plan_snapshot(tmp.path(), SessionMode::Continue).unwrap_err();
        assert!(error
            .to_string()
            .contains("differs from its persisted session snapshot"));
        assert!(error.to_string().contains("exomonad plan revise --dry-run"));
        assert!(error
            .to_string()
            .contains("exomonad plan reconcile --dry-run"));
        assert_eq!(
            snapshot,
            std::fs::read(plan_snapshot_path(tmp.path())).unwrap()
        );

        std::fs::write(&plan, snapshot).unwrap();
        validate_or_record_plan_snapshot(tmp.path(), SessionMode::Continue).unwrap();
    }

    #[test]
    fn continue_adopts_legacy_plan_then_rejects_later_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = tmp.path().join(".exo/tl-loop/plan.json");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        let original = b"{\"plan\":{\"leaves\":[]}}\n".to_vec();
        std::fs::write(&plan, &original).unwrap();

        validate_or_record_plan_snapshot(tmp.path(), SessionMode::Continue).unwrap();
        assert_eq!(std::fs::read(&plan).unwrap(), original);
        assert_eq!(
            std::fs::read(plan_snapshot_path(tmp.path())).unwrap(),
            original
        );

        std::fs::write(&plan, b"{\"plan\":{\"leaves\":[{\"name\":\"changed\"}]}}\n").unwrap();
        let error =
            validate_or_record_plan_snapshot(tmp.path(), SessionMode::Continue).unwrap_err();
        assert!(error
            .to_string()
            .contains("differs from its persisted session snapshot"));
        assert!(error.to_string().contains("exomonad plan revise --dry-run"));
        assert_eq!(
            std::fs::read(plan_snapshot_path(tmp.path())).unwrap(),
            original
        );
    }

    #[test]
    fn continue_refuses_missing_plan_when_snapshot_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = tmp.path().join(".exo/tl-loop/plan.json");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::fs::write(&plan, b"{\"plan\":{\"leaves\":[]}}\n").unwrap();
        validate_or_record_plan_snapshot(tmp.path(), SessionMode::Start).unwrap();
        std::fs::remove_file(&plan).unwrap();

        let error =
            validate_or_record_plan_snapshot(tmp.path(), SessionMode::Continue).unwrap_err();
        assert!(error
            .to_string()
            .contains("plan.json is missing while its persisted session snapshot exists"));
    }

    fn terminal_transition_fixture() -> (tempfile::TempDir, Vec<u8>, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#.to_vec();
        let requested = br#"{"plan":{"leaves":[{"name":"new"}]}}"#.to_vec();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, &requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), &original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(&original)),
        )
        .unwrap();
        (dir, original, requested)
    }

    #[test]
    fn recreate_plan_adopts_new_snapshot_and_digest_after_validation() {
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"recreated"}]}}"#;
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        let digest = plan_digest(requested);
        assert_eq!(
            apply_recreate_plan_after_validation(dir.path(), Some(requested), || Ok(())).unwrap(),
            Some(digest.clone())
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            requested
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{digest}\n")
        );
        assert_eq!(
            read_plan_transition(dir.path()).unwrap().unwrap(),
            (PLAN_TRANSITION_PHASE_PREPARED.to_owned(), None)
        );
        complete_recreate_plan_transition(dir.path(), None).unwrap();
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn rust_persists_waited_recreate_plan_identity() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = br#"{"plan":{"leaves":[{"name":"waited"}]}}"#;
        let digest = plan_digest(accepted);

        record_plan_snapshot_bytes(dir.path(), accepted, &digest).unwrap();

        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            accepted
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{digest}\n")
        );
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn recorder_repairs_missing_digest_for_matching_start_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = br#"{"plan":{"workers":[]}}"#;
        let digest = plan_digest(accepted);
        write_plan_snapshot(&plan_snapshot_path(dir.path()), accepted).unwrap();

        record_plan_snapshot_bytes(dir.path(), accepted, &digest).unwrap();
        record_plan_snapshot_bytes(dir.path(), accepted, &digest).unwrap();

        assert_eq!(read_plan_snapshot_digest(dir.path()).unwrap(), Some(digest));
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn recorder_rejects_conflicting_start_snapshot_and_digest() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = br#"{"plan":{"workers":[]}}"#;
        let changed = br#"{"plan":{"workers":[{"name":"changed"}]}}"#;
        let digest = plan_digest(accepted);
        write_plan_snapshot(&plan_snapshot_path(dir.path()), accepted).unwrap();
        assert!(
            record_plan_snapshot_bytes(dir.path(), changed, &plan_digest(changed))
                .unwrap_err()
                .to_string()
                .contains("immutable session snapshot")
        );
        write_plan_snapshot_digest(dir.path(), "wrong").unwrap();
        assert!(record_plan_snapshot_bytes(dir.path(), accepted, &digest)
            .unwrap_err()
            .to_string()
            .contains("snapshot identity differs"));
        assert_eq!(
            read_plan_snapshot_bytes(dir.path()).unwrap(),
            Some(accepted.to_vec())
        );
        assert_eq!(
            read_plan_snapshot_digest(dir.path()).unwrap(),
            Some("wrong".into())
        );
    }

    #[test]
    fn rust_rejects_waited_recreate_plan_with_wrong_identity() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = br#"{"plan":{"leaves":[{"name":"waited"}]}}"#;

        let error = record_plan_snapshot_bytes(dir.path(), accepted, "wrong").unwrap_err();

        assert!(error
            .to_string()
            .contains("does not match expected identity"));
        assert!(!plan_snapshot_path(dir.path()).exists());
        assert!(!plan_snapshot_digest_path(dir.path()).exists());
    }

    #[test]
    fn recreate_plan_failure_before_archive_restores_prior_checkpoint_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"recreated"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), "old checkpoint").unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        apply_recreate_plan_after_validation(dir.path(), Some(requested), || Ok(())).unwrap();

        assert_eq!(
            read_plan_transition(dir.path()).unwrap().unwrap().0,
            PLAN_TRANSITION_PHASE_PREPARED
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            requested
        );
        recover_plan_transition(dir.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("run.json")).unwrap(),
            "old checkpoint"
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{}\n", plan_digest(original))
        );
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn recreate_plan_commit_archives_prior_checkpoint_and_clears_transition() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"recreated"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), "old checkpoint").unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        apply_recreate_plan_after_validation(dir.path(), Some(requested), || Ok(())).unwrap();
        let (_, archive_name) = read_plan_transition(dir.path()).unwrap().unwrap();
        let archive_name = archive_name.expect("recreate should reserve the old root archive");
        let archive = dir.path().join(".exo/tl-loop").join(archive_name);

        complete_recreate_plan_transition(dir.path(), None).unwrap();

        assert!(!root.exists());
        assert_eq!(
            std::fs::read_to_string(archive.join("run.json")).unwrap(),
            "old checkpoint"
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            requested
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{}\n", plan_digest(requested))
        );
        assert!(!plan_transition_path(dir.path()).exists());
        assert!(!plan_transition_previous_snapshot_path(dir.path()).exists());
        assert!(!plan_transition_previous_digest_path(dir.path()).exists());
    }

    #[test]
    fn recreate_plan_archive_failure_rolls_back_adopted_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"recreated"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), "old checkpoint").unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        apply_recreate_plan_after_validation(dir.path(), Some(requested), || Ok(())).unwrap();
        complete_recreate_plan_transition(dir.path(), Some("archive")).unwrap_err();

        assert!(root.is_dir());
        assert_eq!(
            std::fs::read_to_string(root.join("run.json")).unwrap(),
            "old checkpoint"
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn recreate_plan_validation_failure_preserves_prior_identity_before_teardown() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"recreated"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), "old checkpoint").unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        let error = apply_recreate_plan_after_validation(dir.path(), Some(requested), || {
            anyhow::bail!("invalid requested WorkPlan")
        })
        .unwrap_err();

        assert!(error.to_string().contains("invalid requested WorkPlan"));
        assert!(root.exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{}\n", plan_digest(original))
        );
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn start_with_identical_terminal_plan_uses_continue_and_preserves_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let snapshot = br#"{"plan":{"leaves":[]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, snapshot).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), snapshot).unwrap();

        assert_eq!(
            resolve_start_plan(dir.path()).unwrap(),
            StartPlanDecision::Continue {
                validated_plan: snapshot.to_vec()
            }
        );
        assert_eq!(
            apply_start_plan(dir.path(), prepare_start_plan(dir.path()).unwrap()).unwrap(),
            SessionMode::Continue
        );
        assert!(root.exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            snapshot
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            plan_digest(snapshot) + "\n"
        );
    }

    #[test]
    fn start_with_changed_terminal_plan_archives_run_and_replaces_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"new"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();

        assert_eq!(
            apply_start_plan(dir.path(), prepare_start_plan(dir.path()).unwrap()).unwrap(),
            SessionMode::Start
        );
        assert!(!root.exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            requested
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            plan_digest(requested) + "\n"
        );
        let archives = std::fs::read_dir(dir.path().join(".exo/tl-loop"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("root.invalid-")
            })
            .collect::<Vec<_>>();
        assert_eq!(archives.len(), 1);
        assert!(archives[0].path().join("run.json").is_file());
    }

    #[test]
    fn start_with_changed_nonterminal_plan_fails_without_mutating_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"new"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_waiting"}}"#).unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();

        let error = prepare_start_plan(dir.path()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("requested plan differs"));
        assert!(message.contains("--continue"));
        assert!(message.contains("--recreate"));
        assert!(root.exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
    }

    #[test]
    fn start_plan_validation_failure_preserves_terminal_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, b"{not-json").unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();

        let decision = prepare_start_plan(dir.path()).unwrap();
        let error = apply_start_plan_after_validation(dir.path(), decision, || {
            anyhow::bail!("invalid requested WorkPlan")
        })
        .unwrap_err();

        assert!(error.to_string().contains("invalid requested WorkPlan"));
        assert!(root.exists());
        assert_eq!(
            std::fs::read(root.join("run.json")).unwrap(),
            br#"{"fsm":{"phase":"tl_done"}}"#
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
    }

    #[test]
    fn start_plan_apply_uses_validated_bytes_without_rereading_plan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let validated = br#"{"plan":{"leaves":[{"name":"validated"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, validated).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();

        let decision = prepare_start_plan(dir.path()).unwrap();
        std::fs::write(&plan, b"unvalidated bytes").unwrap();
        apply_start_plan(dir.path(), decision).unwrap();

        assert!(!root.exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            validated
        );
    }

    #[test]
    fn start_plan_snapshot_failure_preserves_terminal_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let requested = br#"{"plan":{"leaves":[{"name":"new"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::create_dir_all(dir.path().join(".exo/tl-loop/plan.tmp")).unwrap();

        let decision = prepare_start_plan(dir.path()).unwrap();
        assert!(apply_start_plan(dir.path(), decision).is_err());

        assert!(root.exists());
        let archives = std::fs::read_dir(dir.path().join(".exo/tl-loop"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("root.invalid-")
            })
            .count();
        assert_eq!(archives, 0);
    }

    #[test]
    fn continue_plan_apply_rejects_drift_after_classification() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let snapshot = br#"{"plan":{"leaves":[]}}"#;
        let changed = br#"{"plan":{"leaves":[{"name":"changed"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, snapshot).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), snapshot).unwrap();

        let decision = prepare_start_plan(dir.path()).unwrap();
        std::fs::write(&plan, changed).unwrap();
        let error = apply_start_plan(dir.path(), decision).unwrap_err();

        assert!(error.to_string().contains("changed after validation"));
        assert!(root.exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            snapshot
        );
    }

    #[test]
    fn continue_plan_apply_rejects_snapshot_drift_after_classification() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let snapshot = br#"{"plan":{"leaves":[]}}"#;
        let changed = br#"{"plan":{"leaves":[{"name":"changed"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, snapshot).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), snapshot).unwrap();

        let decision = prepare_start_plan(dir.path()).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), changed).unwrap();
        let error = apply_start_plan(dir.path(), decision).unwrap_err();

        assert!(error.to_string().contains("plan.snapshot changed"));
        assert!(root.exists());
    }

    #[test]
    fn start_plan_archive_failure_restores_snapshot_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"new"}]}}"#;
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        std::fs::write(&root, "not a checkpoint directory").unwrap();
        std::fs::write(&plan, requested).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        let decision = StartPlanDecision::NewRun {
            archive_terminal: true,
            validated_plan: Some(requested.to_vec()),
        };
        assert!(apply_start_plan(dir.path(), decision).is_err());

        assert_eq!(
            std::fs::read_to_string(&root).unwrap(),
            "not a checkpoint directory"
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{}\n", plan_digest(original))
        );
    }

    #[test]
    fn prepared_plan_transition_recovers_after_archive_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"new"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), "old checkpoint").unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        let archive = root_archive_path_at(dir.path(), 123).unwrap().unwrap();
        begin_plan_transition(
            dir.path(),
            Some(original),
            Some(&plan_digest(original)),
            Some(&archive),
        )
        .unwrap();
        apply_plan_snapshot(dir.path(), Some(requested), Some(&plan_digest(requested))).unwrap();
        archive_root_tl_run_to(dir.path(), &archive).unwrap();

        recover_plan_transition(dir.path()).unwrap();

        assert!(root.exists());
        assert_eq!(
            std::fs::read_to_string(root.join("run.json")).unwrap(),
            "old checkpoint"
        );
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            original
        );
        assert!(!plan_transition_path(dir.path()).exists());
        assert!(!archive.exists());
    }

    #[test]
    fn transition_failure_points_preserve_committed_state() {
        for failure in ["snapshot-write", "digest-write", "archive"] {
            let (dir, original, requested) = terminal_transition_fixture();
            let decision = StartPlanDecision::NewRun {
                archive_terminal: true,
                validated_plan: Some(requested.clone()),
            };

            let error = apply_start_plan_with_failure(dir.path(), decision, failure).unwrap_err();

            assert!(error
                .to_string()
                .contains("injected plan transition failure"));
            assert!(dir.path().join(".exo/tl-loop/root").exists());
            assert_eq!(
                std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
                original
            );
            assert_eq!(
                std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
                format!("{}\n", plan_digest(&original))
            );
            assert!(!plan_transition_path(dir.path()).exists());
        }

        for failure in [
            "backup-snapshot-delete",
            "backup-digest-delete",
            "journal-delete",
        ] {
            let (dir, _original, requested) = terminal_transition_fixture();
            let decision = StartPlanDecision::NewRun {
                archive_terminal: true,
                validated_plan: Some(requested.clone()),
            };

            let error = apply_start_plan_with_failure(dir.path(), decision, failure).unwrap_err();

            assert!(error
                .to_string()
                .contains("injected plan transition failure"));
            assert!(!dir.path().join(".exo/tl-loop/root").exists());
            assert_eq!(
                std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
                requested
            );
            assert_eq!(
                std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
                format!("{}\n", plan_digest(&requested))
            );
            assert!(plan_transition_path(dir.path()).exists());

            recover_plan_transition(dir.path()).unwrap();

            assert!(!plan_transition_path(dir.path()).exists());
            assert!(!plan_transition_previous_snapshot_path(dir.path()).exists());
            assert!(!plan_transition_previous_digest_path(dir.path()).exists());
        }
    }

    #[test]
    fn start_without_plan_clears_snapshot_for_wait_for_plan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let original = br#"{"plan":{"leaves":[]}}"#;
        let requested = br#"{"plan":{"leaves":[{"name":"waited"}]}}"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();

        let decision = prepare_start_plan(dir.path()).unwrap();
        assert_eq!(
            apply_start_plan(dir.path(), decision).unwrap(),
            SessionMode::Start
        );
        assert!(!root.exists());
        assert!(!plan_snapshot_path(dir.path()).exists());

        std::fs::write(&plan, requested).unwrap();
        validate_or_record_plan_snapshot(dir.path(), SessionMode::Continue).unwrap();
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            requested
        );
        validate_or_record_plan_snapshot(dir.path(), SessionMode::Continue).unwrap();
    }

    #[test]
    fn start_plan_identity_treats_formatting_changes_as_drift() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        let plan = dir.path().join(".exo/tl-loop/plan.json");
        let snapshot = br#"{"plan":{"leaves":[]}}"#;
        let reformatted = br#"{
  "plan": {"leaves": []}
}
"#;
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        std::fs::write(&plan, reformatted).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), snapshot).unwrap();

        assert_eq!(
            prepare_start_plan(dir.path()).unwrap(),
            StartPlanDecision::NewRun {
                archive_terminal: true,
                validated_plan: Some(reformatted.to_vec()),
            }
        );
    }

    #[test]
    fn recreate_plan_names_dirty_worktrees_and_protected_prs() {
        let plan = RecreatePlan {
            worktrees: vec![PathBuf::from(".exo/worktrees/leaf")],
            ordered_branches: Vec::new(),
            leaf_branches: Vec::new(),
            prs_to_close: vec![43],
            prs_to_remove: vec![43],
            protected: vec![ProtectedPr {
                number: 43,
                reason: "approved and CI-green".to_owned(),
            }],
            dirty_worktrees: vec![PathBuf::from(".exo/worktrees/leaf")],
        };
        let rendered = plan.render();
        assert!(rendered.contains(".exo/worktrees/leaf [DIRTY]"));
        assert!(rendered.contains("#43 (approved and CI-green)"));
    }

    fn ordered_test_spec(branch: &str, parent_branch: &str, agent_name: &str) -> OrderedBranchSpec {
        let worktree = PathBuf::from("/project/.exo/worktrees").join(agent_name);
        OrderedBranchSpec {
            branch: branch.to_owned(),
            parent_branch: parent_branch.to_owned(),
            parent_agent: if parent_branch == "main" {
                "root".to_owned()
            } else {
                parent_branch
                    .rsplit('.')
                    .next()
                    .unwrap_or("root")
                    .to_owned()
            },
            agent_name: agent_name.to_owned(),
            slice_id: agent_name.to_owned(),
            run_scope: vec!["root".to_owned()],
            identity_worktree: worktree.clone(),
            worktree,
        }
    }

    fn ordered_test_observation(
        identity: OrderedIdentityState,
        unique_commits: Option<u64>,
    ) -> OrderedBranchObservation {
        OrderedBranchObservation {
            branch_exists: true,
            agent_dir_exists: false,
            identity,
            worktree_exists: false,
            worktree_branch: None,
            attached_worktree: None,
            dirty_worktree: false,
            live_invocation: false,
            invocation_note: None,
            legacy_invocation_evidence: None,
            stale_invocation: None,
            durable_slice: DurableSliceState::Unknown,
            unique_commits,
            publications: Vec::new(),
            protected_publications: Vec::new(),
        }
    }

    #[test]
    fn same_plan_orphan_branch_is_provably_disposable() {
        let cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            ordered_test_observation(OrderedIdentityState::Missing, Some(0)),
            &[],
        )
        .unwrap();

        assert_eq!(cleanup.action, OrderedBranchAction::Remove);
        assert!(cleanup.render().contains("main.stage -> remove"));
        assert!(cleanup.render().contains("identity=missing"));
        assert!(cleanup.render().contains("unique_commits=0"));

        let mut worktree_observation =
            ordered_test_observation(OrderedIdentityState::Missing, Some(0));
        worktree_observation.worktree_exists = true;
        worktree_observation.worktree_branch = Some("main.stage".to_owned());
        let worktree_cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            worktree_observation,
            &[],
        )
        .unwrap();
        assert!(worktree_cleanup
            .gate()
            .is_some_and(|gate| gate.contains("without a durable identity")));
    }

    #[test]
    fn nested_orphan_branch_uses_its_exact_parent() {
        let cleanup = ordered_branch_action(
            ordered_test_spec("main.parent.child", "main.parent", "child"),
            ordered_test_observation(OrderedIdentityState::Missing, Some(0)),
            &[],
        )
        .unwrap();

        assert_eq!(cleanup.spec.parent_branch, "main.parent");
        assert_eq!(cleanup.action, OrderedBranchAction::Remove);
    }

    #[test]
    fn mismatched_identity_is_a_named_recovery_gate() {
        let cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            ordered_test_observation(OrderedIdentityState::Mismatched, Some(0)),
            &[],
        )
        .unwrap();

        assert_eq!(
            cleanup.gate(),
            Some("durable identity does not match the same-plan owner")
        );
        assert!(cleanup.render().contains("preserve [GATE:"));
    }

    #[test]
    fn live_invocation_of_an_unskipped_stage_is_still_preserved() {
        for durable_slice in [
            DurableSliceState::Unknown,
            DurableSliceState::Other,
            DurableSliceState::Merged,
        ] {
            let mut observation = ordered_test_observation(OrderedIdentityState::Matching, Some(0));
            observation.live_invocation = true;
            observation.durable_slice = durable_slice;
            let cleanup = ordered_branch_action(
                ordered_test_spec("main.stage", "main", "stage"),
                observation,
                &[],
            )
            .unwrap();
            assert_eq!(
                cleanup.gate(),
                Some("live ordered controller invocation"),
                "only a durably skipped slice may ignore a live invocation ({durable_slice:?})"
            );
        }
    }

    #[test]
    fn skipped_stage_keeps_commit_and_dirty_worktree_gates() {
        let mut unverified = ordered_test_observation(OrderedIdentityState::Matching, Some(1));
        unverified.live_invocation = true;
        unverified.durable_slice = DurableSliceState::Skipped;
        let cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            unverified,
            &[],
        )
        .unwrap();
        assert!(cleanup
            .gate()
            .is_some_and(|gate| gate.contains("unique commits")));

        let mut dirty = ordered_test_observation(OrderedIdentityState::Matching, Some(0));
        dirty.live_invocation = true;
        dirty.durable_slice = DurableSliceState::Skipped;
        dirty.dirty_worktree = true;
        let cleanup =
            ordered_branch_action(ordered_test_spec("main.stage", "main", "stage"), dirty, &[])
                .unwrap();
        assert_eq!(cleanup.gate(), Some("dirty ordered controller worktree"));
    }

    #[test]
    fn durable_ordered_slice_state_reads_the_exact_run_scope() {
        let temp = tempfile::tempdir().unwrap();
        write_durable_run_slices(
            temp.path(),
            &["root"],
            serde_json::json!({
                "inner": {"id": "inner", "status": "merged"},
                "outer": {"id": "outer", "status": "merged"}
            }),
        );
        write_durable_run_slices(
            temp.path(),
            &["root", "outer"],
            serde_json::json!({
                "inner": {"id": "inner", "status": "skipped"}
            }),
        );
        let mut spec = ordered_test_spec("main.outer.inner", "main.outer", "inner");
        spec.slice_id = "inner".to_owned();
        spec.run_scope = vec!["root".to_owned(), "outer".to_owned()];

        assert_eq!(
            durable_ordered_slice_state(temp.path(), &spec),
            DurableSliceState::Skipped,
            "a nested slice must be read from its own run checkpoint"
        );

        spec.run_scope = vec!["root".to_owned()];
        assert_eq!(
            durable_ordered_slice_state(temp.path(), &spec),
            DurableSliceState::Merged,
            "a same-named slice in another scope must not be borrowed"
        );
    }

    #[test]
    fn unique_commits_and_publications_are_preserved() {
        let mut unique = ordered_test_observation(OrderedIdentityState::Missing, Some(1));
        let unique_cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            unique.clone(),
            &[],
        )
        .unwrap();
        assert!(unique_cleanup
            .gate()
            .is_some_and(|gate| gate.contains("unique commits")));

        unique.unique_commits = Some(0);
        unique.publications = vec![43];
        unique.protected_publications = vec![43];
        let published = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            unique,
            &[],
        )
        .unwrap();
        assert!(published
            .gate()
            .is_some_and(|gate| gate.contains("publication evidence")));
        assert!(published.render().contains("#43 [PROTECTED]"));
    }

    fn write_matching_ordered_identity(project_dir: &Path, spec: &OrderedBranchSpec) {
        let dir = project_dir.join(".exo/agents").join(&spec.agent_name);
        std::fs::create_dir_all(&dir).unwrap();
        let value = serde_json::json!({
            "agent_name": spec.agent_name,
            "slug": spec.agent_name,
            "agent_type": "codex",
            "birth_branch": spec.branch,
            "parent_branch": spec.parent_branch,
            "working_dir": spec.identity_worktree,
            "display_name": format!("🤖 {}", spec.agent_name),
            "topology": "worktree_per_agent",
            "model": null,
            "effort": null,
            "ledger_owned": true,
            "slice_id": spec.slice_id,
        });
        std::fs::write(
            dir.join("identity.json"),
            serde_json::to_string(&value).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn scheduled_publication_disposal_authorizes_branch_removal() {
        let mut observation = ordered_test_observation(OrderedIdentityState::Missing, Some(0));
        observation.publications = vec![43];
        observation.protected_publications = vec![43];

        let cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            observation,
            &[43],
        )
        .unwrap();

        assert_eq!(cleanup.action, OrderedBranchAction::Remove);
    }

    fn write_published_head(project_dir: &Path, publication: &PublishedHead) {
        write_published_heads(project_dir, std::slice::from_ref(publication));
    }

    /// Write one durable run checkpoint so gate derivation can be exercised
    /// against the same state the Python controller persists.
    fn write_durable_run_slices(project_dir: &Path, run_scope: &[&str], slices: serde_json::Value) {
        let mut dir = project_dir.join(".exo/tl-loop");
        for segment in run_scope {
            dir.push(segment);
        }
        std::fs::create_dir_all(&dir).unwrap();
        let document = serde_json::json!({
            "run_id": run_scope.last().copied().unwrap_or("root"),
            "fsm": {"phase": "tl_running"},
            "slices": slices,
        });
        std::fs::write(
            dir.join("run.json"),
            serde_json::to_string_pretty(&document).unwrap(),
        )
        .unwrap();
    }

    fn write_published_heads(project_dir: &Path, publications: &[PublishedHead]) {
        let dir = project_dir.join(".exo");
        std::fs::create_dir_all(&dir).unwrap();
        let document = serde_json::json!({
            "schema_version": 2,
            "heads": publications,
        });
        std::fs::write(
            dir.join("published-heads.json"),
            serde_json::to_string_pretty(&document).unwrap(),
        )
        .unwrap();
    }

    fn ordered_repo_spec(project_dir: &Path, branch: &str) -> OrderedBranchSpec {
        let agent_name = branch.rsplit('.').next().unwrap().to_owned();
        OrderedBranchSpec {
            branch: branch.to_owned(),
            parent_branch: "main".to_owned(),
            parent_agent: "root".to_owned(),
            slice_id: agent_name.clone(),
            run_scope: vec!["root".to_owned()],
            identity_worktree: project_dir.join(".exo/worktrees").join(&agent_name),
            worktree: project_dir.join(".exo/worktrees").join(&agent_name),
            agent_name,
        }
    }

    fn init_ordered_repo() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(temp.path().join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
        run_git(&["branch", "main.stage"]);
        temp
    }

    fn ordered_repo_plan(spec: OrderedBranchSpec) -> RecreatePlan {
        RecreatePlan {
            worktrees: Vec::new(),
            ordered_branches: vec![OrderedBranchCleanup {
                spec,
                observation: ordered_test_observation(OrderedIdentityState::Missing, Some(0)),
                action: OrderedBranchAction::Remove,
            }],
            leaf_branches: Vec::new(),
            prs_to_close: Vec::new(),
            prs_to_remove: Vec::new(),
            protected: Vec::new(),
            dirty_worktrees: Vec::new(),
        }
    }

    #[tokio::test]
    async fn merged_publication_record_does_not_block_branch_cleanup() {
        let temp = init_ordered_repo();
        let spec = ordered_repo_spec(temp.path(), "main.stage");
        write_published_head(
            temp.path(),
            &test_publication("stage", "invocation", "main.stage", "stage"),
        );
        let mut plan = ordered_repo_plan(spec);
        // A merged or already-closed PR has nothing to close, but its record is
        // still scheduled for removal, so it must not gate branch cleanup.
        plan.prs_to_remove = vec![43];

        destroy_recreate_resources(temp.path(), &Config::default(), &plan, false)
            .await
            .unwrap();

        assert!(!git_branch_exists(temp.path(), "main.stage").unwrap());
    }

    #[tokio::test]
    async fn publication_closure_failure_preserves_ordered_branch() {
        let temp = init_ordered_repo();
        let spec = ordered_repo_spec(temp.path(), "main.stage");
        write_published_head(
            temp.path(),
            &test_publication("stage", "invocation", "main.stage", "stage"),
        );
        let mut plan = ordered_repo_plan(spec);
        plan.prs_to_close = vec![43];
        plan.prs_to_remove = vec![43];

        let error = destroy_recreate_resources(temp.path(), &Config::default(), &plan, false)
            .await
            .unwrap_err();

        // PR closure is attempted before local ownership removal, so any
        // closure failure (client, repository resolution, or the API call)
        // leaves the branch in place for a safe retry.
        let _ = error;
        assert!(git_branch_exists(temp.path(), "main.stage").unwrap());
    }

    #[test]
    fn interrupted_disposal_identity_residue_is_provably_disposable() {
        let mut observation = ordered_test_observation(OrderedIdentityState::Matching, None);
        observation.branch_exists = false;
        observation.agent_dir_exists = true;

        let cleanup = ordered_branch_action(
            ordered_test_spec("main.stage", "main", "stage"),
            observation,
            &[],
        )
        .unwrap();

        assert_eq!(cleanup.action, OrderedBranchAction::Remove);
    }

    #[tokio::test]
    async fn interrupted_disposal_is_completed_idempotently() {
        let temp = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(temp.path().join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
        run_git(&["branch", "main.stage"]);

        let spec = OrderedBranchSpec {
            branch: "main.stage".to_owned(),
            parent_branch: "main".to_owned(),
            parent_agent: "root".to_owned(),
            agent_name: "stage".to_owned(),
            slice_id: "stage".to_owned(),
            run_scope: vec!["root".to_owned()],
            identity_worktree: temp.path().join(".exo/worktrees/stage"),
            worktree: temp.path().join(".exo/worktrees/stage"),
        };
        write_matching_ordered_identity(temp.path(), &spec);
        // Simulate a crash after the branch was deleted but before the durable
        // identity was removed.
        run_git(&["branch", "-D", "main.stage"]);

        let plan = RecreatePlan {
            worktrees: Vec::new(),
            ordered_branches: vec![OrderedBranchCleanup {
                spec: spec.clone(),
                observation: ordered_test_observation(OrderedIdentityState::Matching, None),
                action: OrderedBranchAction::Remove,
            }],
            leaf_branches: Vec::new(),
            prs_to_close: Vec::new(),
            prs_to_remove: Vec::new(),
            protected: Vec::new(),
            dirty_worktrees: Vec::new(),
        };

        destroy_recreate_resources(temp.path(), &Config::default(), &plan, false)
            .await
            .unwrap();

        let identity = temp.path().join(".exo/agents/stage/identity.json");
        assert!(!identity.exists());
    }

    #[tokio::test]
    async fn gate_in_later_branch_preserves_earlier_branch() {
        let temp = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(temp.path().join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
        run_git(&["branch", "main.first"]);
        run_git(&["branch", "main.second"]);
        run_git(&["checkout", "-q", "main.second"]);
        std::fs::write(temp.path().join("unique"), "unique\n").unwrap();
        run_git(&["add", "unique"]);
        run_git(&["commit", "-q", "-m", "unique"]);
        run_git(&["checkout", "-q", "main"]);

        let first = OrderedBranchSpec {
            branch: "main.first".to_owned(),
            parent_branch: "main".to_owned(),
            parent_agent: "root".to_owned(),
            agent_name: "first".to_owned(),
            slice_id: "first".to_owned(),
            run_scope: vec!["root".to_owned()],
            identity_worktree: temp.path().join(".exo/worktrees/first"),
            worktree: temp.path().join(".exo/worktrees/first"),
        };
        let second = OrderedBranchSpec {
            branch: "main.second".to_owned(),
            parent_branch: "main".to_owned(),
            parent_agent: "root".to_owned(),
            agent_name: "second".to_owned(),
            slice_id: "second".to_owned(),
            run_scope: vec!["root".to_owned()],
            identity_worktree: temp.path().join(".exo/worktrees/second"),
            worktree: temp.path().join(".exo/worktrees/second"),
        };
        let plan = RecreatePlan {
            worktrees: Vec::new(),
            ordered_branches: vec![
                OrderedBranchCleanup {
                    spec: first,
                    observation: ordered_test_observation(OrderedIdentityState::Missing, Some(0)),
                    action: OrderedBranchAction::Remove,
                },
                OrderedBranchCleanup {
                    spec: second,
                    observation: ordered_test_observation(OrderedIdentityState::Missing, Some(1)),
                    action: OrderedBranchAction::Remove,
                },
            ],
            leaf_branches: Vec::new(),
            prs_to_close: Vec::new(),
            prs_to_remove: Vec::new(),
            protected: Vec::new(),
            dirty_worktrees: Vec::new(),
        };

        let error = destroy_recreate_resources(temp.path(), &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("main.second"));
        // Revalidation of the later branch must complete before any mutation.
        assert!(git_branch_exists(temp.path(), "main.first").unwrap());
    }

    #[tokio::test]
    async fn ordered_branch_cleanup_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(temp.path().join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
        run_git(&["branch", "main.stage"]);

        let spec = OrderedBranchSpec {
            branch: "main.stage".to_owned(),
            parent_branch: "main".to_owned(),
            parent_agent: "root".to_owned(),
            agent_name: "stage".to_owned(),
            slice_id: "stage".to_owned(),
            run_scope: vec!["root".to_owned()],
            identity_worktree: temp.path().join(".exo/worktrees/stage"),
            worktree: temp.path().join(".exo/worktrees/stage"),
        };
        let plan = RecreatePlan {
            worktrees: Vec::new(),
            ordered_branches: vec![OrderedBranchCleanup {
                spec,
                observation: ordered_test_observation(OrderedIdentityState::Missing, Some(0)),
                action: OrderedBranchAction::Remove,
            }],
            leaf_branches: Vec::new(),
            prs_to_close: Vec::new(),
            prs_to_remove: Vec::new(),
            protected: Vec::new(),
            dirty_worktrees: Vec::new(),
        };

        destroy_recreate_resources(temp.path(), &Config::default(), &plan, false)
            .await
            .unwrap();
        destroy_recreate_resources(temp.path(), &Config::default(), &plan, false)
            .await
            .unwrap();
        assert!(!git_branch_exists(temp.path(), "main.stage").unwrap());
    }

    #[tokio::test]
    async fn recreate_plan_detects_identityless_same_plan_branch() {
        let temp = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(temp.path())
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(temp.path().join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
        run_git(&["branch", "main.stage"]);
        let plan_path = temp.path().join(".exo/tl-loop/plan.snapshot");
        std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
        std::fs::write(
            plan_path,
            br#"{"plan":{"sub_tls":[{"name":"stage","order":1,"plan":{}}]}}"#,
        )
        .unwrap();

        let plan = build_recreate_plan(temp.path(), &Config::default(), false)
            .await
            .unwrap();

        assert_eq!(plan.ordered_branches.len(), 1);
        assert_eq!(plan.ordered_branches[0].spec.branch, "main.stage");
        assert_eq!(plan.ordered_branches[0].action, OrderedBranchAction::Remove);
        assert!(plan.render().contains("main.stage -> remove"));
    }

    #[tokio::test]
    async fn recreate_ignores_stale_live_invocation_for_durably_skipped_stage() {
        let temp = init_ordered_repo();
        let plan_path = temp.path().join(".exo/tl-loop/plan.snapshot");
        std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
        std::fs::write(
            &plan_path,
            br#"{"plan":{"sub_tls":[{"name":"stage","order":1,"plan":{}}]}}"#,
        )
        .unwrap();
        write_durable_run_slices(
            temp.path(),
            &["root"],
            serde_json::json!({
                "stage": {"id": "stage", "status": "skipped", "branch": "main.stage"}
            }),
        );
        let spec = ordered_repo_spec(temp.path(), "main.stage");
        write_matching_ordered_identity(temp.path(), &spec);
        let agent_dir = temp.path().join(".exo/agents/stage");
        std::fs::create_dir_all(&agent_dir).unwrap();
        exomonad_core::services::agent_control::start_invocation(
            &agent_dir,
            AgentType::Codex,
            exomonad_core::services::agent_control::InvocationTrigger::Spawn,
            exomonad_core::domain::RoutingInfo::window(
                exomonad_core::services::tmux_ipc::WindowId::parse("@42").unwrap(),
            ),
            None,
            None,
        )
        .await
        .unwrap();

        let plan = build_recreate_plan(temp.path(), &Config::default(), false)
            .await
            .unwrap();

        assert_eq!(plan.ordered_branches.len(), 1);
        assert!(
            plan.ordered_branches[0].observation.live_invocation,
            "the fixture must reproduce a stale live invocation record"
        );
        assert_eq!(
            plan.ordered_branches[0].action,
            OrderedBranchAction::Remove,
            "{}",
            plan.render()
        );
        assert!(plan.render().contains("main.stage -> remove"));
    }

    #[tokio::test]
    async fn recreate_still_gates_live_invocation_for_a_durably_running_stage() {
        let temp = init_ordered_repo();
        let plan_path = temp.path().join(".exo/tl-loop/plan.snapshot");
        std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
        std::fs::write(
            &plan_path,
            br#"{"plan":{"sub_tls":[{"name":"stage","order":1,"plan":{}}]}}"#,
        )
        .unwrap();
        write_durable_run_slices(
            temp.path(),
            &["root"],
            serde_json::json!({
                "stage": {"id": "stage", "status": "spawned", "branch": "main.stage"}
            }),
        );
        let spec = ordered_repo_spec(temp.path(), "main.stage");
        write_matching_ordered_identity(temp.path(), &spec);
        let agent_dir = temp.path().join(".exo/agents/stage");
        std::fs::create_dir_all(&agent_dir).unwrap();
        exomonad_core::services::agent_control::start_invocation(
            &agent_dir,
            AgentType::Codex,
            exomonad_core::services::agent_control::InvocationTrigger::Spawn,
            exomonad_core::domain::RoutingInfo::window(
                exomonad_core::services::tmux_ipc::WindowId::parse("@42").unwrap(),
            ),
            None,
            None,
        )
        .await
        .unwrap();

        let plan = build_recreate_plan(temp.path(), &Config::default(), false)
            .await
            .unwrap();

        assert_eq!(plan.ordered_branches.len(), 1);
        let gate = plan.ordered_branches[0]
            .gate()
            .expect("a live invocation with no process proof must gate");
        assert!(
            gate.contains("live ordered controller invocation")
                && gate.contains("no recorded process identity"),
            "the gate must name exactly what is unprovable: {gate}"
        );
        assert!(plan.render().contains("invocation="));
    }

    fn stale_invocation_ordered_fixture() -> (tempfile::TempDir, OrderedBranchSpec, PathBuf) {
        let temp = init_ordered_repo();
        let plan_path = temp.path().join(".exo/tl-loop/plan.snapshot");
        std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
        std::fs::write(
            &plan_path,
            br#"{"plan":{"sub_tls":[{"name":"stage","order":1,"plan":{}}]}}"#,
        )
        .unwrap();
        write_durable_run_slices(
            temp.path(),
            &["root"],
            serde_json::json!({
                "stage": {"id": "stage", "status": "spawned", "branch": "main.stage"}
            }),
        );
        let spec = ordered_repo_spec(temp.path(), "main.stage");
        write_matching_ordered_identity(temp.path(), &spec);
        let agent_dir = temp.path().join(".exo/agents/stage");
        std::fs::create_dir_all(&agent_dir).unwrap();
        (temp, spec, agent_dir)
    }

    /// Write a raw recorded-running invocation so the fixture can carry
    /// process-identity evidence that the current code path would otherwise
    /// only add after a real pane launch.
    fn write_recorded_running_invocation(
        agent_dir: &Path,
        process: Option<serde_json::Value>,
    ) -> Vec<u8> {
        let mut value = serde_json::json!({
            "invocation_id": "inv-stale-1608",
            "runtime": "codex",
            "trigger": "spawn",
            "mode": "interactive",
            "routing": {"window_id": "@42"},
            "started_at": 1_790_000_000u64,
            "ended_at": null,
            "status": "running",
            "generation": 3,
            "branch": "main.stage",
            "worktree": ".exo/worktrees/stage",
        });
        if let Some(process) = process {
            value["process"] = process;
        }
        let bytes = serde_json::to_vec_pretty(&value).unwrap();
        std::fs::write(agent_dir.join("invocation.json"), &bytes).unwrap();
        bytes
    }

    fn recorded_boot_id() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .expect("Linux test host exposes the boot id")
            .trim()
            .to_owned()
    }

    fn stale_probe(tmux: TmuxObservation, process: ProcessObservation) -> LivenessProbe {
        LivenessProbe::stubbed(tmux, process, None)
    }

    fn absent_tmux() -> TmuxObservation {
        TmuxObservation::Absent {
            detail: "no server running on /tmp/tmux-test".to_owned(),
        }
    }

    fn dead_process() -> ProcessObservation {
        ProcessObservation::Dead {
            detail: "PID 999999999 is absent from /proc".to_owned(),
        }
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn stale_invocation_recreate_recovers_confirmed_dead_process_when_tmux_absent() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({
                "pid": 999_999_999u32,
                "start_ticks": 41u64,
                "boot_id": recorded_boot_id(),
            })),
        );
        // TmuxTestServer owns the process-global EXOMONAD_TMUX_SOCKET turn and
        // points it at a socket with no server, which is a real proven absence.
        let _tmux = TmuxTestServer::new();

        let plan = build_recreate_plan(temp.path(), &Config::default(), false)
            .await
            .unwrap();

        let branch = &plan.ordered_branches[0];
        assert!(
            !branch.observation.live_invocation,
            "a proven-stale invocation must not gate: {}",
            plan.render()
        );
        assert_eq!(
            branch.action,
            OrderedBranchAction::Remove,
            "{}",
            plan.render()
        );
        assert!(plan.render().contains("stale invocation inv-stale-1608"));
        assert!(plan.render().contains("tmux server absent"));
    }

    #[tokio::test]
    async fn stale_invocation_gate_keeps_a_live_recorded_process() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );

        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(
                absent_tmux(),
                ProcessObservation::Live {
                    observed_start_ticks: 77,
                },
            ),
        )
        .await
        .unwrap();

        let gate = plan.ordered_branches[0].gate().expect("live process gates");
        assert!(gate.contains("still running"), "{gate}");
        assert!(plan.render().contains("invocation="));
    }

    #[tokio::test]
    async fn stale_invocation_gate_keeps_missing_process_identity() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(&agent_dir, None);

        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(absent_tmux(), dead_process()),
        )
        .await
        .unwrap();

        let gate = plan.ordered_branches[0]
            .gate()
            .expect("missing process identity gates");
        assert!(gate.contains("no recorded process identity"), "{gate}");
    }

    #[tokio::test]
    async fn stale_invocation_gate_keeps_unprovable_recorded_process() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );

        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(
                absent_tmux(),
                ProcessObservation::Unprovable {
                    detail: "PID 4242 could not be inspected: Permission denied".to_owned(),
                },
            ),
        )
        .await
        .unwrap();

        let gate = plan.ordered_branches[0]
            .gate()
            .expect("an unreadable process gates");
        assert!(gate.contains("liveness is unprovable"), "{gate}");
        assert!(gate.contains("Permission denied"), "{gate}");
    }

    #[tokio::test]
    async fn stale_invocation_gate_keeps_inaccessible_tmux() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );

        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(
                TmuxObservation::Inaccessible {
                    detail: "error connecting to socket (Permission denied)".to_owned(),
                },
                ProcessObservation::Dead {
                    detail: "PID 4242 is absent from /proc".to_owned(),
                },
            ),
        )
        .await
        .unwrap();

        let gate = plan.ordered_branches[0]
            .gate()
            .expect("an inaccessible tmux socket gates");
        assert!(gate.contains("absence is unprovable"), "{gate}");
        assert!(gate.contains("Permission denied"), "{gate}");
    }

    #[tokio::test]
    async fn stale_invocation_gate_keeps_running_tmux_server() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );

        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(
                TmuxObservation::Running {
                    detail: "tmux server PID 900 is running".to_owned(),
                },
                dead_process(),
            ),
        )
        .await
        .unwrap();

        let gate = plan.ordered_branches[0]
            .gate()
            .expect("a running tmux server gates");
        assert!(gate.contains("absence is not established"), "{gate}");
    }

    #[tokio::test]
    async fn stale_invocation_recovered_pid_reuse_is_proven_stale() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );

        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(
                absent_tmux(),
                ProcessObservation::DifferentProcess {
                    observed_start_ticks: 99,
                },
            ),
        )
        .await
        .unwrap();

        let branch = &plan.ordered_branches[0];
        assert!(!branch.observation.live_invocation, "{}", plan.render());
        assert_eq!(branch.action, OrderedBranchAction::Remove);
        assert!(plan.render().contains("different process"));
    }

    #[tokio::test]
    async fn stale_invocation_gate_keeps_live_independent_worker_pane() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );
        let probe = LivenessProbe::stubbed(
            absent_tmux(),
            dead_process(),
            Some("worker pane %7 still hosts invocation inv-stale-1608".to_owned()),
        );

        let plan = build_recreate_plan_with_probe(temp.path(), &Config::default(), false, &probe)
            .await
            .unwrap();

        let gate = plan.ordered_branches[0]
            .gate()
            .expect("independent worker evidence gates");
        assert!(gate.contains("independent worker/pane"), "{gate}");
    }

    #[test]
    fn stale_invocation_tmux_failure_classifier_distinguishes_absence_from_inaccessibility() {
        use exomonad_core::services::tmux_ipc::{
            classify_tmux_server_failure, TmuxServerAvailability,
        };
        for absent in [
            "no server running on /tmp/tmux-1000/default",
            "error connecting to /tmp/x.sock (No such file or directory)",
            "error connecting to /tmp/x.sock (Connection refused)",
        ] {
            assert!(
                matches!(
                    classify_tmux_server_failure(absent),
                    TmuxServerAvailability::Absent { .. }
                ),
                "{absent} must be proven absence"
            );
        }
        for inaccessible in [
            "error connecting to /tmp/x.sock (Permission denied)",
            "error connecting to /tmp/x.sock (Operation not permitted)",
            "usage: tmux display-message",
        ] {
            assert!(
                matches!(
                    classify_tmux_server_failure(inaccessible),
                    TmuxServerAvailability::Inaccessible { .. }
                ),
                "{inaccessible} must not prove absence"
            );
        }
    }

    #[serial_test::serial]
    #[tokio::test]
    async fn stale_invocation_dry_run_matches_destructive_and_records_once() {
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        let invocation_bytes = write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({
                "pid": 999_999_999u32,
                "start_ticks": 41u64,
                "boot_id": recorded_boot_id(),
            })),
        );
        let _tmux = TmuxTestServer::new();
        let recovery_dir = temp.path().join(".exo/tl-loop/invocation-recovery");

        let dry = prepare_recreate(temp.path(), &Config::default(), true, false, true, false)
            .await
            .unwrap();
        assert!(dry.is_none(), "a dry run never proceeds to destruction");
        assert!(
            !recovery_dir.exists() || std::fs::read_dir(&recovery_dir).unwrap().next().is_none(),
            "a dry run must not append a recovery record"
        );

        let plan = prepare_recreate(temp.path(), &Config::default(), true, false, false, false)
            .await
            .unwrap()
            .expect("destructive plan");
        assert_eq!(plan.ordered_branches[0].action, OrderedBranchAction::Remove);
        assert!(plan.render().contains("stale invocation inv-stale-1608"));
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            invocation_bytes,
            "the historical invocation bytes must be preserved"
        );
        let first_records = std::fs::read_dir(&recovery_dir).unwrap().count();
        assert_eq!(first_records, 1, "exactly one recovery record");
        let first_bytes = std::fs::read(
            std::fs::read_dir(&recovery_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path(),
        )
        .unwrap();

        let again = prepare_recreate(temp.path(), &Config::default(), true, false, false, false)
            .await
            .unwrap()
            .expect("repeat destructive plan");
        assert_eq!(
            again.ordered_branches[0].action,
            OrderedBranchAction::Remove
        );
        assert_eq!(
            std::fs::read_dir(&recovery_dir).unwrap().count(),
            1,
            "a repeat recovery must not append a second record"
        );
        let second_bytes = std::fs::read(
            std::fs::read_dir(&recovery_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path(),
        )
        .unwrap();
        assert_eq!(first_bytes, second_bytes, "the first record is retained");
        let record: serde_json::Value = serde_json::from_slice(&second_bytes).unwrap();
        assert_eq!(
            record["invocation_before_sha256"],
            record["invocation_after_sha256"]
        );
    }

    #[tokio::test]
    async fn stale_invocation_concurrent_recovery_appends_once() {
        use crate::stale_invocation::append_stale_invocation_recovery;
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );
        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(absent_tmux(), dead_process()),
        )
        .await
        .unwrap();
        let evidence = plan.ordered_branches[0]
            .observation
            .stale_invocation
            .clone()
            .expect("stale evidence");
        let project = temp.path().to_path_buf();
        let left = {
            let project = project.clone();
            let evidence = evidence.clone();
            tokio::spawn(async move { append_stale_invocation_recovery(&project, &evidence).await })
        };
        let right = {
            let project = project.clone();
            let evidence = evidence.clone();
            tokio::spawn(async move { append_stale_invocation_recovery(&project, &evidence).await })
        };
        left.await.unwrap().unwrap();
        right.await.unwrap().unwrap();
        let recovery_dir = project.join(".exo/tl-loop/invocation-recovery");
        assert_eq!(std::fs::read_dir(&recovery_dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn stale_invocation_recovery_refuses_changed_invocation_bytes() {
        use crate::stale_invocation::append_stale_invocation_recovery;
        let (temp, _spec, agent_dir) = stale_invocation_ordered_fixture();
        write_recorded_running_invocation(
            &agent_dir,
            Some(serde_json::json!({"pid": 4242u32, "start_ticks": 77u64})),
        );
        let plan = build_recreate_plan_with_probe(
            temp.path(),
            &Config::default(),
            false,
            &stale_probe(absent_tmux(), dead_process()),
        )
        .await
        .unwrap();
        let evidence = plan.ordered_branches[0]
            .observation
            .stale_invocation
            .clone()
            .expect("stale evidence");
        let mut changed = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(agent_dir.join("invocation.json")).unwrap(),
        )
        .unwrap();
        changed["status"] = serde_json::json!("exited");
        std::fs::write(
            agent_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&changed).unwrap(),
        )
        .unwrap();

        let error = append_stale_invocation_recovery(temp.path(), &evidence)
            .await
            .expect_err("changed bytes must not be recovered");
        assert!(
            error
                .to_string()
                .contains("changed after the stale decision"),
            "{error}"
        );
    }

    fn test_leaf_publication(branch: &str, head_sha: &str) -> PublishedHead {
        PublishedHead {
            pr_number: 44,
            head_branch: branch.to_owned(),
            base_branch: "main".to_owned(),
            head_sha: head_sha.to_owned(),
            author_agent: Some("leaf".to_owned()),
            author_role: Some("dev".to_owned()),
            provenance: exomonad_core::services::pr_registry::PublicationProvenance::LedgerOwned,
            slice_id: Some("leaf".to_owned()),
            invocation_id: Some("inv".to_owned()),
            invocation_trigger: None,
            invocation_runtime: None,
            invocation_succession: Vec::new(),
        }
    }

    fn setup_leaf_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("work");
        let remote = temp.path().join("remote.git");
        std::fs::create_dir_all(&project).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        run(&project, &["init", "-q", "-b", "main"]);
        run(&project, &["config", "user.email", "test@example.invalid"]);
        run(&project, &["config", "user.name", "Test"]);
        std::fs::write(project.join("seed"), "seed\n").unwrap();
        run(&project, &["add", "seed"]);
        run(&project, &["commit", "-q", "-m", "seed"]);
        run(
            &project,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run(&project, &["push", "-q", "origin", "main"]);
        run(&project, &["checkout", "-q", "-b", "main.leaf"]);
        std::fs::write(project.join("leaf"), "leaf\n").unwrap();
        run(&project, &["add", "leaf"]);
        run(&project, &["commit", "-q", "-m", "leaf"]);
        run(&project, &["push", "-q", "-u", "origin", "main.leaf"]);
        let head_sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/main.leaf"])
                .current_dir(&project)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        run(&project, &["checkout", "-q", "main"]);
        let worktree = project.join(".exo/worktrees/leaf");
        run(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().unwrap(),
                "main.leaf",
            ],
        );
        write_leaf_identity(&project, "leaf", "main.leaf", &worktree);
        write_published_head(&project, &test_leaf_publication("main.leaf", &head_sha));
        (temp, project, remote, head_sha)
    }

    fn write_leaf_identity(project: &Path, agent: &str, branch: &str, worktree: &Path) {
        let dir = project.join(".exo/agents").join(agent);
        std::fs::create_dir_all(&dir).unwrap();
        let value = serde_json::json!({
            "agent_name": agent,
            "slug": agent,
            "birth_branch": branch,
            "working_dir": worktree,
        });
        std::fs::write(
            dir.join("identity.json"),
            serde_json::to_string(&value).unwrap(),
        )
        .unwrap();
    }

    fn leaf_plan(leaves: Vec<LeafBranchCleanup>) -> RecreatePlan {
        RecreatePlan {
            worktrees: Vec::new(),
            ordered_branches: Vec::new(),
            leaf_branches: leaves,
            prs_to_close: Vec::new(),
            prs_to_remove: vec![44],
            protected: Vec::new(),
            dirty_worktrees: Vec::new(),
        }
    }

    #[test]
    fn leaf_branch_action_requires_proven_head_ownership() {
        let project = Path::new("/repo");
        assert_eq!(
            leaf_branch_action(
                "head-a",
                Some("head-a"),
                Some("head-a"),
                None,
                false,
                false,
                false,
                project
            ),
            OrderedBranchAction::Remove
        );
        for action in [
            leaf_branch_action(
                "head-a",
                Some("other"),
                None,
                None,
                false,
                false,
                false,
                project,
            ),
            leaf_branch_action(
                "head-a",
                None,
                Some("other"),
                None,
                false,
                false,
                false,
                project,
            ),
            leaf_branch_action(
                "head-a",
                Some("head-a"),
                None,
                None,
                true,
                false,
                false,
                project,
            ),
            leaf_branch_action(
                "head-a",
                Some("head-a"),
                None,
                None,
                false,
                true,
                false,
                project,
            ),
            leaf_branch_action(
                "head-a",
                Some("head-a"),
                None,
                None,
                false,
                false,
                true,
                project,
            ),
        ] {
            assert!(matches!(action, OrderedBranchAction::Preserve(_)));
        }
    }

    #[tokio::test]
    async fn recreate_plan_render_shows_remote_lease_and_preservation() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let publication = test_leaf_publication("main.leaf", &head_sha);
        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        let rendered = leaves[0].render();
        assert!(
            rendered.contains(&format!("delete origin/main.leaf with lease {head_sha}")),
            "{rendered}"
        );
        assert!(
            rendered.contains("preserve 1 unmerged commit"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("remote_head={head_sha}")),
            "{rendered}"
        );
    }

    #[test]
    fn verify_pr_association_rejects_mismatched_publication() {
        use exomonad_core::domain::{BranchName, PRNumber};
        use exomonad_core::services::forgejo::ForgejoPullRequest;

        let publication = test_leaf_publication("main.leaf", "head-a");
        let pr = ForgejoPullRequest {
            number: PRNumber::new(44),
            url: String::new(),
            title: String::new(),
            body: String::new(),
            head_ref: BranchName::try_from_str("main.leaf").unwrap(),
            base_ref: BranchName::try_from_str("main").unwrap(),
            state: "open".to_owned(),
            merged: false,
            head_sha: Some("head-a".to_owned()),
            base_sha: None,
            merge_commit_sha: None,
        };
        verify_pr_association(&pr, &publication).unwrap();

        let mut mismatched_head = pr.clone();
        mismatched_head.head_sha = Some("other".to_owned());
        assert!(verify_pr_association(&mismatched_head, &publication).is_err());

        let mut mismatched_branch = pr.clone();
        mismatched_branch.head_ref = BranchName::try_from_str("main.other").unwrap();
        assert!(verify_pr_association(&mismatched_branch, &publication).is_err());

        let mut mismatched_base = pr;
        mismatched_base.base_ref = BranchName::try_from_str("release").unwrap();
        assert!(verify_pr_association(&mismatched_base, &publication).is_err());
    }

    #[tokio::test]
    async fn recreate_disposes_verified_leaf_branch_locally_and_remotely() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let publication = test_leaf_publication("main.leaf", &head_sha);
        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].action, OrderedBranchAction::Remove);
        let plan = leaf_plan(leaves);

        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();

        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        assert!(!project.join(".exo/worktrees/leaf").exists());
        assert!(!project.join(".exo/agents/leaf").exists());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_none());

        // Unmerged commits are preserved in a verified bundle before the refs
        // are deleted.
        let bundle = leaf_preservation_path(&project, "main.leaf", &head_sha);
        assert!(bundle.exists());
        verify_preservation_bundle(&project, &bundle, &head_sha).unwrap();

        // A durable per-step receipt records the exact order: preserve, remote
        // ref before local branch, worktree, identity.
        let receipts = read_recreate_receipts(&project).await.unwrap();
        let receipt = receipts
            .iter()
            .find(|entry| entry.branch == "main.leaf")
            .expect("leaf receipt must be persisted");
        assert_eq!(
            receipt.actions,
            vec![
                "preserve_unmerged_commits",
                "delete_remote_branch",
                "remove_worktree",
                "delete_local_branch",
                "remove_identity",
            ]
        );
        assert!(receipt.remote_deleted);
        assert!(receipt.worktree_removed);
        assert!(receipt.local_branch_deleted);
        assert!(receipt.identity_removed);

        // A fully disposed leaf drops its publication record.
        assert!(!published_head_numbers(&project).await.contains(&44));

        // Idempotent retry: an interrupted disposal can be re-run safely.
        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn recreate_releases_codex_trust_only_after_the_leaf_is_destroyed() {
        let codex_home = tempfile::tempdir().unwrap();
        std::env::set_var("CODEX_HOME", codex_home.path());
        let codex_user_config = codex_home.path().join("config.toml");
        let hook_trust_entries = || {
            let raw = std::fs::read_to_string(&codex_user_config).unwrap_or_default();
            toml::from_str::<toml::Value>(&raw)
                .ok()
                .and_then(|config| {
                    config
                        .get("hooks")
                        .and_then(|hooks| hooks.get("state"))
                        .and_then(toml::Value::as_table)
                        .map(|state| state.len())
                })
                .unwrap_or(0)
        };

        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let worktree = project.join(".exo/worktrees/leaf");
        // A Codex leaf keeps its generated config — and therefore the trust that
        // has to be pruned — inside the worktree recreate is about to destroy.
        let extra_mcp_servers: HashMap<String, Value> = HashMap::new();
        codex_lifecycle::provision_codex_agent(
            &exomonad_core::services::agent_control::CodexAgentSpec {
                agent_dir: &worktree,
                agent_name: "leaf",
                role: "dev",
                role_context: Some("SENTINEL ROLE CONTEXT"),
                model: None,
                effort: None,
                extra_mcp_servers: &extra_mcp_servers,
                exomonad_binary: Path::new("/usr/local/bin/exomonad"),
            },
        )
        .unwrap();
        assert_eq!(hook_trust_entries(), 3, "the leaf starts trusted");
        // The generated config is a runtime artifact, not leaf work: exclude it
        // so the recreate's dirty-worktree gate judges the leaf's own commits.
        let excludes = project.join("recreate-test.excludes");
        std::fs::write(&excludes, ".codex/\n").unwrap();
        assert!(std::process::Command::new("git")
            .args(["config", "core.excludesFile", excludes.to_str().unwrap()])
            .current_dir(&worktree)
            .status()
            .unwrap()
            .success());

        let publication = test_leaf_publication("main.leaf", &head_sha);
        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        let plan = leaf_plan(leaves);

        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();

        assert!(!worktree.exists(), "the leaf worktree is destroyed");
        assert_eq!(
            hook_trust_entries(),
            0,
            "a destroyed leaf must leave no ExoMonad hook trust behind"
        );
        let receipts = read_recreate_receipts(&project).await.unwrap();
        let receipt = receipts
            .iter()
            .find(|entry| entry.branch == "main.leaf")
            .expect("leaf receipt must be persisted");
        assert_eq!(
            receipt.actions.last().map(String::as_str),
            Some("release_codex_trust"),
            "the release is the last ordered step, after identity removal: {:?}",
            receipt.actions
        );
        assert!(
            receipt.pending_codex_trust.is_empty(),
            "a resolved claim is cleared so a retry cannot repeat it"
        );

        // Idempotent retry: a second recreate must not fail on released trust.
        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();
        assert_eq!(hook_trust_entries(), 0);
        std::env::remove_var("CODEX_HOME");
    }

    #[tokio::test]
    async fn recreate_leaf_cleanup_refuses_dirty_worktree_without_generic_sweep() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let publication = test_leaf_publication("main.leaf", &head_sha);
        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        let worktree = project.join(".exo/worktrees/leaf");
        let mut plan = leaf_plan(leaves);
        // The generic sweep would otherwise force-remove this worktree before
        // the leaf revalidation ran.
        plan.worktrees = vec![worktree.clone()];

        std::fs::write(worktree.join("uncommitted"), "dirty\n").unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("dirty"), "{error}");
        // The dirty worktree and its uncommitted file survive.
        assert!(worktree.join("uncommitted").exists());
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn recreate_disposes_a_leaf_with_no_commits_beyond_its_run_owned_base() {
        // The leaf's base is a run-owned sub-TL branch, and this leaf has no
        // commit of its own on top of it, so preservation records no bundle:
        // everything is proved from `base..head`, which means the base has to
        // still exist when the leaf loop runs. Deleting the sub-TL branch
        // first -- as the ordered sweep used to -- makes that proof impossible
        // and the whole recreate refuses.
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("work");
        let remote = temp.path().join("remote.git");
        std::fs::create_dir_all(&project).unwrap();
        let run_in = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_in(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().unwrap()],
        );
        run_in(&project, &["init", "-q", "-b", "main"]);
        run_in(&project, &["config", "user.email", "test@example.invalid"]);
        run_in(&project, &["config", "user.name", "Test"]);
        std::fs::write(project.join("seed"), "seed\n").unwrap();
        run_in(&project, &["add", "seed"]);
        run_in(&project, &["commit", "-q", "-m", "seed"]);
        run_in(
            &project,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_in(&project, &["push", "-q", "origin", "main"]);
        run_in(&project, &["branch", "main.stage"]);
        run_in(&project, &["branch", "main.leaf"]);
        run_in(&project, &["push", "-q", "origin", "main.stage"]);
        run_in(&project, &["push", "-q", "origin", "main.leaf"]);
        let head_sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/main.leaf"])
                .current_dir(&project)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        run_in(
            &project,
            &["worktree", "add", "-q", ".exo/worktrees/leaf", "main.leaf"],
        );
        run_in(&project, &["checkout", "-q", "main"]);
        write_leaf_identity(
            &project,
            "leaf",
            "main.leaf",
            &project.join(".exo/worktrees/leaf"),
        );

        let mut publication = test_leaf_publication("main.leaf", &head_sha);
        publication.base_branch = "main.stage".to_owned();
        write_published_head(&project, &publication);
        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        assert_eq!(leaves.len(), 1);

        let mut plan = leaf_plan(leaves);
        plan.ordered_branches = vec![OrderedBranchCleanup {
            spec: OrderedBranchSpec {
                branch: "main.stage".to_owned(),
                parent_branch: "main".to_owned(),
                parent_agent: "root".to_owned(),
                agent_name: "stage".to_owned(),
                slice_id: "stage".to_owned(),
                run_scope: vec!["root".to_owned()],
                identity_worktree: project.join(".exo/agents/stage"),
                worktree: project.join(".exo/worktrees/stage"),
            },
            observation: ordered_test_observation(OrderedIdentityState::Missing, Some(0)),
            action: OrderedBranchAction::Remove,
        }];

        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .expect("a leaf with no commits beyond its run-owned base must dispose");

        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        assert!(!git_branch_exists(&project, "main.stage").unwrap());
    }

    #[tokio::test]
    async fn recreate_enumerates_remote_only_leaf_residue() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let publication = test_leaf_publication("main.leaf", &head_sha);
        // Simulate an interrupted cleanup: the local worktree and branch are
        // gone, but the remote ref remains.
        let worktree = project.join(".exo/worktrees/leaf");
        let run = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run(
            &project,
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
        );
        run(&project, &["branch", "-D", "main.leaf"]);

        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        assert_eq!(leaves.len(), 1, "remote-only residue must be enumerated");
        assert_eq!(leaves[0].action, OrderedBranchAction::Remove);
        assert!(leaves[0].local_head.is_none());
        assert!(leaves[0].worktree.is_none());
        assert_eq!(leaves[0].remote_head.as_deref(), Some(head_sha.as_str()));
    }

    #[tokio::test]
    async fn recreate_disposes_remote_only_leaf_residue() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let publication = test_leaf_publication("main.leaf", &head_sha);
        let worktree = project.join(".exo/worktrees/leaf");
        let run = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run(
            &project,
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
        );
        run(&project, &["branch", "-D", "main.leaf"]);

        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        let plan = leaf_plan(leaves);
        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();

        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_none());
        let receipts = read_recreate_receipts(&project).await.unwrap();
        let receipt = receipts
            .iter()
            .find(|entry| entry.branch == "main.leaf")
            .expect("remote-only residue receipt must be persisted");
        assert!(receipt.actions.contains(&"delete_remote_branch".to_owned()));
        assert!(receipt
            .actions
            .contains(&"local_branch_already_absent".to_owned()));
    }

    #[tokio::test]
    async fn recreate_leaf_cleanup_gates_on_missing_durable_identity() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        std::fs::remove_file(project.join(".exo/agents/leaf/identity.json")).unwrap();
        let publication = test_leaf_publication("main.leaf", &head_sha);

        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        assert_eq!(leaves.len(), 1);
        assert!(
            matches!(leaves[0].action, OrderedBranchAction::Preserve(_)),
            "a missing durable identity must gate destructive cleanup"
        );
    }

    #[tokio::test]
    async fn recreate_allows_missing_identity_for_durably_merged_leaf() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        std::fs::remove_file(project.join(".exo/agents/leaf/identity.json")).unwrap();
        write_durable_run_slices(
            &project,
            &["root"],
            serde_json::json!({
                "leaf": {
                    "id": "leaf",
                    "status": "merged",
                    "branch": "main.leaf",
                    "pr_number": 44
                }
            }),
        );
        let publication = test_leaf_publication("main.leaf", &head_sha);

        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();

        assert_eq!(leaves.len(), 1);
        assert_eq!(
            leaves[0].action,
            OrderedBranchAction::Remove,
            "{}",
            leaves[0].render()
        );
        let rendered = leaf_plan(leaves).render();
        assert!(
            rendered.contains("main.leaf -> remove"),
            "the dry-run plan must report the same decision: {rendered}"
        );
    }

    #[tokio::test]
    async fn recreate_gates_missing_identity_for_unmerged_durable_leaf() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        std::fs::remove_file(project.join(".exo/agents/leaf/identity.json")).unwrap();
        write_durable_run_slices(
            &project,
            &["root"],
            serde_json::json!({
                "leaf": {
                    "id": "leaf",
                    "status": "in_review",
                    "branch": "main.leaf",
                    "pr_number": 44
                }
            }),
        );
        let publication = test_leaf_publication("main.leaf", &head_sha);

        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();

        assert_eq!(leaves.len(), 1);
        assert_eq!(
            leaves[0].gate(),
            Some("durable leaf identity is missing"),
            "only a durably merged leaf may skip the identity gate"
        );
    }

    #[test]
    fn durable_leaf_slice_state_requires_unanimous_merged_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let publication = test_leaf_publication("main.leaf", "head-a");
        write_durable_run_slices(
            temp.path(),
            &["root"],
            serde_json::json!({
                "leaf": {
                    "id": "leaf",
                    "status": "merged",
                    "branch": "main.leaf",
                    "pr_number": 44
                }
            }),
        );
        write_durable_run_slices(
            temp.path(),
            &["root", "stage-a"],
            serde_json::json!({
                "leaf": {
                    "id": "leaf",
                    "status": "in_review",
                    "branch": "main.leaf",
                    "pr_number": 44
                }
            }),
        );

        assert_eq!(
            durable_leaf_slice_state(temp.path(), &publication),
            DurableSliceState::Unknown,
            "conflicting durable evidence must fail closed"
        );
    }

    #[tokio::test]
    async fn recreate_refuses_changed_remote_leaf_head() {
        let (temp, project, remote, head_sha) = setup_leaf_fixture();
        let publication = test_leaf_publication("main.leaf", &head_sha);
        let leaves = leaf_branch_cleanups(&project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        let plan = leaf_plan(leaves);

        // Advance the remote leaf head from a second clone.
        let other = temp.path().join("other");
        let run = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run(
            temp.path(),
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        run(&other, &["config", "user.email", "test@example.invalid"]);
        run(&other, &["config", "user.name", "Test"]);
        run(&other, &["checkout", "-q", "main.leaf"]);
        std::fs::write(other.join("more"), "more\n").unwrap();
        run(&other, &["add", "more"]);
        run(&other, &["commit", "-q", "-m", "more"]);
        run(&other, &["push", "-q", "origin", "main.leaf"]);

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("remote branch"), "{error}");
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(project.join(".exo/worktrees/leaf").exists());
    }

    fn leaf_receipt(
        head_sha: &str,
        pr_number: u64,
        remote_name: &str,
        preserved_bundle: Option<PathBuf>,
    ) -> RecreateCleanupReceiptEntry {
        RecreateCleanupReceiptEntry {
            branch: "main.leaf".to_owned(),
            pr_number,
            head_sha: head_sha.to_owned(),
            remote_name: remote_name.to_owned(),
            preservation_checked: true,
            preserved_bundle: preserved_bundle.map(|path| path.display().to_string()),
            actions: Vec::new(),
            remote_deleted: false,
            worktree_removed: false,
            local_branch_deleted: false,
            identity_removed: false,
            completed_at_millis: 0,
            pending_codex_trust: Vec::new(),
        }
    }

    async fn leaf_fixture_plan(project: &Path, head_sha: &str) -> RecreatePlan {
        let publication = test_leaf_publication("main.leaf", head_sha);
        let leaves = leaf_branch_cleanups(project, &[publication], &[], &HashSet::new(), None)
            .await
            .unwrap();
        leaf_plan(leaves)
    }

    /// Add a second disposable leaf (`main.leaf2`, PR 45) whose later local
    /// branch deletion can trigger a reappearance for the first leaf after the
    /// first leaf's identity step has already completed.
    fn add_second_leaf(project: &Path, head_sha: &str) -> (PublishedHead, PublishedHead) {
        let leaf2_head = git_ref_sha(project, "refs/heads/main").unwrap().unwrap();
        run_git(
            project,
            &["branch", "main.leaf2"],
            "create second leaf branch",
        )
        .unwrap();
        write_leaf_identity(
            project,
            "leaf2",
            "main.leaf2",
            &project.join(".exo/worktrees/leaf2"),
        );
        let leaf1 = test_leaf_publication("main.leaf", head_sha);
        let mut leaf2 = test_leaf_publication("main.leaf2", &leaf2_head);
        leaf2.pr_number = 45;
        leaf2.author_agent = Some("leaf2".to_owned());
        leaf2.slice_id = Some("leaf2".to_owned());
        write_published_heads(project, &[leaf1.clone(), leaf2.clone()]);
        (leaf1, leaf2)
    }

    async fn two_leaf_plan(project: &Path, head_sha: &str) -> RecreatePlan {
        let (leaf1, leaf2) = add_second_leaf(project, head_sha);
        let leaves = leaf_branch_cleanups(project, &[leaf1, leaf2], &[], &HashSet::new(), None)
            .await
            .unwrap();
        let mut plan = leaf_plan(leaves);
        plan.prs_to_remove = vec![44, 45];
        plan
    }

    /// Install a reference-transaction hook that runs `action` when the second
    /// leaf's local branch is deleted, modelling a resource that reappears
    /// after the first leaf's identity step.
    fn install_releaf_hook(project: &Path, action: &str) {
        let hook = project.join(".git/hooks/reference-transaction");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\nstate=\"$1\"\nwhile read old new ref; do\n  if [ \"$state\" = \"committed\" ] && [ \"$ref\" = \"refs/heads/main.leaf2\" ] && [ \"$new\" = \"0000000000000000000000000000000000000000\" ]; then\n    {action}\n  fi\ndone\n",
        );
        std::fs::write(&hook, script).unwrap();
        let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&hook, permissions).unwrap();
    }

    async fn published_head_numbers(project: &Path) -> Vec<u64> {
        read_published_heads(project)
            .await
            .unwrap()
            .into_iter()
            .map(|publication| publication.pr_number)
            .collect()
    }

    #[tokio::test]
    async fn recreate_refuses_missing_receipted_bundle() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        // Every ref is already gone, leaving only the receipt as evidence.
        let worktree = project.join(".exo/worktrees/leaf");
        run_git(
            &project,
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
            "remove leaf worktree",
        )
        .unwrap();
        run_git(
            &project,
            &["branch", "-D", "main.leaf"],
            "delete leaf branch",
        )
        .unwrap();
        run_git(
            &project,
            &["push", "origin", ":refs/heads/main.leaf"],
            "delete remote leaf ref",
        )
        .unwrap();
        let missing = leaf_preservation_path(&project, "main.leaf", &head_sha);
        assert!(!missing.exists());
        write_recreate_receipts(
            &project,
            &[leaf_receipt(&head_sha, 44, "origin", Some(missing))],
        )
        .await
        .unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("missing"), "{error}");
        // The identity is retained so the cleanup can be retried.
        assert!(project.join(".exo/agents/leaf").exists());
    }

    async fn remove_leaf_refs(project: &Path) {
        let worktree = project.join(".exo/worktrees/leaf");
        run_git(
            project,
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
            "remove leaf worktree",
        )
        .unwrap();
        run_git(
            project,
            &["branch", "-D", "main.leaf"],
            "delete leaf branch",
        )
        .unwrap();
        run_git(
            project,
            &["push", "origin", ":refs/heads/main.leaf"],
            "delete remote leaf ref",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn recreate_gates_identity_only_residue_with_unmerged_head() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        // Planning must enumerate a leaf whose refs and worktree are gone but
        // whose durable identity remains.
        remove_leaf_refs(&project).await;
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        assert_eq!(
            plan.leaf_branches.len(),
            1,
            "identity residue must be planned"
        );

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("identity-only residue"),
            "{error}"
        );
        // The unmerged head is not preserved anywhere, so the identity stays.
        assert!(project.join(".exo/agents/leaf").exists());
    }

    #[tokio::test]
    async fn recreate_cleans_identity_only_residue_when_head_is_retained() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        // Merge the leaf so its head is reachable from the retained base.
        run_git(
            &project,
            &["merge", "--ff-only", "-q", "main.leaf"],
            "fast-forward main to the leaf head",
        )
        .unwrap();
        assert_eq!(
            git_ref_sha(&project, "refs/heads/main").unwrap().as_deref(),
            Some(head_sha.as_str())
        );
        remove_leaf_refs(&project).await;

        let plan = leaf_fixture_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 1);
        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();
        assert!(!project.join(".exo/agents/leaf").exists());
        let receipts = read_recreate_receipts(&project).await.unwrap();
        let receipt = receipts
            .iter()
            .find(|entry| entry.branch == "main.leaf")
            .expect("identity-only receipt must be persisted");
        assert!(receipt.actions.contains(&"remove_identity".to_owned()));
    }

    #[tokio::test]
    async fn recreate_gates_identity_only_residue_when_tag_shadows_base() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        // A tag named `main` points at the leaf head while branch main does not.
        run_git(
            &project,
            &["tag", "main", &head_sha],
            "tag main at leaf head",
        )
        .unwrap();
        remove_leaf_refs(&project).await;

        let plan = leaf_fixture_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 1);
        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("identity-only residue"),
            "{error}"
        );
        assert!(project.join(".exo/agents/leaf").exists());
    }

    #[tokio::test]
    async fn identity_removal_revalidation_rejects_unreachable_head() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        run_git(
            &project,
            &["tag", "main", &head_sha],
            "tag main at leaf head",
        )
        .unwrap();
        remove_leaf_refs(&project).await;

        let plan = leaf_fixture_plan(&project, &head_sha).await;
        let leaf = &plan.leaf_branches[0];
        let receipt = RecreateCleanupReceiptEntry::for_leaf(leaf);
        let error = ensure_identity_removal_safe(&project, leaf, &receipt).unwrap_err();
        assert!(error.to_string().contains("identity removal"), "{error}");
        assert!(project.join(".exo/agents/leaf").exists());
    }

    #[tokio::test]
    async fn identity_removal_revalidation_refuses_reappeared_refs() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        let leaf = &plan.leaf_branches[0];
        // The receipt says both refs were deleted, but they are present again
        // at the recorded head, as if they reappeared after the deletion step.
        let mut receipt = RecreateCleanupReceiptEntry::for_leaf(leaf);
        receipt.remote_deleted = true;
        receipt.local_branch_deleted = true;

        let error = ensure_identity_removal_safe(&project, leaf, &receipt).unwrap_err();
        assert!(error.to_string().contains("still present"), "{error}");
        assert!(project.join(".exo/agents/leaf").exists());
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn recreate_refuses_when_identity_absent_and_ref_reappears() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        // Plan while the identity exists so the leaf action is Remove.
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 1);
        assert_eq!(plan.leaf_branches[0].action, OrderedBranchAction::Remove);
        let identity = project.join(".exo/agents/leaf");
        assert!(identity.exists());

        // A concurrent cleanup removes the identity directory and a same-head
        // leaf ref reappears right after the local deletion step.
        let hook = project.join(".git/hooks/reference-transaction");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\nstate=\"$1\"\nwhile read old new ref; do\n  if [ \"$state\" = \"committed\" ] && [ \"$ref\" = \"refs/heads/main.leaf\" ] && [ \"$new\" = \"0000000000000000000000000000000000000000\" ]; then\n    git -C '{project}' update-ref refs/heads/main.leaf {head}\n    rm -rf '{identity}'\n  fi\ndone\n",
            project = project.display(),
            head = head_sha,
            identity = identity.display(),
        );
        std::fs::write(&hook, script).unwrap();
        let mut permissions = std::fs::metadata(&hook).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&hook, permissions).unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("still present"), "{error}");
        // The reappeared ref stays identifiable at the recorded head and the
        // publication metadata is retained for a retry.
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert_eq!(
            git_ref_sha(&project, "refs/heads/main.leaf")
                .unwrap()
                .as_deref(),
            Some(head_sha.as_str())
        );
        assert!(!identity.exists());
        let publications = read_published_heads(&project).await.unwrap();
        assert!(
            publications
                .iter()
                .any(|publication| publication.pr_number == 44),
            "publication metadata must be retained"
        );
    }

    #[tokio::test]
    async fn recreate_retains_publication_when_worktree_reappears_after_identity_step() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = two_leaf_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 2);
        let worktree = project.join(".exo/worktrees/leaf");
        // During the second leaf's local deletion (after the first leaf's
        // identity step), an unregistered conventional leaf directory appears.
        install_releaf_hook(
            &project,
            &format!(
                "mkdir -p '{path}' && printf 'dirty\\n' > '{path}/uncommitted'",
                path = worktree.display()
            ),
        );

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("leaf resources are still present"),
            "{error}"
        );
        assert!(worktree.join("uncommitted").exists());
        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_none());
        let publications = published_head_numbers(&project).await;
        assert!(publications.contains(&44), "{publications:?}");
        assert!(publications.contains(&45), "{publications:?}");
    }

    #[tokio::test]
    async fn recreate_retains_publication_when_identity_dir_reappears_after_identity_step() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = two_leaf_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 2);
        let identity = project.join(".exo/agents/leaf");
        // The first leaf's identity directory reappears after its identity step.
        install_releaf_hook(&project, &format!("mkdir -p '{}'", identity.display()));

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("leaf resources are still present"),
            "{error}"
        );
        assert!(identity.is_dir());
        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        let publications = published_head_numbers(&project).await;
        assert!(publications.contains(&44), "{publications:?}");
        assert!(publications.contains(&45), "{publications:?}");
    }

    #[tokio::test]
    async fn recreate_retains_publication_when_detached_worktree_reappears_at_planned_path() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        // The first leaf's legitimate worktree lives at a non-conventional path.
        let conventional = project.join(".exo/worktrees/leaf");
        let elsewhere = project.join(".exo/other/leaf");
        run_git(
            &project,
            &[
                "worktree",
                "remove",
                "--force",
                conventional.to_str().unwrap(),
            ],
            "remove conventional worktree",
        )
        .unwrap();
        run_git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                elsewhere.to_str().unwrap(),
                "main.leaf",
            ],
            "add worktree at non-conventional path",
        )
        .unwrap();

        let plan = two_leaf_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 2);
        assert!(plan.leaf_branches[0]
            .worktree
            .as_deref()
            .is_some_and(|path| same_path(path, &elsewhere)));

        // After the first leaf's worktree is removed and its branch is deleted,
        // the path reappears as a detached registered worktree. Branch lookup
        // cannot find it, so only the planned path check catches it.
        install_releaf_hook(
            &project,
            &format!(
                "git -C '{project}' worktree add --detach -q '{path}' {head}",
                project = project.display(),
                path = elsewhere.display(),
                head = head_sha,
            ),
        );

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("leaf resources are still present"),
            "{error}"
        );
        assert!(elsewhere.is_dir());
        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        let publications = published_head_numbers(&project).await;
        assert!(publications.contains(&44), "{publications:?}");
        assert!(publications.contains(&45), "{publications:?}");
    }

    #[tokio::test]
    async fn recreate_retains_publication_when_identity_worktree_reappears() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        // Record a non-conventional identity working_dir for the first leaf so
        // only the planned identity path can catch its reappearance.
        let recorded = project.join(".exo/identity-home/leaf");
        write_leaf_identity(&project, "leaf", "main.leaf", &recorded);
        let plan = two_leaf_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 2);
        assert!(plan.leaf_branches[0]
            .identity_worktree
            .as_deref()
            .is_some_and(|path| same_path(path, &recorded)));

        install_releaf_hook(&project, &format!("mkdir -p '{}'", recorded.display()));

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("leaf resources are still present"),
            "{error}"
        );
        assert!(recorded.is_dir());
        let publications = published_head_numbers(&project).await;
        assert!(publications.contains(&44), "{publications:?}");
        assert!(publications.contains(&45), "{publications:?}");
    }

    #[tokio::test]
    async fn recreate_does_not_force_remove_unregistered_leaf_worktree() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let worktree = project.join(".exo/worktrees/leaf");
        // Drop the git worktree registration but leave a leaf-owned directory
        // with uncommitted content behind.
        run_git(
            &project,
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
            "remove leaf worktree",
        )
        .unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("uncommitted"), "dirty\n").unwrap();

        let mut plan = leaf_fixture_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 1);
        assert!(
            matches!(
                plan.leaf_branches[0].action,
                OrderedBranchAction::Preserve(_)
            ),
            "an unregistered leaf worktree must gate rather than be force-removed"
        );
        // The generic sweep would otherwise remove this directory.
        plan.worktrees = vec![worktree.clone()];

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not registered"), "{error}");
        assert!(worktree.join("uncommitted").exists());
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
    }

    #[tokio::test]
    async fn recreate_gates_unregistered_leaf_worktree_created_after_planning() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let worktree = project.join(".exo/worktrees/leaf");
        // Remove the registered worktree before planning so the plan captures
        // no worktree path at all.
        run_git(
            &project,
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
            "remove leaf worktree",
        )
        .unwrap();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        assert!(plan.leaf_branches[0].worktree.is_none());
        // A conventional, unregistered leaf directory appears after planning.
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("uncommitted"), "dirty\n").unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not registered"), "{error}");
        assert!(worktree.join("uncommitted").exists());
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn recreate_gates_unregistered_conventional_dir_beside_registered_worktree() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let conventional = project.join(".exo/worktrees/leaf");
        let elsewhere = project.join(".exo/other/leaf");
        // Move the git worktree registration to a non-conventional path.
        run_git(
            &project,
            &[
                "worktree",
                "remove",
                "--force",
                conventional.to_str().unwrap(),
            ],
            "remove conventional worktree",
        )
        .unwrap();
        run_git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                elsewhere.to_str().unwrap(),
                "main.leaf",
            ],
            "add worktree elsewhere",
        )
        .unwrap();

        let plan = leaf_fixture_plan(&project, &head_sha).await;
        assert_eq!(plan.leaf_branches.len(), 1);
        assert!(plan.leaf_branches[0]
            .worktree
            .as_deref()
            .is_some_and(|path| same_path(path, &elsewhere)));
        // An unregistered conventional directory appears beside the registered
        // worktree and must not escape validation.
        std::fs::create_dir_all(&conventional).unwrap();
        std::fs::write(conventional.join("uncommitted"), "dirty\n").unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not registered"), "{error}");
        assert!(conventional.join("uncommitted").exists());
        assert!(elsewhere.exists());
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
    }

    #[tokio::test]
    async fn recreate_refuses_bundle_without_recorded_head() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        // A bundle that verifies structurally but advertises a different head.
        let bundle = leaf_preservation_path(&project, "main.leaf", &head_sha);
        std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        run_git(
            &project,
            &["bundle", "create", bundle.to_str().unwrap(), "main"],
            "create wrong-head bundle",
        )
        .unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not advertise"), "{error}");
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn recreate_refuses_bundle_whose_pack_lacks_advertised_head() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        // Build an unrelated commit off main and bundle only that.
        run_git(
            &project,
            &["checkout", "-q", "-b", "unrelated", "main"],
            "create unrelated branch",
        )
        .unwrap();
        std::fs::write(project.join("unrelated"), "unrelated\n").unwrap();
        run_git(&project, &["add", "unrelated"], "stage unrelated").unwrap();
        run_git(
            &project,
            &["commit", "-q", "-m", "unrelated"],
            "commit unrelated",
        )
        .unwrap();
        let unrelated = git_ref_sha(&project, "refs/heads/unrelated")
            .unwrap()
            .unwrap();
        run_git(&project, &["checkout", "-q", "main"], "checkout main").unwrap();

        let bundle = leaf_preservation_path(&project, "main.leaf", &head_sha);
        std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        run_git(
            &project,
            &[
                "bundle",
                "create",
                bundle.to_str().unwrap(),
                "refs/heads/unrelated",
                "^main",
            ],
            "create unrelated bundle",
        )
        .unwrap();
        // Rewrite the header to advertise the leaf head while the pack holds the
        // unrelated head, mirroring a bundle whose header and pack disagree.
        let bytes = std::fs::read(&bundle).unwrap();
        let original = format!("{unrelated} refs/heads/unrelated").into_bytes();
        let replacement = format!("{head_sha} refs/heads/main.leaf").into_bytes();
        let position = bytes
            .windows(original.len())
            .position(|window| window == original.as_slice())
            .expect("bundle header advertises the unrelated ref");
        let mut rewritten = bytes.clone();
        rewritten.splice(position..position + original.len(), replacement);
        std::fs::write(&bundle, &rewritten).unwrap();
        // Sanity: the header checks and the source-repo object check all pass,
        // because the advertised head is already present in the source repo.
        let verify = std::process::Command::new("git")
            .args(["bundle", "verify", bundle.to_str().unwrap()])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(verify.success(), "test setup: crafted bundle passes verify");
        assert!(
            git_ref_sha(&project, &format!("{head_sha}^{{commit}}"))
                .unwrap()
                .is_some(),
            "test setup: source repo already has the advertised head"
        );

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("could not be restored"),
            "{error}"
        );
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn recreate_refuses_truncated_preservation_bundle() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        let bundle = leaf_preservation_path(&project, "main.leaf", &head_sha);
        std::fs::create_dir_all(bundle.parent().unwrap()).unwrap();
        run_git(
            &project,
            &[
                "bundle",
                "create",
                bundle.to_str().unwrap(),
                "refs/heads/main.leaf",
                "^main",
            ],
            "create bundle",
        )
        .unwrap();
        // Drop the pack tail: the bundle header still advertises the head and
        // `bundle verify` still succeeds, so only a real import can catch it.
        let bytes = std::fs::read(&bundle).unwrap();
        assert!(bytes.len() > 40);
        std::fs::write(&bundle, &bytes[..bytes.len() - 20]).unwrap();
        let verify = std::process::Command::new("git")
            .args(["bundle", "verify", bundle.to_str().unwrap()])
            .current_dir(&project)
            .status()
            .unwrap();
        assert!(
            verify.success(),
            "test setup: truncated bundle passes verify"
        );
        let heads = std::process::Command::new("git")
            .args(["bundle", "list-heads", bundle.to_str().unwrap()])
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&heads.stdout).contains(&head_sha),
            "test setup: truncated bundle still advertises the head"
        );

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("could not be restored"),
            "{error}"
        );
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn recreate_rejects_receipt_from_another_publication() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        // Same branch and head, but a different PR number.
        write_recreate_receipts(&project, &[leaf_receipt(&head_sha, 999, "origin", None)])
            .await
            .unwrap();

        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("conflicting recreate receipt"),
            "{error}"
        );
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
        assert!(project.join(".exo/worktrees/leaf").exists());

        // Same branch, head, and PR, but a different remote is also foreign.
        write_recreate_receipts(&project, &[leaf_receipt(&head_sha, 44, "upstream", None)])
            .await
            .unwrap();
        let error = destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("conflicting recreate receipt"),
            "{error}"
        );
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
    }

    #[tokio::test]
    async fn recreate_reconciles_receipt_with_reappeared_resources() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        // A fully completed prior receipt, but every resource is still present.
        let mut receipt = leaf_receipt(&head_sha, 44, "origin", None);
        receipt.remote_deleted = true;
        receipt.worktree_removed = true;
        receipt.local_branch_deleted = true;
        receipt.identity_removed = true;
        write_recreate_receipts(&project, &[receipt]).await.unwrap();

        destroy_recreate_resources(&project, &Config::default(), &plan, false)
            .await
            .unwrap();

        assert!(!git_branch_exists(&project, "main.leaf").unwrap());
        assert!(!project.join(".exo/worktrees/leaf").exists());
        assert!(!project.join(".exo/agents/leaf").exists());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_none());
        // Unmerged commits were re-derived and preserved despite the stale
        // "no bundle" receipt.
        let bundle = leaf_preservation_path(&project, "main.leaf", &head_sha);
        assert!(bundle.exists());
        verify_preservation_bundle(&project, &bundle, &head_sha).unwrap();
    }

    #[tokio::test]
    async fn recreate_stops_when_forgejo_repo_lookup_fails() {
        let (_temp, project, _remote, head_sha) = setup_leaf_fixture();
        let plan = leaf_fixture_plan(&project, &head_sha).await;
        let config = Config {
            forgejo_url: Some("http://forgejo.invalid".to_owned()),
            forgejo_token: Some("token".to_owned()),
            ..Config::default()
        };

        let error = destroy_recreate_resources(&project, &config, &plan, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Forgejo repository"), "{error}");
        // No mutation happened before verification.
        assert!(git_branch_exists(&project, "main.leaf").unwrap());
        assert!(remote_branch_sha(&project, "origin", "main.leaf")
            .unwrap()
            .is_some());
        assert!(project.join(".exo/worktrees/leaf").exists());
    }

    #[test]
    fn forgejo_pr_mismatch_verifies_closed_and_merged_prs() {
        use exomonad_core::domain::{BranchName, PRNumber};
        use exomonad_core::services::forgejo::ForgejoPullRequest;

        let publication = test_leaf_publication("main.leaf", "head-a");
        for (state, merged) in [("open", false), ("closed", false), ("closed", true)] {
            let pr = ForgejoPullRequest {
                number: PRNumber::new(44),
                url: String::new(),
                title: String::new(),
                body: String::new(),
                head_ref: BranchName::try_from_str("main.leaf").unwrap(),
                base_ref: BranchName::try_from_str("main").unwrap(),
                state: state.to_owned(),
                merged,
                head_sha: Some("head-a".to_owned()),
                base_sha: None,
                merge_commit_sha: None,
            };
            assert_eq!(
                forgejo_pr_mismatch(&pr, &publication, "main.leaf"),
                None,
                "{state}/{merged}"
            );
            let mut changed = pr.clone();
            changed.head_sha = Some("other".to_owned());
            assert!(
                forgejo_pr_mismatch(&changed, &publication, "main.leaf").is_some(),
                "{state}/{merged}"
            );
            let mut missing_head = pr;
            missing_head.head_sha = None;
            assert!(forgejo_pr_mismatch(&missing_head, &publication, "main.leaf").is_some());
        }
    }

    #[test]
    fn forgejo_client_is_unavailable_for_local_remotes() {
        let (_temp, project, _remote, _head_sha) = setup_leaf_fixture();
        assert!(!project_remote_is_forgejo(&project));
        assert!(recreate_forgejo_client(&project, &Config::default())
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn recreate_requires_confirmation_and_dry_run_has_no_mutations() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config::default();
        let error = prepare_recreate(tmp.path(), &config, false, false, false, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--confirm-recreate"));

        let dry_run = prepare_recreate(tmp.path(), &config, false, false, true, false)
            .await
            .unwrap();
        assert!(dry_run.is_none());
        assert!(!tmp.path().join(".exo/published-heads.json").exists());
    }

    #[test]
    fn agent_configuration_environment_propagates_reviewer_settings() {
        let mut config = Config::default();
        config.root_agent_type = AgentType::OpenCode;
        config.opencode_tl_model_source = crate::config::RouteValueSource::ProjectConfig;
        config.spawn_agent_type = AgentType::OpenCode;
        config.opencode_worker_model_source = crate::config::RouteValueSource::ProjectConfig;
        config.opencode.tl_model = Some("opencode/tl model".to_string());
        config.opencode.worker_model = Some("opencode/worker".to_string());
        config.reviewer.model = Some("openai/reviewer model".to_string());
        config.reviewer_model_source = crate::config::RouteValueSource::ProjectConfig;
        config.reviewer_effort_level = ResolvedEffort::from_cli(EffortLevel::XHigh);
        config.worker_effort_level = ResolvedEffort::from_cli(EffortLevel::High);

        let environment = agent_configuration_environment(&config).unwrap();

        assert!(environment.contains("EXOMONAD_TL_MODEL='opencode/tl model'"));
        assert!(environment.contains("EXOMONAD_TL_MODEL_SOURCE=project_config"));
        assert!(environment.contains("EXOMONAD_WORKER_MODEL=opencode/worker"));
        assert!(environment.contains("EXOMONAD_WORKER_MODEL_SOURCE=project_config"));
        assert!(environment.contains("EXOMONAD_REVIEWER_MODEL='openai/reviewer model'"));
        assert!(environment.contains("EXOMONAD_REVIEWER_MODEL_SOURCE=project_config"));
        assert!(environment.contains("EXOMONAD_REVIEWER_EFFORT_LEVEL=xhigh"));
        assert!(environment.contains("EXOMONAD_WORKER_EFFORT_LEVEL=high"));

        config.reviewer.model = None;
        let default_environment = agent_configuration_environment(&config).unwrap();
        assert!(!default_environment.contains(REVIEWER_MODEL_ENV));
        assert!(default_environment.contains("EXOMONAD_REVIEWER_EFFORT_LEVEL=xhigh"));
    }

    #[test]
    fn agent_configuration_environment_propagates_generic_models_for_codex_and_claude() {
        let mut config = Config::default();
        config.root_agent_type = AgentType::Claude;
        config.model = Some("claude-tl-model".to_string());
        config.spawn_agent_type = AgentType::Codex;
        config.worker_model = Some("gpt-6-luna".to_string());
        config.worker_model_source = crate::config::RouteValueSource::Cli;

        let environment = agent_configuration_environment(&config).unwrap();
        assert!(environment.contains("EXOMONAD_TL_MODEL=claude-tl-model"));
        assert!(environment.contains("EXOMONAD_WORKER_MODEL=gpt-6-luna"));
        assert!(environment.contains("EXOMONAD_WORKER_MODEL_SOURCE=cli"));
    }

    #[test]
    fn init_serializes_routes_loaded_from_project_configuration() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".exo")).unwrap();
        std::fs::write(
            project.path().join(".exo/config.toml"),
            "root_agent_type = 'claude'\nmodel = 'claude-sonnet-4-6'\ntl_effort_level = 'high'\nspawn_agent_type = 'codex'\nworker_model = 'gpt-6-luna'\nworker_effort_level = 'xhigh'\n[reviewer]\nagent_type = 'opencode'\nmodel = 'openai/reviewer model'\neffort_level = 'low'\n",
        )
        .unwrap();

        let config = Config::discover_from(project.path(), &|_| None).unwrap();
        let environment = agent_configuration_environment(&config).unwrap();
        let command = server_command("route-test", &config, false).unwrap();
        let controller_command = tl_loop_command(
            project.path(),
            Path::new("/tmp/exo"),
            &TlLoopTimeouts::from(&config),
            None,
        );

        assert!(environment.contains("EXOMONAD_TL_MODEL=claude-sonnet-4-6"));
        assert!(environment.contains("EXOMONAD_TL_EFFORT_LEVEL=high"));
        assert!(environment.contains("EXOMONAD_WORKER_MODEL=gpt-6-luna"));
        assert!(environment.contains("EXOMONAD_WORKER_EFFORT_LEVEL=xhigh"));
        assert!(environment.contains("EXOMONAD_REVIEWER_MODEL='openai/reviewer model'"));
        assert!(environment.contains("EXOMONAD_REVIEWER_EFFORT_LEVEL=low"));
        let expected_route_fingerprint =
            shell_escape::escape(config.routing_configuration_fingerprint().into());
        assert!(environment.contains(&format!(
            "EXOMONAD_ROLE_ROUTE_CONFIG_FINGERPRINT={}",
            expected_route_fingerprint
        )));
        assert!(controller_command.contains(&format!(
            "EXOMONAD_ROLE_ROUTE_CONFIG_FINGERPRINT={}",
            expected_route_fingerprint
        )));
        assert!(command.contains("EXOMONAD_ROOT_AGENT_TYPE_SOURCE=project_config"));
        assert!(command.contains("EXOMONAD_SPAWN_AGENT_TYPE_SOURCE=project_config"));
        assert!(command.contains("EXOMONAD_REVIEWER_AGENT_TYPE=opencode"));
        assert!(command.contains("EXOMONAD_REVIEWER_AGENT_TYPE_SOURCE=project_config"));
    }

    #[test]
    fn worker_model_cli_override_applies_to_every_supported_harness() {
        for (harness, expected) in [
            ("codex", AgentType::Codex),
            ("claude-code", AgentType::Claude),
            ("opencode", AgentType::OpenCode),
        ] {
            let mut config = Config::default();
            apply_worker_route_overrides(
                &mut config,
                Some(harness),
                Some("selected-model".to_string()),
                Some(EffortLevel::XHigh),
            )
            .unwrap();
            let route = config
                .resolve_role_route(
                    "dev-leaf",
                    None,
                    &crate::config::RoleRouteOverrides::default(),
                    Some("host-default-model".to_string()),
                )
                .unwrap();
            assert_eq!(route.agent_type, expected);
            assert_eq!(route.model.as_deref(), Some("selected-model"));
            assert_eq!(route.model_source, crate::config::RouteValueSource::Cli);
            assert_eq!(route.effort.level, EffortLevel::XHigh);
            assert_eq!(route.effort.source, crate::config::EffortSource::Cli);
        }
    }

    #[test]
    fn worker_model_cli_rejects_an_empty_route_instead_of_dropping_it() {
        let mut config = Config::default();
        let error =
            apply_worker_route_overrides(&mut config, Some("codex"), Some("  ".to_string()), None)
                .unwrap_err();
        assert!(error.to_string().contains("--worker-model"));
    }

    #[test]
    fn watcher_dashboard_window_detection_uses_window_name() {
        assert!(has_watcher_dashboard_window(["Server", "Watcher", "TL"]));
        assert!(!has_watcher_dashboard_window(["Server", "TL"]));
    }

    #[tokio::test]
    async fn init_reconciliation_lock_serializes_concurrent_reconcile() {
        // #903: reconcile_existing_session must hold one project-scoped lock
        // across its inspect-then-create sequence, so two concurrent
        // `exomonad init` invocations serialize instead of racing to create
        // duplicate repair windows.
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().to_path_buf();

        let first = acquire_init_lifecycle_lock_async(&project_dir)
            .await
            .expect("first init should acquire the lifecycle lock");

        let lock_path = project_dir.join(".exo/tl-loop/init-reconcile.lock");
        assert!(lock_path.exists(), "lock file should be published");

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let contender_dir = project_dir.clone();
        let contender = tokio::spawn(async move {
            started_tx.send(()).unwrap();
            let lock = acquire_init_lifecycle_lock_async(&contender_dir)
                .await
                .expect("second init should eventually acquire the lifecycle lock");
            lock
        });

        started_rx.await.unwrap();
        drop(first);

        let second_lock = contender.await.unwrap();
        assert!(lock_path.exists(), "second init should now hold the lock");
        drop(second_lock);
        assert!(!lock_path.exists(), "lock should be released on drop");
    }

    #[tokio::test]
    async fn init_reconcile_lifecycle_lock_waits_past_the_old_fixed_bound_for_a_live_holder() {
        // #1607: `acquire_init_lifecycle_lock` passes a one-hour TTL, but the
        // bridge used to hardcode a 5s contention wait and then report "after
        // 5s". A live holder (another init, or an init the caller believed it
        // had stopped) therefore produced a failure the caller never asked for.
        // The caller's stated bound must be honoured: keep waiting while the
        // holder is alive, and acquire as soon as it releases.
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().to_path_buf();
        let holder = acquire_init_lifecycle_lock_async(&project_dir)
            .await
            .expect("first init should acquire the lifecycle lock");

        let (finished_tx, mut finished_rx) = tokio::sync::oneshot::channel();
        let contender_dir = project_dir.clone();
        let contender = tokio::spawn(async move {
            let result = acquire_init_lifecycle_lock_async(&contender_dir).await;
            let _ = finished_tx.send(result.is_ok());
        });

        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(
            finished_rx.try_recv().is_err(),
            "a live init holder must keep a second init waiting, not fail it after the old 5s bound"
        );

        drop(holder);
        let finished = tokio::time::timeout(Duration::from_secs(30), finished_rx)
            .await
            .expect("the contender should acquire as soon as the holder releases")
            .expect("the contender task should report its result");
        assert!(finished, "the contender must acquire the released lock");
        contender.await.unwrap();
    }

    #[tokio::test]
    async fn plan_transition_recorder_completes_while_lifecycle_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let lifecycle_lock = acquire_init_lifecycle_lock_async(dir.path())
            .await
            .expect("init should acquire the lifecycle lock");
        let accepted = br#"{"plan":{"leaves":[{"name":"waited"}]}}"#.to_vec();
        let expected = accepted.clone();
        let digest = plan_digest(&accepted);
        let recorder_digest = digest.clone();
        let project_dir = dir.path().to_path_buf();

        let recorder = tokio::task::spawn_blocking(move || {
            record_plan_snapshot_bytes(&project_dir, &accepted, &recorder_digest)
        });
        tokio::time::timeout(Duration::from_secs(1), recorder)
            .await
            .expect("plan transition recorder must not wait for lifecycle startup observation")
            .expect("plan transition recorder task must complete")
            .expect("plan transition recorder must persist the accepted plan");

        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            expected
        );
        assert_eq!(
            std::fs::read_to_string(plan_snapshot_digest_path(dir.path())).unwrap(),
            format!("{digest}\n")
        );
        drop(lifecycle_lock);
    }

    #[tokio::test]
    async fn recreate_journal_rejects_recorder_until_recreate_completes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        let lifecycle_lock = acquire_init_lifecycle_lock_async(dir.path())
            .await
            .expect("init should retain the lifecycle lock during recreate");

        assert_eq!(
            apply_recreate_plan_after_validation(dir.path(), None, || Ok(())).unwrap(),
            None
        );
        assert!(!plan_snapshot_path(dir.path()).exists());
        let journal_path = plan_transition_path(dir.path());
        let prepared_journal = std::fs::read(&journal_path).unwrap();
        let prepared = read_plan_transition(dir.path()).unwrap().unwrap();
        assert_eq!(prepared.0, PLAN_TRANSITION_PHASE_PREPARED);
        let archive_name = prepared.1.expect("recreate should record an archive");

        let accepted = br#"{"plan":{"leaves":[{"name":"waited"}]}}"#;
        let error =
            record_plan_snapshot_bytes(dir.path(), accepted, &plan_digest(accepted)).unwrap_err();
        assert!(error.to_string().contains("plan transition is in progress"));
        assert_eq!(std::fs::read(&journal_path).unwrap(), prepared_journal);
        assert!(!plan_snapshot_path(dir.path()).exists());

        complete_recreate_plan_transition(dir.path(), None).unwrap();
        assert!(!root.exists());
        assert!(dir
            .path()
            .join(".exo/tl-loop")
            .join(archive_name)
            .join("run.json")
            .exists());
        assert!(!journal_path.exists());
        drop(lifecycle_lock);
    }

    #[test]
    fn concurrent_start_does_not_recover_a_live_prepared_transition() {
        let (dir, original, requested) = terminal_transition_fixture();
        let first = acquire_plan_transition_lock(dir.path()).unwrap();
        let archive = root_archive_path_at(dir.path(), 123).unwrap().unwrap();
        begin_plan_transition_locked(
            dir.path(),
            Some(&original),
            Some(&plan_digest(&original)),
            Some(&archive),
        )
        .unwrap();

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let contender_dir = dir.path().to_path_buf();
        let contender = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _lock = acquire_plan_transition_lock(&contender_dir).unwrap();
            let mut failure = None;
            recover_plan_transition_locked(&contender_dir, &mut failure).unwrap();
        });
        started_rx.recv().unwrap();

        assert_eq!(
            read_plan_transition(dir.path()).unwrap().unwrap().0,
            PLAN_TRANSITION_PHASE_PREPARED
        );
        let mut failure = None;
        apply_plan_snapshot_locked(
            dir.path(),
            Some(&requested),
            Some(&plan_digest(&requested)),
            &mut failure,
        )
        .unwrap();
        archive_root_tl_run_to(dir.path(), &archive).unwrap();
        write_plan_transition(dir.path(), PLAN_TRANSITION_PHASE_ARCHIVED, Some(&archive)).unwrap();
        clear_plan_transition_locked(dir.path(), &mut failure).unwrap();
        drop(first);
        contender.join().unwrap();

        assert!(!dir.path().join(".exo/tl-loop/root").exists());
        assert_eq!(
            std::fs::read(plan_snapshot_path(dir.path())).unwrap(),
            requested
        );
        assert!(!plan_transition_path(dir.path()).exists());
    }

    #[test]
    fn forgejo_token_remote_url_rewrites_matching_ssh_origin() {
        let url = forgejo_token_remote_url(
            "git@localhost:exomonad/nemotron-port.git",
            "http://localhost:3000",
            "token-123",
        )
        .unwrap();

        assert_eq!(
            url,
            "http://forgejo_pat:token-123@localhost:3000/exomonad/nemotron-port.git"
        );
    }

    #[test]
    fn forgejo_token_remote_url_ignores_empty_token() {
        assert!(forgejo_token_remote_url(
            "git@localhost:exomonad/nemotron-port.git",
            "http://localhost:3000",
            "  ",
        )
        .is_none());
    }

    #[test]
    fn forgejo_token_remote_url_ignores_different_origin_host() {
        assert!(forgejo_token_remote_url(
            "git@github.com:nanonite/exomonad.git",
            "http://localhost:3000",
            "token-123",
        )
        .is_none());
    }

    #[test]
    fn forgejo_token_remote_url_is_idempotent_with_existing_auth() {
        assert!(forgejo_token_remote_url(
            "http://forgejo_pat:token-123@localhost:3000/exomonad/nemotron-port.git",
            "http://localhost:3000",
            "token-123",
        )
        .is_none());
    }

    fn init_temp_git_repo(remotes: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        init_fixture_git_repository(tmp.path()).unwrap();
        for (name, url) in remotes {
            run_fixture_git_command(tmp.path(), &["remote", "add", name, url]).unwrap();
        }
        tmp
    }

    fn init_temp_git_repo_with_index() -> tempfile::TempDir {
        let project = init_temp_git_repo(&[]);
        std::fs::write(project.path().join(".git/info/exclude"), ".exo/\n").unwrap();
        std::fs::write(project.path().join("tracked.txt"), "base\n").unwrap();
        run_fixture_git_command(project.path(), &["add", "tracked.txt"]).unwrap();
        project
    }

    #[test]
    fn git_init_readiness_accepts_clear_index_and_preserves_ordinary_edits() {
        let project = init_temp_git_repo_with_index();
        std::fs::write(project.path().join("tracked.txt"), "operator edit\n").unwrap();
        std::fs::write(project.path().join("untracked.txt"), "keep me\n").unwrap();
        let index_before = std::fs::read(project.path().join(".git/index")).unwrap();
        let status_before = run_fixture_git_command(project.path(), &["status", "--porcelain"])
            .unwrap()
            .stdout;

        assert_eq!(
            ensure_init_git_mutation_readiness(project.path(), Duration::ZERO).unwrap(),
            InitGitReadiness::Clear
        );

        assert_eq!(
            std::fs::read(project.path().join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(
            run_fixture_git_command(project.path(), &["status", "--porcelain"])
                .unwrap()
                .stdout,
            status_before
        );
    }

    #[test]
    fn git_init_readiness_refuses_unknown_lock_without_touching_run_evidence() {
        let project = init_temp_git_repo_with_index();
        let lock = project.path().join(".git/index.lock");
        std::fs::write(&lock, b"").unwrap();
        let root = project.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        let checkpoint = root.join("run.json");
        let journal = root.join("actions.jsonl");
        let manual_hold = root.join("manual-hold.json");
        std::fs::write(&checkpoint, br#"{"fsm":{"phase":"tl_failed"}}"#).unwrap();
        std::fs::write(&journal, b"retained journal\n").unwrap();
        std::fs::write(&manual_hold, b"retained manual hold\n").unwrap();
        let before_index = std::fs::read(project.path().join(".git/index")).unwrap();
        let before_status = run_fixture_git_command(project.path(), &["status", "--porcelain"])
            .unwrap()
            .stdout;
        let before_checkpoint = std::fs::read(&checkpoint).unwrap();
        let before_journal = std::fs::read(&journal).unwrap();
        let before_manual_hold = std::fs::read(&manual_hold).unwrap();

        let error = ensure_init_git_mutation_readiness(project.path(), Duration::ZERO)
            .expect_err("an unattributed native lock is not safe to recover");
        let diagnostic = format!("{error:#}");

        assert!(diagnostic.contains("Git mutation readiness is uncertain"));
        assert!(diagnostic.contains(&format!("{:?}", lock)));
        assert!(diagnostic.contains("ledger"));
        assert!(diagnostic.contains("Do not remove or overwrite the lock"));
        assert!(diagnostic.contains("exomonad git-lock inspect --project-root"));
        assert!(diagnostic.contains("exomonad git-lock apply --project-root"));
        assert!(diagnostic.contains("--writers-stopped"));
        assert!(diagnostic.contains("exomonad init --continue"));
        assert!(lock.exists());
        assert_eq!(std::fs::read(&lock).unwrap(), b"");
        assert_eq!(
            std::fs::read(project.path().join(".git/index")).unwrap(),
            before_index
        );
        assert_eq!(
            run_fixture_git_command(project.path(), &["status", "--porcelain"])
                .unwrap()
                .stdout,
            before_status
        );
        assert_eq!(std::fs::read(&checkpoint).unwrap(), before_checkpoint);
        assert_eq!(std::fs::read(&journal).unwrap(), before_journal);
        assert_eq!(std::fs::read(&manual_hold).unwrap(), before_manual_hold);
    }

    #[test]
    fn git_init_readiness_classifies_recovery_and_safe_holds() {
        let project = Path::new("/tmp/init readiness fixture");
        let lock = project.join(".git/index.lock");
        let receipt = GitLockRecoveryReceipt {
            proof_event_id: "proof-event".to_string(),
            intent_event_id: "intent-event".to_string(),
            receipt_event_id: "receipt-event".to_string(),
            quarantine_file: "/tmp/quarantine/lock".to_string(),
            lock: exomonad_core::services::NativeGitLockSnapshot {
                device: 1,
                inode: 2,
                size: 0,
                modified_seconds: 3,
                modified_nanoseconds: 4,
                changed_seconds: 5,
                changed_nanoseconds: 6,
                contents_sha256: "empty".to_string(),
            },
        };
        assert_eq!(
            classify_init_git_readiness(
                project,
                &lock,
                NativeLockRecoveryVerdict::Recovered(receipt.clone()),
            )
            .unwrap(),
            InitGitReadiness::Recovered(receipt)
        );
        let busy = classify_init_git_readiness(
            project,
            &lock,
            NativeLockRecoveryVerdict::Busy {
                path: lock.clone(),
                owners: Vec::new(),
                reason: "active writer".to_string(),
            },
        )
        .unwrap_err();
        assert!(busy.to_string().contains("Git mutation readiness is busy"));
        let uncertain = classify_init_git_readiness(
            project,
            &lock,
            NativeLockRecoveryVerdict::Uncertain {
                path: lock.clone(),
                reason: "owner proof unavailable".to_string(),
            },
        )
        .unwrap_err();
        let diagnostic = format!("{uncertain:#}");
        assert!(diagnostic.contains("owner proof unavailable"));
        assert!(diagnostic.contains("Do not remove or overwrite the lock"));
        assert!(diagnostic.contains("exomonad init --continue"));
    }

    #[test]
    fn resolve_git_remote_defaults_to_origin_when_unset() {
        let tmp = init_temp_git_repo(&[("origin", "https://github.com/nanonite/repo.git")]);
        assert_eq!(resolve_git_remote(tmp.path()), "origin");
    }

    #[test]
    fn set_git_remote_override_rejects_nonexistent_remote() {
        let tmp = init_temp_git_repo(&[("origin", "https://github.com/nanonite/repo.git")]);
        let err = set_git_remote_override(tmp.path(), "forgejo")
            .expect_err("remote does not exist yet")
            .to_string();
        assert!(err.contains("no such git remote"), "{err}");
    }

    #[test]
    fn set_git_remote_override_persists_and_resolves() {
        let tmp = init_temp_git_repo(&[
            ("origin", "https://github.com/nanonite/repo.git"),
            ("forgejo", "http://localhost:3000/testuser/repo.git"),
        ]);
        set_git_remote_override(tmp.path(), "forgejo").unwrap();
        assert_eq!(resolve_git_remote(tmp.path()), "forgejo");
    }

    #[test]
    fn configure_forgejo_remote_targets_configured_remote_not_origin() {
        let tmp = init_temp_git_repo(&[
            ("origin", "git@github.com:nanonite/repo.git"),
            ("forgejo", "git@localhost:testuser/repo.git"),
        ]);

        configure_forgejo_remote(tmp.path(), "http://localhost:3000", "token-123", "forgejo")
            .unwrap();

        assert_fixture_git_root(tmp.path()).unwrap();
        let forgejo_url =
            run_fixture_git_command(tmp.path(), &["remote", "get-url", "forgejo"]).unwrap();
        let forgejo_url = String::from_utf8_lossy(&forgejo_url.stdout)
            .trim()
            .to_string();
        assert_eq!(
            forgejo_url,
            "http://forgejo_pat:token-123@localhost:3000/testuser/repo.git"
        );

        let origin_url =
            run_fixture_git_command(tmp.path(), &["remote", "get-url", "origin"]).unwrap();
        let origin_url = String::from_utf8_lossy(&origin_url.stdout)
            .trim()
            .to_string();
        assert_eq!(
            origin_url, "git@github.com:nanonite/repo.git",
            "origin must be untouched when the configured remote is 'forgejo'"
        );
    }

    #[test]
    fn parse_remote_repo_parts_uses_last_two_path_segments() {
        let parts =
            parse_remote_repo_parts("git@forge.example:repositories/owner/exomonad.git").unwrap();

        assert_eq!(parts.host, "forge.example");
        assert_eq!(parts.owner, "owner");
        assert_eq!(parts.repo, "exomonad");
    }

    #[test]
    fn init_attaches_existing_session_without_recreate() {
        assert!(should_attach_existing_session(false, true));
    }

    #[test]
    fn init_does_not_attach_when_recreate_requested() {
        assert!(!should_attach_existing_session(true, true));
    }

    #[test]
    fn init_does_not_attach_missing_session() {
        assert!(!should_attach_existing_session(false, false));
    }

    #[test]
    fn init_restarts_tl_for_new_plan_with_live_or_dead_window() {
        assert_eq!(
            tl_window_recovery_action(false, false, true),
            TlWindowRecoveryAction::RemoveAndRelaunch
        );
        assert_eq!(
            tl_window_recovery_action(false, true, false),
            TlWindowRecoveryAction::Keep
        );
        assert_eq!(
            tl_window_recovery_action(false, false, false),
            TlWindowRecoveryAction::Keep
        );
        assert_eq!(
            tl_window_recovery_action(true, true, false),
            TlWindowRecoveryAction::RemoveAndRelaunch
        );
        assert_eq!(
            tl_window_recovery_action(true, false, false),
            TlWindowRecoveryAction::RemoveAndRelaunch
        );
    }

    #[test]
    fn continue_resumes_failed_root_but_start_still_honors_only_approved_recovery() {
        let dir = tempfile::tempdir().unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());

        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_waiting"}}"#).unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());

        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_running"}}"#).unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());

        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        assert!(!root_tl_needs_resume(dir.path(), true).unwrap());

        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_failed"}}"#).unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());
        assert!(!root_tl_needs_resume(dir.path(), false).unwrap());
        assert_eq!(
            tl_window_recovery_action(
                false,
                false,
                root_tl_needs_resume(dir.path(), true).unwrap(),
            ),
            TlWindowRecoveryAction::RemoveAndRelaunch,
            "--continue must replace an exited TL pane for a saved failed root"
        );

        std::fs::write(
            root.join("run.json"),
            r#"{"fsm":{"phase":"tl_failed"},"gates":[{"name":"tl-ordered-child-recovery-child-a","status":"approved"}],"slices":{"child-a":{"status":"failed"}}}"#,
        )
        .unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());
        assert!(root_tl_needs_resume(dir.path(), false).unwrap());

        std::fs::write(
            root.join("run.json"),
            r#"{"fsm":{"phase":"tl_failed"},"gates":[{"name":"tl-ordered-child-recovery-child-a","status":"approved"}],"slices":{"child-a":{"status":"pending"}}}"#,
        )
        .unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());
        assert!(!root_tl_needs_resume(dir.path(), false).unwrap());

        std::fs::write(root.join("run.json"), r#"{"phase":"done"}"#).unwrap();
        let error = root_tl_needs_resume(dir.path(), true).unwrap_err();
        assert!(error.to_string().contains("unsupported TL checkpoint"));

        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_waiting"}}"#).unwrap();
        assert!(root_tl_needs_resume(dir.path(), true).unwrap());
    }

    #[test]
    fn root_tl_needs_resume_recognizes_every_shipped_controller_phase() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        // The shipped controller's TLPhase set. `tl_finalizing` is a live
        // finalization boundary and `tl_parked` still needs its TL window, so
        // neither may be reported as an unsupported checkpoint.
        for phase in [
            "tl_planning",
            "tl_dispatching",
            "tl_running",
            "tl_waiting",
            "tl_merging",
            "tl_all_merged",
            "tl_pr_filed",
            "tl_finalizing",
            "tl_parked",
        ] {
            std::fs::write(
                root.join("run.json"),
                format!(r#"{{"fsm":{{"phase":"{phase}"}}}}"#),
            )
            .unwrap();
            assert!(
                root_tl_needs_resume(dir.path(), true).unwrap(),
                "{phase} must request a TL window"
            );
        }
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        assert!(!root_tl_needs_resume(dir.path(), true).unwrap());
    }

    #[test]
    fn interrupted_pre_checkpoint_start_relaunches_the_accepted_plan_without_continue_guard() {
        let interrupted = InterruptedControllerStartup::TargetStopped {
            original_continue_mode: false,
            root_run_id: None,
        };
        assert!(!interrupted_startup_continue_mode(&interrupted, true));

        let interrupted_continue = InterruptedControllerStartup::TargetStopped {
            original_continue_mode: true,
            root_run_id: Some("root".to_owned()),
        };
        assert!(interrupted_startup_continue_mode(
            &interrupted_continue,
            true
        ));
        assert!(!interrupted_startup_continue_mode(
            &InterruptedControllerStartup::None,
            false
        ));
    }

    #[test]
    fn startup_intent_binds_target_to_its_exact_session_epoch_and_server() {
        let target = ControllerPaneTarget {
            schema_version: 1,
            controller_epoch: "controller-123-45".to_owned(),
            tmux_session: "workspace".to_owned(),
            window_id: WindowId::parse("@7").unwrap(),
            pane_id: exomonad_core::services::tmux_ipc::PaneId::parse("%9").unwrap(),
            pane_pid: 123,
            pane_start_ticks: 456,
            tmux_server_pid: 321,
            tmux_server_start_ticks: 654,
        };
        let intent = ControllerStartupIntent {
            schema_version: 1,
            controller_epoch: target.controller_epoch.clone(),
            previous_controller_epoch: Some("controller-old-44".to_owned()),
            tmux_session: target.tmux_session.clone(),
            tmux_server_pid: target.tmux_server_pid,
            tmux_server_start_ticks: target.tmux_server_start_ticks,
            continue_mode: true,
            root_run_id: Some("root".to_owned()),
            target: Some(target.clone()),
            phase: ControllerStartupPhase::TargetCreated,
        };
        intent.validate().unwrap();

        let mut conflicting_session = intent.clone();
        conflicting_session.target.as_mut().unwrap().tmux_session = "other".to_owned();
        assert!(conflicting_session.validate().is_err());

        let mut conflicting_epoch = intent.clone();
        conflicting_epoch.target.as_mut().unwrap().controller_epoch = "older-epoch".to_owned();
        assert!(conflicting_epoch.validate().is_err());

        let mut conflicting_server = intent.clone();
        conflicting_server.target.as_mut().unwrap().tmux_server_pid += 1;
        assert!(conflicting_server.validate().is_err());

        let mut missing_run_id = intent;
        missing_run_id.root_run_id = None;
        assert!(missing_run_id.validate().is_err());
    }

    #[test]
    fn startup_intent_phase_cannot_claim_reconciliation_without_a_target() {
        let intent = ControllerStartupIntent {
            schema_version: 1,
            controller_epoch: "controller-123-45".to_owned(),
            previous_controller_epoch: None,
            tmux_session: "workspace".to_owned(),
            tmux_server_pid: 321,
            tmux_server_start_ticks: 654,
            continue_mode: false,
            root_run_id: None,
            target: None,
            phase: ControllerStartupPhase::Released,
        };
        assert!(intent.validate().is_err());
    }

    #[test]
    fn requested_startup_reconciles_epoch_write_only_when_previous_marker_matches() {
        let dir = tempfile::tempdir().unwrap();
        let marker = controller_epoch_path(dir.path());
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "controller-old-44\n").unwrap();
        let intent = ControllerStartupIntent {
            schema_version: 1,
            controller_epoch: "controller-new-45".to_owned(),
            previous_controller_epoch: Some("controller-old-44".to_owned()),
            tmux_session: "workspace".to_owned(),
            tmux_server_pid: 321,
            tmux_server_start_ticks: 654,
            continue_mode: false,
            root_run_id: None,
            target: None,
            phase: ControllerStartupPhase::Requested,
        };

        ensure_controller_epoch_for_startup(dir.path(), &intent).unwrap();
        assert_eq!(
            read_controller_epoch_state(dir.path()).unwrap().as_deref(),
            Some("controller-new-45")
        );

        std::fs::write(&marker, "controller-foreign-46\n").unwrap();
        let error = ensure_controller_epoch_for_startup(dir.path(), &intent).unwrap_err();
        assert!(error
            .to_string()
            .contains("conflicts with the current marker"));
        assert_eq!(
            read_controller_epoch_state(dir.path()).unwrap().as_deref(),
            Some("controller-foreign-46")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn interrupted_target_creation_is_adopted_by_epoch_without_name_scanning() {
        use exomonad_core::services::tmux_ipc::TmuxIpc;

        let tmux = TmuxTestServer::new();
        let dir = tempfile::tempdir().unwrap();
        let session = format!("exo-init-startup-{}", std::process::id());
        let new_session = tmux
            .command()
            .args(["new-session", "-d", "-s", &session, "sleep", "300"])
            .output()
            .expect("create isolated tmux session");
        assert!(new_session.status.success());
        let ipc = TmuxIpc::new(&session);
        let server = ipc.server_identity().await.unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.json"),
            r#"{"run_id":"root","fsm":{"phase":"tl_done"}}"#,
        )
        .unwrap();
        let epoch = "controller-startup-recovery-1290";
        std::fs::write(controller_epoch_path(dir.path()), format!("{epoch}\n")).unwrap();
        let intent = ControllerStartupIntent {
            schema_version: 1,
            controller_epoch: epoch.to_owned(),
            previous_controller_epoch: None,
            tmux_session: session.clone(),
            tmux_server_pid: server.pid,
            tmux_server_start_ticks: server.start_ticks,
            continue_mode: false,
            root_run_id: None,
            target: None,
            phase: ControllerStartupPhase::Requested,
        };
        persist_controller_startup_intent(dir.path(), &intent).unwrap();
        let created = ipc
            .new_window_with_environment(
                "TL",
                dir.path(),
                "/bin/sh",
                "sleep 300",
                &[("EXOMONAD_CONTROLLER_EPOCH", epoch)],
            )
            .await
            .unwrap();
        ipc.set_window_remain_on_exit(&created.window_id, true)
            .await
            .unwrap();
        // The pane's environment is only visible after tmux has spawned the
        // process. Under parallel load that can lag window creation, so wait
        // for the exact epoch to appear instead of racing the scan.
        let deadline = Instant::now() + Duration::from_secs(10);
        while locate_controller_target_by_epoch(&ipc, epoch)
            .await
            .unwrap()
            .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "controller pane never exposed its startup epoch"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        assert_eq!(
            reconcile_interrupted_controller_startup(&ipc, dir.path())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed
        );
        let ownership = read_controller_ownership(dir.path()).await.unwrap();
        assert_eq!(ownership.controller_epoch, epoch);
        assert_eq!(ownership.run_id, "root");
        assert_eq!(ownership.window_id, created.window_id);
        assert_eq!(ownership.pane_id, created.pane_id);
        assert!(read_controller_startup_intent(dir.path())
            .unwrap()
            .is_none());
        assert!(!dir
            .path()
            .join(".exo/tl-loop/root/controller-target.pending.json")
            .exists());
        let tl_windows = ipc
            .list_windows()
            .await
            .unwrap()
            .into_iter()
            .filter(|window| window.window_name == "TL")
            .count();
        assert_eq!(
            tl_windows, 1,
            "recovery adopts the exact created target once"
        );
    }

    struct ControllerStartupHandoffFixture {
        _server: TmuxTestServer,
        dir: tempfile::TempDir,
        ipc: exomonad_core::services::tmux_ipc::TmuxIpc,
        session: String,
        target: Option<ControllerPaneTarget>,
    }

    impl ControllerStartupHandoffFixture {
        async fn start(
            tag: &str,
            controller_epoch: &str,
            previous_epoch: Option<&str>,
            run_id: &str,
        ) -> Self {
            Self::start_with_command(tag, controller_epoch, previous_epoch, run_id, |_| {
                "sleep 300".to_owned()
            })
            .await
        }

        async fn start_with_command<F>(
            tag: &str,
            controller_epoch: &str,
            previous_epoch: Option<&str>,
            run_id: &str,
            command: F,
        ) -> Self
        where
            F: FnOnce(&Path) -> String,
        {
            use exomonad_core::services::tmux_ipc::TmuxIpc;

            let server = TmuxTestServer::new();
            let dir = tempfile::tempdir().unwrap();
            let session = format!("exo-shutdown-handoff-{}-{tag}", std::process::id());
            let status = server
                .command()
                .args([
                    "new-session",
                    "-d",
                    "-s",
                    &session,
                    "-n",
                    "root",
                    "sleep",
                    "300",
                ])
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .status()
                .expect("start the isolated controller handoff tmux server");
            assert!(status.success(), "isolated tmux session starts");
            let ipc = TmuxIpc::new(&session);
            let root = dir.path().join(".exo/tl-loop/root");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("run.json"),
                format!(r#"{{"run_id":"{run_id}","fsm":{{"phase":"tl_running"}}}}"#),
            )
            .unwrap();
            let mut fixture = Self {
                _server: server,
                dir,
                ipc,
                session,
                target: None,
            };
            let command = command(fixture.project_dir());
            let target = fixture
                .begin_controller_attempt(controller_epoch, previous_epoch, run_id, &command)
                .await;
            fixture.target = Some(target);
            fixture
        }

        fn project_dir(&self) -> &Path {
            self.dir.path()
        }

        fn target(&self) -> &ControllerPaneTarget {
            self.target.as_ref().expect("fixture has an attempt")
        }

        /// Start one more controller attempt in this fixture's project, tmux
        /// server and session, exactly as `launch_tl_recovery` would: allocate
        /// (or accept) the epoch, advance the epoch marker, persist the startup
        /// fence with the previous marker, then create the gated pane.
        async fn begin_controller_attempt(
            &self,
            controller_epoch: &str,
            previous_epoch: Option<&str>,
            run_id: &str,
            command: &str,
        ) -> ControllerPaneTarget {
            let server = self.ipc.server_identity().await.unwrap();
            let previous_marker = read_controller_epoch_state(self.project_dir()).unwrap();
            let previous = previous_epoch.map(str::to_owned).or(previous_marker);
            let target = self.spawn_controller_pane(controller_epoch, command).await;
            std::fs::write(
                controller_epoch_path(self.project_dir()),
                format!("{controller_epoch}\n"),
            )
            .unwrap();
            let intent = ControllerStartupIntent {
                schema_version: 1,
                controller_epoch: controller_epoch.to_owned(),
                previous_controller_epoch: previous,
                tmux_session: self.session.clone(),
                tmux_server_pid: server.pid,
                tmux_server_start_ticks: server.start_ticks,
                continue_mode: true,
                root_run_id: Some(run_id.to_owned()),
                target: Some(target.clone()),
                phase: ControllerStartupPhase::TargetCreated,
            };
            persist_controller_startup_intent(self.project_dir(), &intent).unwrap();
            persist_pending_controller_ownership(self.project_dir(), &target.with_run_id(run_id))
                .await
                .unwrap();
            target
        }

        /// Create one extra controller-shaped pane and capture its exact target
        /// without touching the epoch marker, startup fence or pending record.
        /// Used to seed a stopped committed target from an earlier attempt.
        async fn spawn_controller_pane(
            &self,
            controller_epoch: &str,
            command: &str,
        ) -> ControllerPaneTarget {
            let created = self
                .ipc
                .new_window_with_environment(
                    "TL",
                    self.project_dir(),
                    "/bin/sh",
                    command,
                    &[("EXOMONAD_CONTROLLER_EPOCH", controller_epoch)],
                )
                .await
                .unwrap();
            self.ipc
                .set_window_remain_on_exit(&created.window_id, true)
                .await
                .unwrap();
            capture_controller_pane_target(
                &self.ipc,
                controller_epoch,
                created.window_id,
                created.pane_id,
            )
            .await
            .unwrap()
        }

        async fn kill_controller_pane(&self, target: &ControllerPaneTarget) {
            self.ipc.kill_pane(&target.pane_id).await.unwrap();
        }

        async fn controller_pane_is_dead(&self, target: &ControllerPaneTarget) -> bool {
            match self
                .ipc
                .pane_snapshot(&self.session, &target.window_id, &target.pane_id)
                .await
                .unwrap()
            {
                Some(pane) => pane.dead,
                None => true,
            }
        }

        async fn wait_until_controller_pane_stops(&self, target: &ControllerPaneTarget) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.controller_pane_is_dead(target).await {
                assert!(
                    Instant::now() < deadline,
                    "the controller pane must stop when startup does not commit"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        async fn assert_controller_pane_live(&self) {
            self.assert_target_pane_live(self.target()).await;
        }

        async fn assert_target_pane_live(&self, target: &ControllerPaneTarget) {
            let pane = self
                .ipc
                .pane_snapshot(&self.session, &target.window_id, &target.pane_id)
                .await
                .unwrap()
                .expect("the retained controller pane is observable");
            assert!(!pane.dead, "the retained controller pane stays alive");
            assert_eq!(pane.pid, target.pane_pid);
        }

        async fn tl_window_count(&self) -> usize {
            self.ipc
                .list_windows()
                .await
                .unwrap()
                .into_iter()
                .filter(|window| window.window_name == "TL")
                .count()
        }
    }

    fn workspace_shutdown_handoff(
        operation_id: &str,
        run_id: &str,
        controller_epoch: &str,
        tmux_session: &str,
    ) -> WorkspaceShutdownIntent {
        WorkspaceShutdownIntent {
            schema_version: 1,
            operation_id: operation_id.to_owned(),
            phase: WorkspaceShutdownPhase::Complete,
            requested_at: 1,
            completed_at: Some(2),
            target: exomonad_core::services::agent_control::ControllerPaneOwnership {
                schema_version: 1,
                controller_epoch: controller_epoch.to_owned(),
                run_id: run_id.to_owned(),
                tmux_session: tmux_session.to_owned(),
                window_id: WindowId::parse("@41").unwrap(),
                pane_id: PaneId::parse("%41").unwrap(),
                pane_pid: 4321,
                pane_start_ticks: 8765,
                tmux_server_pid: 999,
                tmux_server_start_ticks: 111,
            },
            controllers: Vec::new(),
            preserved_worker_panes: 0,
            blocker: None,
        }
    }

    fn write_workspace_shutdown_handoff(
        project_dir: &Path,
        intent: &WorkspaceShutdownIntent,
    ) -> Vec<u8> {
        let path = project_dir.join(WORKSPACE_SHUTDOWN_RELATIVE_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec_pretty(intent).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        bytes
    }

    fn handoff_archive_path(project_dir: &Path, operation_id: &str) -> PathBuf {
        project_dir
            .join(WORKSPACE_SHUTDOWN_ARCHIVE_RELATIVE_DIR)
            .join(format!("{operation_id}.json"))
    }

    fn handoff_evidence_path(project_dir: &Path, operation_id: &str) -> PathBuf {
        project_dir
            .join(WORKSPACE_SHUTDOWN_ARCHIVE_RELATIVE_DIR)
            .join(format!("{operation_id}.evidence.json"))
    }

    fn assert_handoff_evidence(
        project_dir: &Path,
        operation_id: &str,
        recorded_session: &str,
        adopting_session: &str,
        run_id: &str,
        recorded_epoch: &str,
        adopting_epoch: &str,
    ) {
        let path = handoff_evidence_path(project_dir, operation_id);
        let evidence: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(evidence["schema_version"], 1);
        assert_eq!(evidence["operation_id"], operation_id);
        assert_eq!(evidence["run_id"], run_id);
        assert_eq!(evidence["recorded_tmux_session"], recorded_session);
        assert_eq!(evidence["adopting_tmux_session"], adopting_session);
        assert_eq!(evidence["recorded_controller_epoch"], recorded_epoch);
        assert_eq!(evidence["adopting_controller_epoch"], adopting_epoch);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn completed_workspace_shutdown_handoff_is_archived_in_the_same_session() {
        let previous = "controller-previous-same";
        let current = "controller-current-same";
        let fixture =
            ControllerStartupHandoffFixture::start("same", current, Some(previous), "root").await;
        let handoff =
            workspace_shutdown_handoff("op-same-session", "root", previous, &fixture.session);
        let active_bytes = write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed
        );

        let archive = handoff_archive_path(fixture.project_dir(), "op-same-session");
        assert_eq!(
            std::fs::read(&archive).unwrap(),
            active_bytes,
            "the archive stays byte-identical to the completed intent"
        );
        assert!(!fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_handoff_evidence(
            fixture.project_dir(),
            "op-same-session",
            &fixture.session,
            &fixture.session,
            "root",
            previous,
            current,
        );
        let ownership = read_controller_ownership(fixture.project_dir())
            .await
            .unwrap();
        assert_eq!(ownership.run_id, "root");
        assert_eq!(ownership.controller_epoch, current);
        assert!(!fixture
            .project_dir()
            .join(exomonad_core::services::agent_control::ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_none());
        assert_eq!(fixture.tl_window_count().await, 1);
        fixture.assert_controller_pane_live().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn completed_workspace_shutdown_handoff_adopts_a_session_override_for_the_same_run() {
        let previous = "controller-previous-override";
        let current = "controller-current-override";
        let fixture =
            ControllerStartupHandoffFixture::start("override", current, Some(previous), "root")
                .await;
        // The supported shutdown recorded the default session; this run was
        // continued through an explicit --session override.
        let recorded_session = "workspace";
        let handoff =
            workspace_shutdown_handoff("op-session-override", "root", previous, recorded_session);
        let active_bytes = write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed
        );

        assert_eq!(
            std::fs::read(handoff_archive_path(
                fixture.project_dir(),
                "op-session-override"
            ))
            .unwrap(),
            active_bytes
        );
        assert_handoff_evidence(
            fixture.project_dir(),
            "op-session-override",
            recorded_session,
            &fixture.session,
            "root",
            previous,
            current,
        );
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn completed_handoff_adopts_its_own_stopped_committed_controller_lifetime() {
        let shutdown_epoch = "controller-shutdown-own";
        let current = "controller-current-own";
        let fixture =
            ControllerStartupHandoffFixture::start("own", current, Some(shutdown_epoch), "root")
                .await;
        // A supported `shutdown --workspace` leaves the stopped lifetime as the
        // committed ownership record. Its epoch equals the handoff epoch, and
        // that must stay adoptable because the exact pane has ended.
        let stopped = fixture
            .spawn_controller_pane(shutdown_epoch, "sleep 300")
            .await;
        fixture.kill_controller_pane(&stopped).await;
        persist_controller_ownership(fixture.project_dir(), &stopped.with_run_id("root"))
            .await
            .unwrap();
        let handoff =
            workspace_shutdown_handoff("op-own-stopped", "root", shutdown_epoch, &fixture.session);
        let active_bytes = write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed
        );
        assert_eq!(
            std::fs::read(handoff_archive_path(
                fixture.project_dir(),
                "op-own-stopped"
            ))
            .unwrap(),
            active_bytes
        );
        let ownership = read_controller_ownership(fixture.project_dir())
            .await
            .unwrap();
        assert_eq!(ownership.controller_epoch, current);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn prior_failed_continue_epoch_does_not_block_the_completed_handoff() {
        let shutdown_epoch = "controller-shutdown-before-failure";
        let failed_epoch = "controller-failed-continue";
        let current = "controller-retry-continue";
        // A later failed `init --continue` advanced the epoch marker and left a
        // stopped committed target. The completed handoff still names the
        // earlier lifetime that the supported shutdown stopped.
        let fixture = ControllerStartupHandoffFixture::start(
            "prior-failed",
            current,
            Some(failed_epoch),
            "root",
        )
        .await;
        let failed = fixture
            .spawn_controller_pane(failed_epoch, "sleep 300")
            .await;
        fixture.kill_controller_pane(&failed).await;
        persist_controller_ownership(fixture.project_dir(), &failed.with_run_id("root"))
            .await
            .unwrap();
        let handoff =
            workspace_shutdown_handoff("op-prior-failed", "root", shutdown_epoch, &fixture.session);
        let active_bytes = write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed,
            "a handoff for an ended lifetime must be adopted after a later epoch marker"
        );
        assert_eq!(
            std::fs::read(handoff_archive_path(
                fixture.project_dir(),
                "op-prior-failed"
            ))
            .unwrap(),
            active_bytes
        );
        assert_handoff_evidence(
            fixture.project_dir(),
            "op-prior-failed",
            &fixture.session,
            &fixture.session,
            "root",
            shutdown_epoch,
            current,
        );
        let ownership = read_controller_ownership(fixture.project_dir())
            .await
            .unwrap();
        assert_eq!(ownership.controller_epoch, current);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn completed_handoff_naming_a_live_committed_controller_fails_before_release() {
        let handoff_epoch = "controller-live-committed";
        let current = "controller-current-live-committed";
        let fixture = ControllerStartupHandoffFixture::start(
            "live-committed",
            current,
            Some(handoff_epoch),
            "root",
        )
        .await;
        // The committed ownership record still has a live exact pane, so this
        // epoch is owned by a current controller and cannot be an ended
        // lifetime named by a completed shutdown handoff.
        let live = fixture
            .spawn_controller_pane(handoff_epoch, "sleep 300")
            .await;
        persist_controller_ownership(fixture.project_dir(), &live.with_run_id("root"))
            .await
            .unwrap();
        let handoff = workspace_shutdown_handoff(
            "op-live-committed",
            "root",
            handoff_epoch,
            &fixture.session,
        );
        write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        let error = reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
            .await
            .expect_err("a handoff naming a live controller lifetime must fail");
        assert!(
            format!("{error:#}").contains(WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE),
            "unexpected diagnostic: {error:#}"
        );
        assert!(
            !controller_start_release_path(fixture.project_dir(), current).exists(),
            "the controller must not be released"
        );
        let ownership = read_controller_ownership(fixture.project_dir())
            .await
            .unwrap();
        assert_eq!(
            ownership.controller_epoch, handoff_epoch,
            "no new ownership is committed by the rejected startup"
        );
        assert!(fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_handoff_evidence_is_absent(fixture.project_dir(), "op-live-committed");
        fixture.assert_target_pane_live(&live).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn completed_handoff_naming_the_starting_epoch_fails_before_release() {
        let previous = "controller-previous-starting";
        let current = "controller-current-starting";
        let fixture =
            ControllerStartupHandoffFixture::start("starting", current, Some(previous), "root")
                .await;
        let handoff =
            workspace_shutdown_handoff("op-starting-epoch", "root", current, &fixture.session);
        write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        let error = reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
            .await
            .expect_err("a handoff naming the starting epoch must fail");
        assert!(format!("{error:#}").contains(WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE));
        assert!(!controller_start_release_path(fixture.project_dir(), current).exists());
        assert!(!fixture
            .project_dir()
            .join(ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn conflicting_workspace_shutdown_archive_fails_before_controller_release() {
        let previous = "controller-previous-conflict";
        let current = "controller-current-conflict";
        let fixture =
            ControllerStartupHandoffFixture::start("conflict", current, Some(previous), "root")
                .await;
        let handoff = workspace_shutdown_handoff("op-conflict", "root", previous, &fixture.session);
        write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);
        let archive = handoff_archive_path(fixture.project_dir(), "op-conflict");
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(&archive, b"{\"different\":true}").unwrap();

        let error = reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
            .await
            .expect_err("a conflicting archive must fail before release");
        assert!(
            format!("{error:#}").contains(WORKSPACE_SHUTDOWN_ARCHIVE_CONFLICT_MESSAGE),
            "unexpected diagnostic: {error:#}"
        );
        assert!(
            !controller_start_release_path(fixture.project_dir(), current).exists(),
            "the controller must not be released"
        );
        assert!(!fixture
            .project_dir()
            .join(ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_some());
        assert_eq!(
            read_controller_epoch_state(fixture.project_dir())
                .unwrap()
                .as_deref(),
            Some(current)
        );
        assert!(fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_eq!(std::fs::read(&archive).unwrap(), b"{\"different\":true}");
        fixture.assert_controller_pane_live().await;
    }

    /// A controller that waits for init's startup commit exactly like
    /// `tl_loop.loop.startup_handoff`: the startup fence must disappear and the
    /// final `controller-target.json` ownership must exist for this run/epoch.
    /// When startup never completes, it gives up on its own and exits.
    fn controller_that_stops_when_startup_does_not_commit(project_dir: &Path) -> String {
        let intent = shell_escape::escape(
            controller_startup_intent_path(project_dir)
                .display()
                .to_string()
                .into(),
        );
        let owner = shell_escape::escape(
            project_dir
                .join(ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH)
                .display()
                .to_string()
                .into(),
        );
        format!(
            "attempts=0; while [ \"$attempts\" -lt 70 ]; do \
             if [ ! -f {intent} ] && [ -f {owner} ]; then sleep 300; exit 0; fi; \
             attempts=$((attempts + 1)); sleep 0.1; done; exit 1"
        )
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn post_release_archive_failure_then_stopped_pane_retry_archives_the_handoff_once() {
        let shutdown_epoch = "controller-shutdown-retry";
        let failed_epoch = "controller-failed-retry";
        let retry_epoch = "controller-second-retry";
        let fixture = ControllerStartupHandoffFixture::start_with_command(
            "retry",
            failed_epoch,
            Some(shutdown_epoch),
            "root",
            controller_that_stops_when_startup_does_not_commit,
        )
        .await;
        let handoff =
            workspace_shutdown_handoff("op-retry-once", "root", shutdown_epoch, &fixture.session);
        let active_bytes = write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        let error = reconcile_interrupted_controller_startup_with_archive(
            &fixture.ipc,
            fixture.project_dir(),
            |_: &Path, _: &ValidatedWorkspaceShutdownHandoff, _: &str, _: &str| {
                Err(anyhow::anyhow!("injected post-release archive failure"))
            },
        )
        .await
        .expect_err("the injected archive failure must fail the commit");
        assert!(format!("{error:#}").contains("injected post-release archive failure"));
        assert!(format!("{error:#}").contains("resumable"));
        assert!(controller_start_release_path(fixture.project_dir(), failed_epoch).exists());
        assert_eq!(
            read_controller_ownership(fixture.project_dir())
                .await
                .unwrap()
                .controller_epoch,
            failed_epoch
        );
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_some());
        assert!(fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_handoff_evidence_is_absent(fixture.project_dir(), "op-retry-once");

        // The retained controller waits for the startup fence to disappear and
        // the exact ownership to commit; because startup never committed it
        // stops on its own.
        fixture
            .wait_until_controller_pane_stops(fixture.target())
            .await;

        // Next `init --continue`: the stopped-pane recovery commits the stopped
        // target and clears the fence without archiving the still-active
        // handoff.
        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::TargetStopped {
                original_continue_mode: true,
                root_run_id: Some("root".to_owned()),
            }
        );
        assert!(fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_handoff_evidence_is_absent(fixture.project_dir(), "op-retry-once");
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_none());
        assert!(!fixture
            .project_dir()
            .join(ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());

        // The relaunch creates exactly one new controller epoch; the next
        // startup must adopt the earlier completed handoff and archive it once.
        let retry_target = fixture
            .begin_controller_attempt(retry_epoch, None, "root", "sleep 300")
            .await;
        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed
        );
        assert_eq!(
            std::fs::read(handoff_archive_path(fixture.project_dir(), "op-retry-once")).unwrap(),
            active_bytes
        );
        assert!(!fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_handoff_evidence(
            fixture.project_dir(),
            "op-retry-once",
            &fixture.session,
            &fixture.session,
            "root",
            shutdown_epoch,
            retry_epoch,
        );
        let ownership = read_controller_ownership(fixture.project_dir())
            .await
            .unwrap();
        assert_eq!(ownership.controller_epoch, retry_epoch);
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_none());
        assert_eq!(
            fixture.tl_window_count().await,
            1,
            "the retry owns the only TL window"
        );
        assert!(
            fixture.controller_pane_is_dead(fixture.target()).await,
            "the failed attempt's pane is not revived"
        );
        let archived_files = std::fs::read_dir(
            fixture
                .project_dir()
                .join(WORKSPACE_SHUTDOWN_ARCHIVE_RELATIVE_DIR),
        )
        .unwrap()
        .filter_map(Result::ok)
        .count();
        assert_eq!(
            archived_files, 2,
            "exactly one archived handoff and one evidence record"
        );
        fixture.assert_target_pane_live(&retry_target).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn incomplete_workspace_shutdown_handoff_fails_before_controller_release() {
        let previous = "controller-previous-incomplete";
        let current = "controller-current-incomplete";
        let fixture =
            ControllerStartupHandoffFixture::start("incomplete", current, Some(previous), "root")
                .await;
        let mut handoff =
            workspace_shutdown_handoff("op-incomplete", "root", previous, &fixture.session);
        handoff.phase = WorkspaceShutdownPhase::Requested;
        write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        let error = reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
            .await
            .expect_err("a non-complete handoff must fail init");
        assert!(
            format!("{error:#}").contains(WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE),
            "unexpected diagnostic: {error:#}"
        );
        assert!(
            !controller_start_release_path(fixture.project_dir(), current).exists(),
            "the controller must not be released"
        );
        assert!(
            !fixture
                .project_dir()
                .join(ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH)
                .exists(),
            "no controller ownership may be committed"
        );
        assert_eq!(
            read_controller_epoch_state(fixture.project_dir())
                .unwrap()
                .as_deref(),
            Some(current),
            "no epoch beyond the gated recovery state is written"
        );
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_some());
        assert_handoff_evidence_is_absent(fixture.project_dir(), "op-incomplete");
        fixture.assert_controller_pane_live().await;
    }

    fn assert_handoff_evidence_is_absent(project_dir: &Path, operation_id: &str) {
        assert!(!handoff_evidence_path(project_dir, operation_id).exists());
        assert!(!handoff_archive_path(project_dir, operation_id).exists());
    }

    #[tokio::test]
    async fn unsupported_workspace_shutdown_handoff_schema_fails_before_release() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.json"),
            r#"{"run_id":"root","fsm":{"phase":"tl_running"}}"#,
        )
        .unwrap();
        let mut handoff =
            workspace_shutdown_handoff("op-schema", "root", "controller-old", "workspace");
        handoff.schema_version = 2;
        write_workspace_shutdown_handoff(dir.path(), &handoff);

        let ipc = exomonad_core::services::tmux_ipc::TmuxIpc::new("unused-schema");
        let error = launch_tl_recovery(
            &ipc,
            dir.path(),
            "/bin/sh",
            Path::new("/tmp/exo-tl-loop"),
            &Config::default(),
            &accepted_role_configuration_for_unit_test("sha256:v2:unit-test"),
            None,
            true,
        )
        .await
        .expect_err("an unsupported handoff must fail before release");
        assert!(
            format!("{error:#}").contains(WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE),
            "unexpected diagnostic: {error:#}"
        );
        assert!(!controller_epoch_path(dir.path()).exists());
        assert!(!controller_startup_intent_path(dir.path()).exists());
        assert!(!dir
            .path()
            .join(exomonad_core::services::agent_control::ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());
    }

    #[tokio::test]
    async fn workspace_shutdown_handoff_from_another_run_fails_before_release() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.json"),
            r#"{"run_id":"root","fsm":{"phase":"tl_running"}}"#,
        )
        .unwrap();
        let handoff = workspace_shutdown_handoff(
            "op-other-run",
            "another-run",
            "controller-old",
            "workspace",
        );
        write_workspace_shutdown_handoff(dir.path(), &handoff);

        let ipc = exomonad_core::services::tmux_ipc::TmuxIpc::new("unused-run");
        let error = launch_tl_recovery(
            &ipc,
            dir.path(),
            "/bin/sh",
            Path::new("/tmp/exo-tl-loop"),
            &Config::default(),
            &accepted_role_configuration_for_unit_test("sha256:v2:unit-test"),
            None,
            true,
        )
        .await
        .expect_err("a handoff for another run must fail before release");
        assert!(format!("{error:#}").contains(WORKSPACE_SHUTDOWN_HANDOFF_SCOPE_MESSAGE));
        assert!(!controller_epoch_path(dir.path()).exists());
        assert!(!controller_startup_intent_path(dir.path()).exists());
    }

    #[tokio::test]
    async fn unsafe_workspace_shutdown_operation_id_fails_before_release() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.json"),
            r#"{"run_id":"root","fsm":{"phase":"tl_running"}}"#,
        )
        .unwrap();
        let handoff =
            workspace_shutdown_handoff("op/with/separators", "root", "controller-old", "workspace");
        write_workspace_shutdown_handoff(dir.path(), &handoff);

        let ipc = exomonad_core::services::tmux_ipc::TmuxIpc::new("unused-op-id");
        let error = launch_tl_recovery(
            &ipc,
            dir.path(),
            "/bin/sh",
            Path::new("/tmp/exo-tl-loop"),
            &Config::default(),
            &accepted_role_configuration_for_unit_test("sha256:v2:unit-test"),
            None,
            true,
        )
        .await
        .expect_err("an unsafe operation id must fail before release");
        assert!(
            format!("{error:#}").contains("unsafe for archival"),
            "unexpected diagnostic: {error:#}"
        );
        assert!(!controller_epoch_path(dir.path()).exists());
        assert!(!controller_startup_intent_path(dir.path()).exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn post_release_archive_failure_keeps_the_startup_resumable() {
        let previous = "controller-previous-resume";
        let current = "controller-current-resume";
        let fixture =
            ControllerStartupHandoffFixture::start("resume", current, Some(previous), "root").await;
        let handoff = workspace_shutdown_handoff("op-resume", "root", previous, &fixture.session);
        let active_bytes = write_workspace_shutdown_handoff(fixture.project_dir(), &handoff);

        let error = reconcile_interrupted_controller_startup_with_archive(
            &fixture.ipc,
            fixture.project_dir(),
            |_: &Path, _: &ValidatedWorkspaceShutdownHandoff, _: &str, _: &str| {
                Err(anyhow::anyhow!("injected post-release archive failure"))
            },
        )
        .await
        .expect_err("the injected archive failure must fail the commit");
        assert!(format!("{error:#}").contains("injected post-release archive failure"));
        assert!(
            format!("{error:#}").contains("resumable"),
            "the failure must state the resumable guarantee: {error:#}"
        );

        // The controller is released and its ownership committed, but the
        // pending target, startup fence, and exact pane are retained.
        assert!(controller_start_release_path(fixture.project_dir(), current).exists());
        assert!(fixture
            .project_dir()
            .join(ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert!(fixture
            .project_dir()
            .join(exomonad_core::services::agent_control::ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_some());
        assert!(fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert_eq!(
            std::fs::read(fixture.project_dir().join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)).unwrap(),
            active_bytes
        );
        assert!(!handoff_archive_path(fixture.project_dir(), "op-resume").exists());
        fixture.assert_controller_pane_live().await;

        // A later `init --continue` re-adopts the exact pane, retries the
        // archive, and commits without starting a second controller.
        assert_eq!(
            reconcile_interrupted_controller_startup(&fixture.ipc, fixture.project_dir())
                .await
                .unwrap(),
            InterruptedControllerStartup::Resumed
        );
        assert_eq!(
            std::fs::read(handoff_archive_path(fixture.project_dir(), "op-resume")).unwrap(),
            active_bytes
        );
        assert!(!fixture
            .project_dir()
            .join(WORKSPACE_SHUTDOWN_RELATIVE_PATH)
            .exists());
        assert!(read_controller_startup_intent(fixture.project_dir())
            .unwrap()
            .is_none());
        assert_eq!(fixture.tl_window_count().await, 1);
        fixture.assert_controller_pane_live().await;
    }

    #[tokio::test]
    async fn existing_workspace_shutdown_archive_is_idempotent_and_conflicts_still_fail() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let ipc = exomonad_core::services::tmux_ipc::TmuxIpc::new("unused-idempotent");
        let handoff =
            workspace_shutdown_handoff("op-idempotent", "root", "controller-old", "workspace");
        let bytes = write_workspace_shutdown_handoff(project_dir, &handoff);
        let validated = validate_completed_workspace_shutdown_handoff(
            &ipc,
            project_dir,
            "root",
            "controller-new",
        )
        .await
        .unwrap()
        .unwrap();

        // A previous attempt already archived this exact intent.
        let archive = handoff_archive_path(project_dir, "op-idempotent");
        std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
        std::fs::write(&archive, &bytes).unwrap();
        filesystem_workspace_shutdown_archive(
            project_dir,
            &validated,
            "workspace",
            "controller-new",
        )
        .unwrap();
        assert!(!project_dir.join(WORKSPACE_SHUTDOWN_RELATIVE_PATH).exists());
        assert_eq!(std::fs::read(&archive).unwrap(), bytes);
        let evidence_path = handoff_evidence_path(project_dir, "op-idempotent");
        let first_evidence = std::fs::read(&evidence_path).unwrap();
        let files = std::fs::read_dir(archive.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 2, "one archive and one evidence record");

        // Re-seeding the active intent and archiving again is a no-op for the
        // already-present archive and evidence.
        write_workspace_shutdown_handoff(project_dir, &handoff);
        let validated_again = validate_completed_workspace_shutdown_handoff(
            &ipc,
            project_dir,
            "root",
            "controller-new",
        )
        .await
        .unwrap()
        .unwrap();
        filesystem_workspace_shutdown_archive(
            project_dir,
            &validated_again,
            "workspace",
            "controller-new",
        )
        .unwrap();
        assert_eq!(std::fs::read(&evidence_path).unwrap(), first_evidence);
        assert_eq!(std::fs::read(&archive).unwrap(), bytes);

        // A different intent that claims the same operation id still conflicts,
        // and validation now rejects it before any controller side effect.
        let mut conflicting = handoff.clone();
        conflicting.completed_at = Some(3);
        write_workspace_shutdown_handoff(project_dir, &conflicting);
        let error = validate_completed_workspace_shutdown_handoff(
            &ipc,
            project_dir,
            "root",
            "controller-new",
        )
        .await
        .expect_err("a conflicting archive must fail");
        assert!(format!("{error:#}").contains("conflicts with its active intent"));
        assert_eq!(std::fs::read(&archive).unwrap(), bytes);
        assert!(project_dir.join(WORKSPACE_SHUTDOWN_RELATIVE_PATH).exists());
    }

    #[tokio::test]
    async fn workspace_shutdown_archive_evidence_excludes_unrelated_handoff_fields() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path();
        let ipc = exomonad_core::services::tmux_ipc::TmuxIpc::new("unused-evidence");
        let canary = "SECRET-CANARY-e7f3c1";
        let mut handoff =
            workspace_shutdown_handoff("op-evidence", "root", "controller-old", "workspace");
        handoff.blocker = Some(format!("shutdown detail {canary}"));
        write_workspace_shutdown_handoff(project_dir, &handoff);
        let validated = validate_completed_workspace_shutdown_handoff(
            &ipc,
            project_dir,
            "root",
            "controller-new",
        )
        .await
        .unwrap()
        .unwrap();
        filesystem_workspace_shutdown_archive(
            project_dir,
            &validated,
            "beast-accept",
            "controller-new",
        )
        .unwrap();

        let evidence =
            std::fs::read_to_string(handoff_evidence_path(project_dir, "op-evidence")).unwrap();
        assert!(
            !evidence.contains(canary),
            "archive evidence must not copy unrelated handoff text: {evidence}"
        );
        let evidence: Value = serde_json::from_str(&evidence).unwrap();
        assert_eq!(evidence["recorded_tmux_session"], "workspace");
        assert_eq!(evidence["adopting_tmux_session"], "beast-accept");
        assert_eq!(evidence["run_id"], "root");
    }

    #[test]
    fn both_controller_startup_paths_validate_the_handoff_before_release() {
        let source = include_str!("init.rs");
        let validation_fn = ["fn validate_completed_workspace", "_shutdown_handoff("].concat();
        let validation_call = ["validate_completed_workspace", "_shutdown_handoff("].concat();
        let archive_fn = ["fn filesystem_workspace", "_shutdown_archive("].concat();
        assert_eq!(
            source.matches(&validation_fn).count(),
            1,
            "both call sites share one validation function"
        );
        assert_eq!(
            source.matches(&archive_fn).count(),
            1,
            "both call sites share one archive function"
        );
        let signatures = [
            [
                "async fn reconcile_interrupted_controller",
                "_startup_with_archive<A>(",
            ]
            .concat(),
            ["async fn launch_tl", "_recovery("].concat(),
        ];
        for signature in signatures {
            let start = source
                .find(&signature)
                .unwrap_or_else(|| panic!("missing {signature}"));
            let rest = &source[start..];
            let end = rest
                .find("\nasync fn ")
                .into_iter()
                .chain(rest.find("\nfn "))
                .min()
                .unwrap_or(rest.len());
            let body = &rest[..end];
            let validate = body
                .find(&validation_call)
                .unwrap_or_else(|| panic!("{signature} must validate the handoff"));
            let release = body
                .find("release_controller_start(")
                .unwrap_or_else(|| panic!("{signature} must release the controller"));
            assert!(
                validate < release,
                "{signature} must validate the handoff before releasing the controller"
            );
            assert!(
                body.contains("commit_controller_startup_handoff("),
                "{signature} must commit through the shared handoff function"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_ordered_repair_leaves_pending_startup_recoverable_for_shutdown_and_retry() {
        use exomonad_core::services::agent_control::{
            AgentControlService, InvocationIdentityContext, InvocationMode, InvocationTrigger,
            Topology,
        };
        use exomonad_core::services::tmux_ipc::TmuxIpc;
        use exomonad_core::services::Services;
        use exomonad_core::services::{AgentIdentityRecord, AgentType};

        let project = tempfile::tempdir().unwrap();
        let project_dir = project.path().to_path_buf();
        let fixture = TmuxTestServer::new();
        let session = format!("exo-init-recovery-{}", std::process::id());
        let status = fixture
            .command()
            .args([
                "new-session",
                "-d",
                "-s",
                &session,
                "-n",
                "root",
                "sleep",
                "300",
            ])
            .status()
            .expect("start isolated init tmux server");
        assert!(status.success(), "isolated init tmux session starts");
        let ipc = TmuxIpc::new(&session);

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&project_dir)
                .status()
                .expect("run git fixture command");
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
        let child_worktree = project_dir.join(".exo/worktrees/child-a");
        run_git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "main.child-a",
            child_worktree.to_str().unwrap(),
            "main",
        ]);
        std::fs::create_dir_all(project_dir.join(".exo/tl-loop/root")).unwrap();
        std::fs::write(
            project_dir.join(".exo/tl-loop/root/run.json"),
            r#"{"run_id":"root","fsm":{"phase":"tl_running"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(project_dir.join(".exo/agents/root")).unwrap();
        std::fs::write(project_dir.join(".exo/agents/root/.birth_branch"), "main\n").unwrap();

        let record = AgentIdentityRecord {
            agent_name: exomonad_core::domain::AgentName::try_from_str("child-a").unwrap(),
            slug: exomonad_core::domain::Slug::try_from_str("child-a").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: exomonad_core::domain::BirthBranch::try_from_str("main.child-a").unwrap(),
            parent_branch: exomonad_core::domain::BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/child-a"),
            display_name: "🤖 child-a".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("child-a".to_string()),
        };
        let child_dir = project_dir.join(".exo/agents/child-a");
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(
            child_dir.join("identity.json"),
            serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();
        std::fs::write(
            project_dir.join(".exo/tl-loop/plan.json"),
            serde_json::to_vec(&serde_json::json!({
                "sub_tls": [{"name": "child-a", "agent_id": "child-a"}]
            }))
            .unwrap(),
        )
        .unwrap();

        let epoch = "controller-repair-failure";
        std::fs::write(controller_epoch_path(&project_dir), format!("{epoch}\n")).unwrap();
        let mut intent = ControllerStartupIntent {
            schema_version: 1,
            controller_epoch: epoch.to_owned(),
            previous_controller_epoch: None,
            tmux_session: session.clone(),
            tmux_server_pid: 0,
            tmux_server_start_ticks: 0,
            continue_mode: true,
            root_run_id: Some("root".to_owned()),
            target: None,
            phase: ControllerStartupPhase::Requested,
        };
        let server = ipc.server_identity().await.unwrap();
        intent.tmux_server_pid = server.pid;
        intent.tmux_server_start_ticks = server.start_ticks;
        persist_controller_startup_intent(&project_dir, &intent).unwrap();
        let created = ipc
            .new_window_with_environment(
                "TL",
                &project_dir,
                "/bin/sh",
                "sleep 300",
                &[("EXOMONAD_CONTROLLER_EPOCH", epoch)],
            )
            .await
            .unwrap();
        let target = capture_controller_pane_target(
            &ipc,
            epoch,
            created.window_id.clone(),
            created.pane_id.clone(),
        )
        .await
        .unwrap();
        intent.target = Some(target.clone());
        intent.phase = ControllerStartupPhase::TargetCreated;
        persist_controller_startup_intent(&project_dir, &intent).unwrap();
        let pending = target.with_run_id("root");
        persist_pending_controller_ownership(&project_dir, &pending)
            .await
            .unwrap();

        // The durable child invocation is Running but has no server to repair
        // it against, so startup preflight fails after the pending target and
        // fence were persisted.
        let child_routing = exomonad_core::domain::RoutingInfo::window_pane(
            created.window_id.clone(),
            created.pane_id.clone(),
        );
        let child = exomonad_core::services::agent_control::invocation::start_invocation_with_provenance_and_context_and_mode(
            &child_dir,
            AgentType::Codex,
            InvocationTrigger::Spawn,
            child_routing,
            None,
            None,
            None,
            None,
            Some(InvocationIdentityContext {
                runtime_agent_id: Some("child-a".to_string()),
                slice_id: Some("child-a".to_string()),
                branch: Some("main.child-a".to_string()),
                worktree: Some(record.working_dir.to_string_lossy().into_owned()),
            }),
            None,
            InvocationMode::Interactive,
        )
        .await
        .unwrap();
        let error = reconcile_continue_state_before_controller(&project_dir, &ipc, &target)
            .await
            .expect_err("child repair fails without the server socket");
        assert!(
            format!("{error:#}").contains("failed to repair ordered sub-TL child-a"),
            "unexpected repair diagnostic: {error:#}"
        );
        assert!(
            project_dir
                .join(
                    exomonad_core::services::agent_control::CONTROLLER_STARTUP_INTENT_RELATIVE_PATH
                )
                .exists(),
            "the startup fence remains for retry"
        );
        assert!(project_dir
            .join(exomonad_core::services::agent_control::ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());

        let mut services = Services::benchmark(project_dir.clone()).unwrap();
        services.agent_resolver = std::sync::Arc::new(
            exomonad_core::services::agent_resolver::AgentResolver::load(project_dir.clone()).await,
        );
        services.git_wt = std::sync::Arc::new(
            exomonad_core::services::git_worktree::GitWorktreeService::new(project_dir.clone()),
        );
        let service = AgentControlService::new(std::sync::Arc::new(services))
            .with_tmux_session(session.clone());
        let shutdown = service.shutdown_workspace_control_plane().await.unwrap();
        assert_eq!(shutdown.status, "complete");
        assert_eq!(shutdown.controllers_interrupted, 1);
        let killed = read_invocation(&child_dir).await.unwrap().unwrap();
        assert_eq!(killed.invocation_id, child.invocation_id);
        assert!(!killed.is_live());
        assert_eq!(
            killed.exit_classification.as_deref(),
            Some("workspace_control_plane_shutdown")
        );

        // The production init recovery path adopts the stopped pending startup
        // instead of rejecting it as a stale committed epoch.
        assert_eq!(
            reconcile_interrupted_controller_startup(&ipc, &project_dir)
                .await
                .unwrap(),
            InterruptedControllerStartup::TargetStopped {
                original_continue_mode: true,
                root_run_id: Some("root".to_owned()),
            }
        );
        assert!(!project_dir
            .join(exomonad_core::services::agent_control::ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert!(!project_dir
            .join(exomonad_core::services::agent_control::CONTROLLER_STARTUP_INTENT_RELATIVE_PATH)
            .exists());
        assert_eq!(
            read_controller_ownership(&project_dir)
                .await
                .unwrap()
                .controller_epoch,
            epoch
        );

        // Retry startup after the interrupted child repair. The stale ordered
        // spec is gone, so preflight succeeds and production provisioning
        // creates exactly one current child controller.
        std::fs::remove_file(project_dir.join(".exo/tl-loop/plan.json")).unwrap();
        std::fs::write(
            controller_epoch_path(&project_dir),
            "controller-retry-after-shutdown\n",
        )
        .unwrap();
        let retry_epoch = "controller-retry-after-shutdown";
        let mut retry = ControllerStartupIntent {
            schema_version: 1,
            controller_epoch: retry_epoch.to_owned(),
            previous_controller_epoch: Some(epoch.to_owned()),
            tmux_session: session.clone(),
            tmux_server_pid: server.pid,
            tmux_server_start_ticks: server.start_ticks,
            continue_mode: true,
            root_run_id: Some("root".to_owned()),
            target: None,
            phase: ControllerStartupPhase::Requested,
        };
        persist_controller_startup_intent(&project_dir, &retry).unwrap();
        let retried = ipc
            .new_window_with_environment(
                "TL",
                &project_dir,
                "/bin/sh",
                "sleep 300",
                &[("EXOMONAD_CONTROLLER_EPOCH", retry_epoch)],
            )
            .await
            .unwrap();
        let retry_target = capture_controller_pane_target(
            &ipc,
            retry_epoch,
            retried.window_id.clone(),
            retried.pane_id.clone(),
        )
        .await
        .unwrap();
        retry.target = Some(retry_target.clone());
        retry.phase = ControllerStartupPhase::TargetCreated;
        persist_controller_startup_intent(&project_dir, &retry).unwrap();
        let retry_pending = retry_target.with_run_id("root");
        persist_pending_controller_ownership(&project_dir, &retry_pending)
            .await
            .unwrap();
        reconcile_continue_state_before_controller(&project_dir, &ipc, &retry_target)
            .await
            .expect("retry startup preflight succeeds once the stale repair is gone");
        let successor_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect("retry provisions one current child controller");
        let successor = read_invocation(&child_dir).await.unwrap().unwrap();
        assert_eq!(successor.invocation_id, successor_id);
        assert_ne!(successor_id, child.invocation_id);
        assert_eq!(successor.generation, child.generation + 1);
        assert!(successor.is_live());
        assert_eq!(
            successor.prior_invocation_id.as_deref(),
            Some(child.invocation_id.as_str())
        );
        assert_eq!(
            service.provision_ordered_sub_tl(record).await.unwrap(),
            successor_id,
            "a repeated retry does not duplicate the child controller"
        );
        assert_eq!(
            read_invocation(&child_dir)
                .await
                .unwrap()
                .unwrap()
                .generation,
            successor.generation
        );
        // The fixture owns its isolated server and removes it on drop.
    }

    #[test]
    fn root_tl_resume_reports_corrupt_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), b"{not-json").unwrap();

        let error = root_tl_needs_resume(dir.path(), true).unwrap_err();
        assert!(error.to_string().contains("invalid TL checkpoint"));
    }

    #[test]
    fn startup_checkpoint_terminal_and_gate_are_operator_visible() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
              root.join("run.json"),
              r#"{"fsm":{"phase":"tl_failed"},"gates":[{"name":"tl-dispatch-failed-leaf-a","status":"pending"}],"slices":{"leaf-a":{"dispatch_error":"worktree is dirty"}}}"#,
          )
          .unwrap();

        let checkpoint = read_startup_checkpoint(dir.path()).unwrap();
        let message = startup_checkpoint_message(&checkpoint).unwrap();
        assert!(message.contains("phase=tl_failed"));
        assert!(message.contains("tl-dispatch-failed-leaf-a"));
        assert!(message.contains("python3 -m tl_loop gate --run-id root"));
        assert!(message.contains("worktree is dirty"));
        record_startup_checkpoint_classification(dir.path(), &checkpoint).unwrap();
        assert!(root.join("startup-classification.json").exists());
    }

    #[test]
    fn startup_checkpoint_nonterminal_is_not_treated_as_success() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.json"),
            r#"{"fsm":{"phase":"tl_waiting"},"gates":[]}"#,
        )
        .unwrap();

        assert_eq!(
            read_startup_checkpoint(dir.path()).unwrap(),
            StartupCheckpoint::Nonterminal {
                phase: "tl_waiting".to_string()
            }
        );
    }

    #[test]
    fn startup_checkpoint_pending_gates_do_not_park_active_phases() {
        let phases = [
            "tl_planning",
            "tl_dispatching",
            "tl_running",
            "tl_waiting",
            "tl_merging",
            "tl_all_merged",
            "tl_pr_filed",
        ];
        for phase in phases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(".exo/tl-loop/root");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("run.json"),
                format!(
                    r#"{{"fsm":{{"phase":"{phase}"}},"gates":[{{"name":"operator-review","status":"pending"}}]}}"#
                ),
            )
            .unwrap();

            assert_eq!(
                read_startup_checkpoint(dir.path()).unwrap(),
                StartupCheckpoint::Nonterminal {
                    phase: phase.to_string()
                }
            );
        }
    }

    #[test]
    fn startup_checkpoint_missing_is_not_treated_as_success() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(
            read_startup_checkpoint(dir.path()).unwrap(),
            StartupCheckpoint::Missing
        );
        assert!(startup_checkpoint_message(&StartupCheckpoint::Missing).is_none());
    }

    #[test]
    fn startup_checkpoint_parse_error_preserves_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"phase":"done"}"#).unwrap();

        let error = read_startup_checkpoint(dir.path()).unwrap_err();
        assert!(error.to_string().contains("unsupported TL checkpoint"));
        assert!(error.to_string().contains("missing string /fsm/phase"));
    }

    #[test]
    fn recreate_refuses_unanswered_gate_without_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("run.json"),
            r#"{"fsm":{"phase":"tl_failed"},"gates":[{"name":"review","status":"pending"}]}"#,
        )
        .unwrap();

        let error = ensure_recreate_allowed(dir.path(), false).unwrap_err();
        assert!(error.to_string().contains("--allow-pending-gate"));
        ensure_recreate_allowed(dir.path(), true).unwrap();
    }

    #[test]
    fn start_refuses_nonterminal_checkpoint_and_names_safe_modes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_waiting"}}"#).unwrap();
        let error = ensure_start_allowed(dir.path()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("--continue"));
        assert!(message.contains("--recreate"));
    }

    #[test]
    fn start_allows_missing_or_terminal_checkpoint() {
        let missing = tempfile::tempdir().unwrap();
        ensure_start_allowed(missing.path()).unwrap();

        let terminal = tempfile::tempdir().unwrap();
        let root = terminal.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("run.json"), r#"{"fsm":{"phase":"tl_done"}}"#).unwrap();
        ensure_start_allowed(terminal.path()).unwrap();
    }

    #[test]
    fn archive_controller_exit_reason_preserves_prior_failure() {
        let dir = tempfile::tempdir().unwrap();
        record_controller_exit_reason(dir.path(), "controller crashed").unwrap();

        let archive = archive_controller_exit_reason(dir.path())
            .unwrap()
            .expect("exit marker should be archived");
        assert!(!controller_exit_path(dir.path()).exists());
        assert_eq!(
            serde_json::from_str::<Value>(&std::fs::read_to_string(archive).unwrap()).unwrap()
                ["reason"],
            "controller crashed"
        );
    }

    #[test]
    fn controller_exit_marker_from_previous_epoch_is_archived() {
        let dir = tempfile::tempdir().unwrap();
        let marker = controller_exit_path(dir.path());
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, r#"{"reason":"old controller crashed"}"#).unwrap();

        let current_epoch = prepare_controller_spawn(dir.path()).unwrap();

        assert!(!marker.exists());
        assert!(
            controller_exit_reason_for_attempt(dir.path(), &current_epoch)
                .unwrap()
                .is_none()
        );
        let archives = std::fs::read_dir(marker.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("controller-exit-")
            })
            .collect::<Vec<_>>();
        assert_eq!(archives.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&std::fs::read_to_string(archives[0].path()).unwrap())
                .unwrap()["reason"],
            "old controller crashed"
        );
    }

    #[test]
    fn current_controller_exit_marker_is_reported_for_matching_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let current_epoch = prepare_controller_spawn(dir.path()).unwrap();
        record_controller_exit_reason(dir.path(), "current controller crashed").unwrap();

        assert_eq!(
            controller_exit_reason_for_attempt(dir.path(), &current_epoch)
                .unwrap()
                .as_deref(),
            Some("current controller crashed")
        );
        let payload: Value = serde_json::from_str(
            &std::fs::read_to_string(controller_exit_path(dir.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["controller_epoch"], current_epoch);
    }

    #[test]
    fn interrupt_env_block_separates_and_shadows_inherited_values() {
        assert_eq!(interrupt_env_block(&[]), (String::new(), String::new()));

        let interrupt = vec![
            (
                "EXOMONAD_E2E_INTERRUPT_AT",
                "adoption_before_response".to_string(),
            ),
            (
                "EXOMONAD_E2E_INTERRUPT_SCOPE",
                "blocked-resume-abc".to_string(),
            ),
            ("EXOMONAD_E2E_INTERRUPT_DIR", "/tmp/interrupt".to_string()),
            ("EXOMONAD_E2E_INTERRUPT_ACTION", "pause".to_string()),
        ];
        let (guard, env) = interrupt_env_block(&interrupt);
        assert_eq!(
            guard,
            "env -u EXOMONAD_E2E_INTERRUPT_AT -u EXOMONAD_E2E_INTERRUPT_SCOPE \
             -u EXOMONAD_E2E_INTERRUPT_DIR -u EXOMONAD_E2E_INTERRUPT_ACTION "
        );
        assert!(
            env.starts_with(' '),
            "assignment block must not merge into its predecessor"
        );
        let tokens: Vec<&str> = env.split_whitespace().collect();
        assert_eq!(
            tokens,
            vec![
                "EXOMONAD_E2E_INTERRUPT_AT=adoption_before_response",
                "EXOMONAD_E2E_INTERRUPT_SCOPE=blocked-resume-abc",
                "EXOMONAD_E2E_INTERRUPT_DIR=/tmp/interrupt",
                "EXOMONAD_E2E_INTERRUPT_ACTION=pause",
            ]
        );
    }

    #[test]
    fn server_command_preserves_session_and_agent_routing() {
        let config = Config {
            root_agent_type: AgentType::Claude,
            spawn_agent_type: AgentType::OpenCode,
            reviewer: exomonad::config::ReviewerConfig {
                agent_type: AgentType::Codex,
                ..Default::default()
            },
            ..Default::default()
        };

        let command = server_command("workspace", &config, false).unwrap();
        assert!(command.contains("EXOMONAD_TMUX_SESSION=workspace"));
        assert!(command.contains("EXOMONAD_ROOT_AGENT_TYPE=claude"));
        assert!(command.contains("EXOMONAD_ROOT_AGENT_TYPE_SOURCE=default"));
        assert!(command.contains("EXOMONAD_SPAWN_AGENT_TYPE=opencode"));
        assert!(command.contains("EXOMONAD_SPAWN_AGENT_TYPE_SOURCE=default"));
        assert!(command.contains("EXOMONAD_REVIEWER_AGENT_TYPE=codex"));
        assert!(command.ends_with("/exomonad serve"));
    }

    #[test]
    fn forgejo_env_vars_include_forgejo_and_gh_auth() {
        let vars = forgejo_env_vars("http://localhost:3000", "token-123", Some("reviewer-456"));

        assert!(vars.contains(&("FORGEJO_HOST", "localhost:3000".to_string())));
        assert!(vars.contains(&("GH_HOST", "localhost:3000".to_string())));
        assert!(vars.contains(&("FORGEJO_TOKEN", "token-123".to_string())));
        assert!(vars.contains(&("GH_TOKEN", "token-123".to_string())));
        assert!(vars.contains(&("FORGEJO_REVIEWER_TOKEN", "reviewer-456".to_string())));
        assert!(vars.contains(&("FORGEJO_URL", "http://localhost:3000".to_string())));
    }

    #[test]
    fn forgejo_env_vars_ignore_empty_tokens() {
        assert!(forgejo_env_vars("http://localhost:3000", "  ", None).is_empty());
    }

    #[test]
    fn refresh_agent_session_timestamps_skips_root_and_updates_agents() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join(".exo/agents");
        let root = agents.join("root");
        let leaf = agents.join("issue-1-leaf-codex");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(root.join("spawned_at"), "1").unwrap();
        std::fs::write(leaf.join("spawned_at"), "1").unwrap();

        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let updated = refresh_agent_session_timestamps(dir.path()).unwrap();
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        assert_eq!(updated, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("spawned_at")).unwrap(),
            "1"
        );
        let leaf_spawned_at = std::fs::read_to_string(leaf.join("spawned_at"))
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((before..=after).contains(&leaf_spawned_at));
    }

    #[test]
    fn ensure_gitignore_writes_runtime_scaffold_paths_on_fresh_repo() {
        let dir = tempfile::tempdir().unwrap();

        ensure_gitignore(dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join(".gitignore")).unwrap();

        for expected in [
            ".exo/*",
            "!.exo/config.toml",
            "!.exo/roles/",
            "!.exo/lib/",
            "!.exo/rules/",
            ".codex/",
            ".claude/settings.local.json",
            ".opencode/",
            "opencode.json",
            ".chainlink/issues.db",
        ] {
            assert!(
                content.lines().any(|line| line.trim() == expected),
                "missing gitignore entry: {expected}"
            );
        }
    }

    #[test]
    fn ensure_gitignore_only_appends_missing_runtime_scaffold_paths() {
        let dir = tempfile::tempdir().unwrap();
        let gitignore = dir.path().join(".gitignore");
        std::fs::write(&gitignore, "target/\n.exo/*\n.codex/\n").unwrap();

        ensure_gitignore(dir.path()).unwrap();
        let once = std::fs::read_to_string(&gitignore).unwrap();
        ensure_gitignore(dir.path()).unwrap();
        let twice = std::fs::read_to_string(&gitignore).unwrap();

        assert_eq!(once, twice);
        assert_eq!(
            once.lines().filter(|line| line.trim() == ".exo/*").count(),
            1
        );
        assert_eq!(
            once.lines().filter(|line| line.trim() == ".codex/").count(),
            1
        );
        assert!(once.lines().any(|line| line.trim() == ".opencode/"));
        assert!(once.lines().any(|line| line.trim() == "opencode.json"));
    }

    // ── validate_claude_model tests ───────────────────────────────────────
    // Aliases sourced from `claude --help`: 'sonnet' or 'opus'
    // Full IDs accepted via "claude-" prefix.

    #[test]
    fn test_validate_claude_model_aliases() {
        assert!(validate_claude_model("sonnet").is_ok());
        assert!(validate_claude_model("opus").is_ok());
    }

    #[test]
    fn test_validate_claude_model_full_ids() {
        assert!(validate_claude_model("claude-haiku-5-5").is_ok());
        assert!(validate_claude_model("claude-haiku-4-5-20251001").is_ok());
        assert!(validate_claude_model("claude-sonnet-4-6").is_ok());
        assert!(validate_claude_model("claude-opus-4-7").is_ok());
    }

    #[test]
    fn test_validate_claude_model_rejects_invalid() {
        assert!(validate_claude_model("gpt-4o").is_err());
        assert!(validate_claude_model("anthropic/claude-haiku").is_err());
        assert!(validate_claude_model("").is_err());
        assert!(validate_claude_model("haiku").is_err());
        assert!(validate_claude_model("haiku-model").is_err());
    }

    #[test]
    fn test_validate_codex_model_rejects_non_codex_prefixes() {
        assert!(validate_codex_model_name("gpt-5.2-codex").is_ok());
        assert!(validate_codex_model_name("opencode-go/deepseek-v4-flash").is_err());
        assert!(validate_codex_model_name("claude-sonnet-4-6").is_err());
    }

    #[tokio::test]
    async fn reviewer_validation_rejects_cross_harness_model() {
        let error = validate_harness_model(
            AgentType::Codex,
            Some("opencode-go/deepseek-v4-pro"),
            Some("high"),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("Codex model"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewer_opencode_model_in_the_version_table_with_recorded_effort_passes() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            Some("high"),
        )
        .await
        .expect("a reviewer model in the committed table with a recorded effort passes");
        assert!(
            !marker.exists(),
            "reviewer validation must use the committed table, not a catalog call"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewer_opencode_unknown_model_names_the_model_and_table_file() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/reviewer-not-a-model",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("Unknown OpenCode model `opencode-go/reviewer-not-a-model`"));
        assert!(error.contains("rust/exomonad/data/opencode/v2.0.22.json"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewer_opencode_unrecorded_effort_names_the_model_and_table_file() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            // `opencode-go/beam-free` records `efforts: null`.
            "opencode-go/beam-free",
            Some("high"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("does not record effort variants"));
        assert!(error.contains("opencode-go/beam-free"));
        assert!(error.contains("rust/exomonad/data/opencode/v2.0.22.json"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewer_opencode_unsupported_effort_lists_the_recorded_variants() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            Some("minimal"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("Unsupported OpenCode effort `minimal`"));
        assert!(error.contains("low, high, max"));
        assert!(error.contains("rust/exomonad/data/opencode/v2.0.22.json"));
    }

    #[test]
    fn reviewer_codex_model_without_the_gpt_prefix_is_refused() {
        let error = validate_codex_model_name("claude-sonnet-4-6")
            .unwrap_err()
            .to_string();

        assert!(error.contains("Unknown Codex model `claude-sonnet-4-6`"));
        assert!(error.contains("gpt-"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changing_the_reviewer_harness_changes_which_validator_runs() {
        let mut config = Config::default();
        config.reviewer.agent_type = AgentType::Codex;
        config.reviewer.model = Some("opencode-go/deepseek-v4.1-flash".to_string());

        let codex_targets =
            init_model_validation_targets(&config, "medium", "high").expect("targets");
        let reviewer = codex_targets
            .iter()
            .find(|target| target.role == "reviewer")
            .expect("reviewer is validated");
        assert_eq!(reviewer.agent_type, AgentType::Codex);
        let codex_error = validate_harness_model_with(
            reviewer.agent_type,
            reviewer.model.as_deref(),
            Some(&reviewer.effort),
            Path::new("unused"),
            Duration::from_millis(10),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            codex_error.contains("Codex model"),
            "a Codex reviewer route uses the Codex validator: {codex_error}"
        );

        config.reviewer.agent_type = AgentType::OpenCode;
        let opencode_targets =
            init_model_validation_targets(&config, "medium", "high").expect("targets");
        let reviewer = opencode_targets
            .iter()
            .find(|target| target.role == "reviewer")
            .expect("reviewer is validated");
        assert_eq!(reviewer.agent_type, AgentType::OpenCode);
        assert_eq!(reviewer.effort, "high");

        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );
        validate_harness_model_with(
            reviewer.agent_type,
            reviewer.model.as_deref(),
            Some(&reviewer.effort),
            &binary,
            Duration::from_secs(2),
        )
        .await
        .expect("the same model is valid once the reviewer route switches to OpenCode");
    }

    #[test]
    fn test_opencode_tl_model_requires_opencode_root_harness() {
        let error = validate_opencode_model_owner(
            AgentType::Claude,
            Some("opencode-go/deepseek-v4-flash"),
            "[opencode].tl_model",
            "root_agent_type",
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("[opencode].tl_model"));
        assert!(error.contains("root_agent_type is `claude`"));
    }

    #[test]
    fn test_opencode_worker_model_requires_opencode_worker_harness() {
        let error = validate_opencode_model_owner(
            AgentType::Codex,
            Some("opencode-go/deepseek-v4-flash"),
            "[opencode].worker_model",
            "spawn_agent_type",
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("[opencode].worker_model"));
        assert!(error.contains("spawn_agent_type is `codex`"));
    }

    #[test]
    fn test_opencode_model_owner_allows_matching_harness() {
        assert!(validate_opencode_model_owner(
            AgentType::OpenCode,
            Some("opencode-go/deepseek-v4-flash"),
            "[opencode].worker_model",
            "spawn_agent_type",
        )
        .is_ok());
    }

    #[test]
    fn init_validates_exactly_the_head_role_harness_pairs() {
        let mut config = Config::default();
        config.spawn_agent_type = AgentType::Codex;
        config.root_agent_type = AgentType::OpenCode;
        config.reviewer.agent_type = AgentType::Claude;
        config.reviewer.model = Some("claude-sonnet-4".to_string());

        // Codex worker and OpenCode TL never reach a catalog validator; only
        // the reviewer does, exactly as at HEAD.
        let default_targets =
            init_model_validation_targets(&config, "medium", "high").expect("targets");
        assert_eq!(
            default_targets
                .iter()
                .map(|target| (target.role, target.agent_type))
                .collect::<Vec<_>>(),
            vec![("reviewer", AgentType::Claude)]
        );

        // An OpenCode worker route is added; the reviewer is still present.
        config.spawn_agent_type = AgentType::OpenCode;
        config.opencode.worker_model = Some("opencode-go/deepseek-v4-flash".to_string());
        let opencode_targets =
            init_model_validation_targets(&config, "max", "high").expect("targets");
        assert_eq!(
            opencode_targets
                .iter()
                .map(|target| (target.role, target.agent_type))
                .collect::<Vec<_>>(),
            vec![
                ("worker", AgentType::OpenCode),
                ("reviewer", AgentType::Claude)
            ]
        );
        assert_eq!(
            opencode_targets[0].model.as_deref(),
            Some("opencode-go/deepseek-v4-flash")
        );
        assert_eq!(opencode_targets[0].effort, "max");
    }

    #[test]
    fn init_does_not_catalog_validate_the_legacy_tl_route() {
        let mut config = Config::default();
        config.root_agent_type = AgentType::OpenCode;
        config.model = Some("opencode-go/not-in-any-committed-table".to_string());
        config.model_source = RouteValueSource::ProjectConfig;
        config.opencode.tl_model = Some("opencode-go/also-not-in-the-table".to_string());
        config.opencode_tl_model_source = RouteValueSource::ProjectConfig;
        config.spawn_agent_type = AgentType::OpenCode;
        config.opencode.worker_model = Some("opencode-go/deepseek-v4.1-flash".to_string());
        config.opencode_worker_model_source = RouteValueSource::ProjectConfig;
        config.reviewer.agent_type = AgentType::OpenCode;
        config.reviewer.model = Some("opencode-go/glm-5.3-flash".to_string());
        config.reviewer_model_source = RouteValueSource::ProjectConfig;

        let tl_route = config
            .resolve_role_route(
                "tl",
                None,
                &crate::config::RoleRouteOverrides::default(),
                None,
            )
            .expect("the legacy TL route still resolves for logging and identity");
        assert_eq!(tl_route.agent_type, AgentType::OpenCode);
        assert_eq!(
            tl_route.model.as_deref(),
            Some("opencode-go/not-in-any-committed-table")
        );

        let targets = init_model_validation_targets(&config, "medium", "high").expect("targets");
        assert!(
            targets.iter().all(|target| target.role != "tl"),
            "the legacy TL route must never reach the committed-table validator: {targets:?}"
        );
        assert!(targets
            .iter()
            .any(|target| target.role == "worker" && target.agent_type == AgentType::OpenCode));
        assert!(targets
            .iter()
            .any(|target| target.role == "reviewer" && target.agent_type == AgentType::OpenCode));
    }

    fn policy_document(worker_allow: &[&str], reviewer_allow: &[&str]) -> String {
        let list = |entries: &[&str]| {
            entries
                .iter()
                .map(|entry| format!("\"{entry}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let ranks = |entries: &[&str]| {
            entries
                .iter()
                .map(|entry| format!("\"{entry}\" = 1"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "[roles.tl]\nallow = [\"codex/gpt-5.6-luna\"]\ncost_rank = {{ \"codex/gpt-5.6-luna\" = 1 }}\ntoken_budget = 120000\nescalate_after_attempts = 1\n\n\
             [roles.worker]\nallow = [{}]\ncost_rank = {{ {} }}\ntoken_budget = 120000\nescalate_after_attempts = 1\n\n\
             [roles.reviewer]\nallow = [{}]\ncost_rank = {{ {} }}\ntoken_budget = 60000\nescalate_after_attempts = 1\n",
            list(worker_allow),
            ranks(worker_allow),
            list(reviewer_allow),
            ranks(reviewer_allow),
        )
    }

    fn write_init_config(dir: &Path, body: &str) -> Config {
        std::fs::create_dir_all(dir.join(".exo")).unwrap();
        std::fs::write(dir.join(".exo/config.toml"), body).unwrap();
        Config::discover_from(dir, &|_| None).unwrap()
    }

    fn write_policy(dir: &Path, worker_allow: &[&str], reviewer_allow: &[&str]) {
        std::fs::create_dir_all(dir.join(".exo")).unwrap();
        std::fs::write(
            dir.join(".exo/harness_policy.toml"),
            policy_document(worker_allow, reviewer_allow),
        )
        .unwrap();
    }

    const BEAST_CONFIG: &str = "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n";
    const BEAST_WORKER_ALLOW: &[&str] = &["opencode/opencode-go/deepseek-v4.1-flash"];
    const BEAST_REVIEWER_ALLOW: &[&str] = &["opencode/opencode-go/glm-5.3-flash"];

    #[test]
    fn init_harness_policy_accepts_the_beast_shaped_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(dir.path(), BEAST_CONFIG);
        write_policy(dir.path(), BEAST_WORKER_ALLOW, BEAST_REVIEWER_ALLOW);

        validate_configured_harness_policy(dir.path(), &config)
            .expect("the beast-shaped config route and allow lists agree");
    }

    #[test]
    fn init_harness_policy_does_not_check_the_tl_route() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "root_agent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\ntl_effort_level = \"high\"\nspawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
        );
        // `policy_document` allows a Codex route for roles.tl. The legacy
        // config TL route is OpenCode, so a TL check here would fail init even
        // though the controller resolves its own roles.tl route at startup.
        write_policy(dir.path(), BEAST_WORKER_ALLOW, BEAST_REVIEWER_ALLOW);

        validate_configured_harness_policy(dir.path(), &config)
            .expect("init checks worker and reviewer routes, not the legacy TL route");
    }

    #[test]
    fn init_harness_policy_rejects_worker_harness_not_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "spawn_agent_type = \"codex\"\nworker_model = \"gpt-5.6-luna\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
        );
        write_policy(dir.path(), BEAST_WORKER_ALLOW, BEAST_REVIEWER_ALLOW);

        let error = format!(
            "{:#}",
            validate_configured_harness_policy(dir.path(), &config).unwrap_err()
        );

        for expected in [
            "worker",
            "codex",
            "spawn_agent_type",
            ".exo/config.toml",
            "roles.worker.allow",
            ".exo/harness_policy.toml",
        ] {
            assert!(error.contains(expected), "missing {expected:?} in {error}");
        }
    }

    #[test]
    fn init_harness_policy_rejects_reviewer_harness_not_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"codex\"\nmodel = \"gpt-5.6-luna\"\n",
        );
        write_policy(dir.path(), BEAST_WORKER_ALLOW, &["claude/sonnet"]);

        let error = format!(
            "{:#}",
            validate_configured_harness_policy(dir.path(), &config).unwrap_err()
        );

        for expected in [
            "reviewer",
            "codex",
            "[reviewer].agent_type",
            ".exo/config.toml",
            "roles.reviewer.allow",
            ".exo/harness_policy.toml",
        ] {
            assert!(error.contains(expected), "missing {expected:?} in {error}");
        }
    }

    #[test]
    fn init_harness_policy_rejects_a_model_outside_model_qualified_entries() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/other-model\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
        );
        write_policy(dir.path(), BEAST_WORKER_ALLOW, BEAST_REVIEWER_ALLOW);

        let error = format!(
            "{:#}",
            validate_configured_harness_policy(dir.path(), &config).unwrap_err()
        );

        for expected in [
            "worker",
            "worker_model",
            "opencode-go/other-model",
            "opencode-go/deepseek-v4.1-flash",
            "model-qualified",
            "roles.worker.allow",
        ] {
            assert!(error.contains(expected), "missing {expected:?} in {error}");
        }
    }

    #[test]
    fn init_harness_policy_bare_harness_entry_allows_any_model() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "spawn_agent_type = \"opencode\"\nworker_model = \"any/model/at/all\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
        );
        write_policy(dir.path(), &["opencode"], BEAST_REVIEWER_ALLOW);

        validate_configured_harness_policy(dir.path(), &config)
            .expect("a bare harness entry authorizes any model of that harness");
    }

    #[test]
    fn init_harness_policy_checks_codex_and_opencode_in_both_directions() {
        let cases = [
            (
                "spawn_agent_type = \"codex\"\nworker_model = \"gpt-5.6-luna\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
                vec!["codex/gpt-5.6-luna"],
                true,
            ),
            (
                "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
                vec!["opencode/opencode-go/deepseek-v4.1-flash"],
                true,
            ),
            (
                "spawn_agent_type = \"codex\"\nworker_model = \"gpt-5.6-luna\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
                vec!["opencode/opencode-go/deepseek-v4.1-flash"],
                false,
            ),
            (
                "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
                vec!["codex/gpt-5.6-luna"],
                false,
            ),
        ];
        for (body, worker_allow, accepted) in cases {
            let dir = tempfile::tempdir().unwrap();
            let config = write_init_config(dir.path(), body);
            write_policy(dir.path(), &worker_allow, BEAST_REVIEWER_ALLOW);
            assert_eq!(
                validate_configured_harness_policy(dir.path(), &config).is_ok(),
                accepted,
                "worker direction for allow {worker_allow:?} disagreed"
            );
        }

        let reviewer_cases = [
            (
                "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"codex\"\nmodel = \"gpt-5.6-luna\"\n",
                vec!["codex/gpt-5.6-luna"],
                true,
            ),
            (
                "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
                vec!["opencode/opencode-go/glm-5.3-flash"],
                true,
            ),
            (
                "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"codex\"\nmodel = \"gpt-5.6-luna\"\n",
                vec!["opencode/opencode-go/glm-5.3-flash"],
                false,
            ),
            (
                "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
                vec!["codex/gpt-5.6-luna"],
                false,
            ),
        ];
        for (body, reviewer_allow, accepted) in reviewer_cases {
            let dir = tempfile::tempdir().unwrap();
            let config = write_init_config(dir.path(), body);
            write_policy(dir.path(), BEAST_WORKER_ALLOW, &reviewer_allow);
            assert_eq!(
                validate_configured_harness_policy(dir.path(), &config).is_ok(),
                accepted,
                "reviewer direction for allow {reviewer_allow:?} disagreed"
            );
        }
    }

    #[test]
    fn init_harness_policy_uses_the_python_case_and_whitespace_grammar() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "spawn_agent_type = \"opencode\"\nworker_model = \"opencode-go/deepseek-v4.1-flash/extra\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
        );
        write_policy(
            dir.path(),
            &[" OpenCode / opencode-go/deepseek-v4.1-flash/extra "],
            BEAST_REVIEWER_ALLOW,
        );

        validate_configured_harness_policy(dir.path(), &config)
            .expect("harness case and surrounding whitespace follow the Python grammar");
    }

    #[test]
    fn init_harness_policy_missing_file_is_not_a_new_error() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(dir.path(), BEAST_CONFIG);

        validate_configured_harness_policy(dir.path(), &config)
            .expect("a missing policy is left to the controller's existing startup error");

        assert!(!dir.path().join(".exo/harness_policy.toml").exists());
    }

    #[test]
    fn init_harness_policy_malformed_file_uses_the_one_parser() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(dir.path(), BEAST_CONFIG);
        std::fs::create_dir_all(dir.path().join(".exo")).unwrap();
        std::fs::write(dir.path().join(".exo/harness_policy.toml"), "not = [valid").unwrap();

        let error = format!(
            "{:#}",
            validate_configured_harness_policy(dir.path(), &config).unwrap_err()
        );

        assert!(error.contains(".exo/harness_policy.toml"), "{error}");
        assert!(error.contains("harness policy"), "{error}");
    }

    #[test]
    fn init_harness_policy_failure_writes_no_controller_lifecycle_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_init_config(
            dir.path(),
            "spawn_agent_type = \"codex\"\nworker_model = \"gpt-5.6-luna\"\n\n[reviewer]\nagent_type = \"opencode\"\nmodel = \"opencode-go/glm-5.3-flash\"\n",
        );
        write_policy(dir.path(), BEAST_WORKER_ALLOW, BEAST_REVIEWER_ALLOW);

        let lifecycle_paths = [
            ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH,
            ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH,
            CONTROLLER_STARTUP_INTENT_RELATIVE_PATH,
            ".exo/tl-loop/root.controller-epoch",
            ".exo/tl-loop/root/controller-target.json",
        ];
        for relative in lifecycle_paths {
            assert!(
                !dir.path().join(relative).exists(),
                "{relative} existed before the rejected validation"
            );
        }

        validate_configured_harness_policy(dir.path(), &config)
            .expect_err("the disagreement must fail init");

        for relative in lifecycle_paths {
            assert!(
                !dir.path().join(relative).exists(),
                "the rejected validation wrote controller lifecycle state at {relative}"
            );
        }
    }

    #[test]
    fn init_harness_policy_has_one_call_site_before_the_controller() {
        let source = include_str!("init.rs");
        let tests_module = source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("init.rs keeps its tests in one module");
        let production = &source[..tests_module];

        assert_eq!(
            production
                .matches("fn validate_configured_harness_policy(")
                .count(),
            1
        );
        assert_eq!(
            production
                .matches("validate_configured_harness_policy(")
                .count(),
            2,
            "the configured harness-policy check must have exactly one call site"
        );
        let call = production
            .find("validate_configured_harness_policy(&cwd, &config)?")
            .expect("init calls the configured harness-policy check");
        let model_validation = production
            .find("for target in init_model_validation_targets")
            .expect("init validates the resolved role targets");
        let record_mode = production
            .find("record_session_mode(&cwd, mode)?")
            .expect("init records the session mode");
        assert!(call < model_validation);
        assert!(call < record_mode);
    }

    #[cfg(unix)]
    fn write_opencode_shim(directory: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        // Write and close a staging file, make it executable, then atomically
        // rename it into place. No retry belongs in production code.
        let path = directory.join("opencode");
        let staging = directory.join(format!(".opencode-staging-{}", std::process::id()));
        std::fs::write(&staging, script).unwrap();
        let mut permissions = std::fs::metadata(&staging).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&staging, permissions).unwrap();
        std::fs::rename(&staging, &path).unwrap();
        path
    }

    /// Serializes the tests that write and exec a fake `opencode` binary.
    ///
    /// `execve` reports ETXTBSY when a concurrently forked child of this test
    /// process inherited the write descriptor of the file being executed. The
    /// descriptor closes quickly; the test helper retries, production never
    /// does. The lock also keeps these fixture writers from racing each other.
    #[cfg(unix)]
    static OPENCODE_FIXTURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[cfg(unix)]
    async fn lock_opencode_fixture() -> tokio::sync::MutexGuard<'static, ()> {
        OPENCODE_FIXTURE_LOCK.lock().await
    }

    #[cfg(unix)]
    fn is_text_file_busy(error: &anyhow::Error) -> bool {
        let message = format!("{error:#}");
        message.contains("Text file busy") || message.contains("os error 26")
    }

    #[cfg(unix)]
    async fn validate_fixture(
        binary: &Path,
        probe_timeout: Duration,
        model: &str,
        effort: Option<&str>,
    ) -> anyhow::Result<()> {
        for attempt in 0..20 {
            let result = validate_opencode_model_with(binary, probe_timeout, model, effort).await;
            if attempt == 19 || !result.as_ref().err().is_some_and(is_text_file_busy) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        unreachable!("the bounded retry loop always returns")
    }

    /// A fake `opencode` that answers only `--version`.
    ///
    /// Every other invocation writes `marker` and exits non-zero, so a test can
    /// prove init never asked the CLI for a catalog. When `empty_models` is
    /// set, `models` prints nothing and exits zero: the old probe would have
    /// seen an empty catalog instead of the table.
    #[cfg(unix)]
    fn opencode_version_only_shim(
        marker: &Path,
        version_output: &str,
        empty_models: bool,
    ) -> String {
        let models = if empty_models {
            format!("  models) : > '{}' ; exit 0 ;;\n", marker.display())
        } else {
            format!("  models) : > '{}' ; exit 1 ;;\n", marker.display())
        };
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) printf '%s\\n' '{version_output}' ;;\n{models}  *) : > '{}' ; exit 64 ;;\nesac\n",
            marker.display()
        )
    }

    #[cfg(unix)]
    async fn assert_known_models_validate_fifty_times(binary: &Path, marker: &Path) {
        let cases = [
            ("opencode-go/deepseek-v4.1-flash", None),
            ("opencode-go/deepseek-v4.1-flash", Some("high")),
            ("opencode-go/glm-5.3-flash", None),
            ("opencode-go/glm-5.3-flash", Some("high")),
        ];
        for run in 0..50 {
            for (model, effort) in cases {
                validate_fixture(binary, Duration::from_secs(2), model, effort)
                    .await
                    .unwrap_or_else(|error| {
                        panic!(
                            "run {run} rejected known model `{model}` effort {effort:?}: {error:#}"
                        )
                    });
            }
        }
        assert!(
            !marker.exists(),
            "init invoked `opencode` for something other than `--version`"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_table_validates_known_models_deterministically_fifty_times() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );
        assert_known_models_validate_fifty_times(&binary, &marker).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_v232_table_validates_the_policy_routes() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.3.2", false),
        );
        let cases = [
            ("opencode-go/deepseek-v4.1-flash", Some("low")),
            ("opencode-go/deepseek-v4.1-flash", Some("high")),
            ("opencode-go/deepseek-v4.1-flash", Some("max")),
            ("opencode-go/glm-5.3-flash", None),
            ("opencode-go/glm-5.3-flash", Some("high")),
            ("opencode-go/deepseek-v4-pro", None),
            ("opencode-go/deepseek-v4-pro", Some("high")),
            ("opencode-go/deepseek-v4-pro", Some("max")),
        ];
        for (model, effort) in cases {
            validate_fixture(&binary, Duration::from_secs(2), model, effort)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "v2.3.2 rejected the policy route `{model}` effort {effort:?}: {error:#}"
                    )
                });
        }
        assert!(
            !marker.exists(),
            "init invoked `opencode` for something other than `--version`"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_v232_unknown_model_names_the_v232_table_file() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.3.2", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/gone-in-v232",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("Unknown OpenCode model `opencode-go/gone-in-v232`"));
        assert!(error.contains("v2.3.2"));
        assert!(error.contains("rust/exomonad/data/opencode/v2.3.2.json"));
        assert!(!marker.exists());
    }

    #[test]
    fn opencode_v232_companion_uses_the_mini_interactive_form() {
        let command = opencode_companion_command(
            "v2.3.2",
            "EXOMONAD_AGENT_ID=companion EXOMONAD_ROLE=worker ",
            Some("opencode-go/deepseek-v4.1-flash"),
            "high",
            "worker",
        )
        .expect("v2.3.2 has a known interactive companion form");

        assert_eq!(
            command,
            "EXOMONAD_AGENT_ID=companion EXOMONAD_ROLE=worker opencode mini --standalone \
             --model 'opencode-go/deepseek-v4.1-flash#high' --agent exomonad-worker"
        );
    }

    #[test]
    fn opencode_v232_companion_owns_its_plugin_lifecycle() {
        let command = opencode_companion_command("v2.3.2", "", None, "high", "worker")
            .expect("v2.3.2 has a known interactive companion form");

        assert!(
            command.contains("opencode mini --standalone"),
            "the managed background service keeps the plugin alive after `/exit`, so the \
             companion must run its own server: {command}"
        );
    }

    #[test]
    fn opencode_v2022_companion_keeps_the_top_level_flags() {
        let command = opencode_companion_command(
            "v2.0.22",
            "EXOMONAD_AGENT_ID=companion EXOMONAD_ROLE=worker ",
            Some("opencode-go/deepseek-v4.1-flash"),
            "high",
            "worker",
        )
        .expect("v2.0.22 has a known interactive companion form");

        assert_eq!(
            command,
            "EXOMONAD_AGENT_ID=companion EXOMONAD_ROLE=worker opencode \
             --model 'opencode-go/deepseek-v4.1-flash#high' --agent exomonad-worker"
        );
    }

    #[test]
    fn opencode_v232_companion_without_a_model_still_selects_its_agent() {
        let command =
            opencode_companion_command("v2.3.2", "", None, "high", "worker").expect("known form");

        assert_eq!(
            command,
            "opencode mini --standalone --agent exomonad-worker"
        );
    }

    #[test]
    fn opencode_companion_unknown_version_fails_closed() {
        let error = opencode_companion_command("v9.9.9", "", None, "high", "worker")
            .unwrap_err()
            .to_string();

        assert!(error.contains("OpenCode harness version `v9.9.9`"));
        assert!(error.contains("no known interactive companion launch form"));
        assert!(error.contains("v2.0.22"));
        assert!(error.contains("v2.3.2"));
        assert!(error.contains("init will not guess"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_v232_route_reaches_the_same_table_validator_as_the_dispatcher() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.3.2", false),
        );

        let direct = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/not-a-model",
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        let dispatched = validate_harness_model_with(
            AgentType::OpenCode,
            Some("opencode-go/not-a-model"),
            None,
            &binary,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err()
        .to_string();

        assert_eq!(direct, dispatched);
        assert!(dispatched.contains("v2.3.2"));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_table_does_not_depend_on_models_output() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", true),
        );
        assert_known_models_validate_fifty_times(&binary, &marker).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_unknown_model_names_model_version_and_table_file() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/not-a-model",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("Unknown OpenCode model `opencode-go/not-a-model`"));
        assert!(error.contains("v2.0.22"));
        assert!(error.contains("rust/exomonad/data/opencode/v2.0.22.json"));
        assert!(
            !marker.exists(),
            "an unknown model must not trigger a catalog call"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_unknown_harness_version_names_the_known_versions() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v9.9.9", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("`v9.9.9`"));
        assert!(error.contains("Known versions: v2.0.22"));
        assert!(error.contains("EMBEDDED_OPENCODE_TABLES"));
        assert!(error.contains("rust/exomonad/data/opencode/v9.9.9.json"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_unparseable_version_output_is_a_distinct_error() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode unknown-build", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("no recognisable OpenCode version"));
        assert!(error.contains("--version"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_missing_binary_names_the_failed_command() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("no-such-opencode");

        let error = validate_fixture(
            &missing,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("failed to execute"));
        assert!(error.contains("--version"));
        assert!(error.contains("installed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_version_timeout_is_a_distinct_bounded_error() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let binary = write_opencode_shim(
            directory.path(),
            "#!/bin/sh\ncase \"$1\" in\n  --version) sleep 5 ;;\n  *) exit 64 ;;\nesac\n",
        );

        let error = validate_fixture(
            &binary,
            Duration::from_millis(50),
            "opencode-go/deepseek-v4.1-flash",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("timed out"));
        assert!(error.contains("--version"));
        // The message names the bound that fired, not just the command.
        assert!(error.contains("0.1s"), "unexpected error: {error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_non_utf8_version_output_is_a_distinct_error() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let binary = write_opencode_shim(
            directory.path(),
            "#!/bin/sh\ncase \"$1\" in\n  --version) printf '\\377\\376\\n' ;;\n  *) exit 64 ;;\nesac\n",
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("non-UTF8"));
        assert!(error.contains("--version"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_version_nonzero_exit_is_a_distinct_error() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let binary = write_opencode_shim(
            directory.path(),
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'version refused' >&2; exit 3 ;;\n  *) exit 64 ;;\nesac\n",
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            None,
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("--version` exited"));
        assert!(error.contains("version refused"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_unsupported_effort_lists_the_supported_ones() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/deepseek-v4.1-flash",
            Some("minimal"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("Unsupported OpenCode effort `minimal`"));
        assert!(error.contains("low, high, max"));
        assert!(error.contains("rust/exomonad/data/opencode/v2.0.22.json"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_model_with_no_effort_variants_refuses_the_effort() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/kimi-k2.7-code",
            Some("high"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("records no effort variants"));
        assert!(error.contains("opencode-go/kimi-k2.7-code"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_unrecorded_efforts_refuse_the_effort() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let error = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/beam-free",
            Some("high"),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(error.contains("does not record effort variants"));
        assert!(error.contains("models[\"opencode-go/beam-free\"].efforts"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_supported_effort_passes_without_a_warning() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/glm-5.3-flash",
            Some("high"),
        )
        .await
        .expect("a recorded effort passes");
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_route_reaches_the_same_table_validator_as_the_dispatcher() {
        let _fixture = lock_opencode_fixture().await;
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("catalog-called");
        let binary = write_opencode_shim(
            directory.path(),
            &opencode_version_only_shim(&marker, "opencode v2.0.22", false),
        );

        let direct = validate_fixture(
            &binary,
            Duration::from_secs(2),
            "opencode-go/not-a-model",
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        let dispatched = validate_harness_model_with(
            AgentType::OpenCode,
            Some("opencode-go/not-a-model"),
            None,
            &binary,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err()
        .to_string();

        assert_eq!(direct, dispatched);
        assert!(!marker.exists());
    }

    #[test]
    fn opencode_table_registry_resolves_the_committed_version() {
        let table = opencode_models::table_for_version("v2.0.22")
            .expect("the registry parses")
            .expect("v2.0.22 is committed");
        assert_eq!(table.version, "v2.0.22");
        assert!(table.model("opencode-go/deepseek-v4.1-flash").is_some());
    }

    #[test]
    fn opencode_table_registry_resolves_v232_and_keeps_v022() {
        for version in ["v2.0.22", "v2.3.2"] {
            let table = opencode_models::table_for_version(version)
                .expect("the registry parses")
                .unwrap_or_else(|| panic!("{version} is committed"));
            assert_eq!(table.version, version);
            assert!(table.model("opencode-go/deepseek-v4.1-flash").is_some());
        }
        let known = opencode_models::known_versions().expect("the registry parses");
        assert!(known.contains(&"v2.0.22"));
        assert!(known.contains(&"v2.3.2"));
    }

    #[test]
    fn opencode_table_registry_rejects_unknown_versions_without_a_fallback() {
        assert!(opencode_models::table_for_version("v9.9.9")
            .expect("the registry parses")
            .is_none());
        assert!(opencode_models::known_versions()
            .expect("the registry parses")
            .contains(&"v2.0.22"));
    }

    #[test]
    fn every_role_route_reaches_the_one_harness_validator() {
        let source = include_str!("init.rs");
        let tests_module = source
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("init.rs keeps its tests in one module");
        let production = &source[..tests_module];

        // The OpenCode table validator is defined once and reached only through
        // the harness dispatcher; every role target uses that dispatcher.
        assert_eq!(
            production.matches("validate_opencode_model_with(").count(),
            2
        );
        assert_eq!(
            production.matches("validate_harness_model_with(").count(),
            2
        );
        assert_eq!(production.matches("validate_harness_model(").count(), 2);
        let init_call = production
            .find("for target in init_model_validation_targets")
            .expect("init validates the resolved role targets");
        assert!(production[init_call..].contains("validate_harness_model("));
        assert!(production.contains("fn validate_opencode_model_owner("));

        // The removed probe identifiers are assembled from fragments so this
        // regression guard does not itself reintroduce the names it bans.
        let removed = [
            ["probe_opencode", "_catalog"].concat(),
            ["parse_opencode_model", "_catalog"].concat(),
            ["parse_plain_opencode_model", "_catalog"].concat(),
            ["OPENCODE_CATALOG", "_TIMEOUT"].concat(),
            ["models --", "verbose"].concat(),
        ];
        for removed in removed {
            assert!(
                !production.contains(&removed),
                "the removed dynamic catalog probe symbol `{removed}` must not remain"
            );
        }
    }

    #[test]
    fn exomonad_mcp_server_uses_resolved_binary_path() {
        let server = exomonad_mcp_server(Path::new("/tmp/bin/exomonad"), "worker", "agent-1");

        assert_eq!(
            server.get("command").and_then(Value::as_str),
            Some("/tmp/bin/exomonad")
        );
        assert_eq!(
            server.get("args"),
            Some(&serde_json::json!([
                "mcp-stdio",
                "--role",
                "worker",
                "--name",
                "agent-1"
            ]))
        );
    }

    #[test]
    fn preflight_failure_precedes_tl_window_creation() {
        let source = include_str!("init.rs");
        let preflight = source
            .find("run_tl_loop_preflight(&cwd")
            .expect("init must run TL preflight");
        let tl_window = preflight
            + source[preflight..]
                .find("\n    launch_tl_recovery(")
                .expect("init must launch the TL controller after preflight");
        assert!(
            preflight < tl_window,
            "preflight must fail before creating tmux windows"
        );
    }

    #[test]
    fn server_wait_precedes_tl_window_creation() {
        let source = include_str!("init.rs");
        let server_wait = source
            .find("wait_for_server_startup(&cwd, ServerProcessProbe::ShellOnly")
            .expect("init must wait for the server before continuing");
        let tl_window = server_wait
            + source[server_wait..]
                .find("\n    launch_tl_recovery(")
                .expect("init must launch the TL controller after server readiness");
        assert!(
            server_wait < tl_window,
            "the TL window must not launch before the server socket is ready"
        );
    }

    /// A stand-in for `exomonad serve`: binds the socket only after `bind_delay`,
    /// then answers `/health` for `serve_for`.
    async fn spawn_stub_server(
        socket_path: PathBuf,
        bind_delay: Duration,
        serve_for: Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tokio::time::sleep(bind_delay).await;
            let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
            let deadline = tokio::time::Instant::now() + serve_for;
            while tokio::time::Instant::now() < deadline {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buffer = [0_u8; 1024];
                    let _ = stream.read(&mut buffer).await;
                    let body = r#"{"wasm_hash":"stub"}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        })
    }

    #[tokio::test]
    async fn a_server_that_binds_late_is_still_awaited() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let server = spawn_stub_server(
            exo_dir.join("server.sock"),
            Duration::from_millis(75),
            Duration::from_secs(2),
        )
        .await;

        wait_for_server_socket_until(
            project.path(),
            Instant::now() + Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await
        .expect("a server that comes up inside the budget must pass the wait");
        server.abort();
    }

    #[tokio::test]
    async fn a_server_that_is_listening_but_not_answering_yet_is_still_awaited() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        // Bound and accepting, but never answers /health: a real server takes
        // seconds to load its WASM plugin, and the budget has to cover that.
        let listener = tokio::net::UnixListener::bind(exo_dir.join("server.sock")).unwrap();
        let accepting = tokio::spawn(async move {
            let _ = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let error = wait_for_server_socket_until(
            project.path(),
            Instant::now() + Duration::from_millis(600),
            Duration::from_millis(600),
        )
        .await
        .expect_err("a server that never answers must fail the wait");

        assert!(
            error.to_string().contains("not answering /health"),
            "the failure must say the server is up but unhealthy: {error}"
        );
        accepting.abort();
    }

    #[tokio::test]
    async fn exited_server_process_fails_the_wait_without_waiting_out_the_budget() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        // A socket bound by a server that has since exited: nothing answers on it.
        let socket_path = exo_dir.join("server.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        drop(listener);
        std::fs::write(exo_dir.join("server.pid"), r#"{"pid":2147483647}"#).unwrap();

        let started = Instant::now();
        let error = wait_for_server_socket_until(
            project.path(),
            Instant::now() + SERVER_STARTUP_TIMEOUT,
            SERVER_STARTUP_TIMEOUT,
        )
        .await
        .expect_err("a dead server must not pass the startup wait");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait must stop on the dead server, not on the budget: {error}"
        );
        assert!(
            error
                .to_string()
                .contains("exited before the server became healthy"),
            "the failure must name the exited process: {error}"
        );
    }

    #[tokio::test]
    async fn unreaped_socket_without_a_pid_record_fails_the_health_wait() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let socket_path = exo_dir.join("server.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        drop(listener);

        let started = Instant::now();
        let error = wait_for_server_socket_until(
            project.path(),
            Instant::now() + SERVER_STARTUP_TIMEOUT,
            SERVER_STARTUP_TIMEOUT,
        )
        .await
        .expect_err("a socket nothing listens on must not pass the startup wait");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait must stop on the dead socket, not on the budget: {error}"
        );
        assert!(
            error.to_string().contains("nothing is listening on it"),
            "the failure must name the dead socket: {error}"
        );
    }

    #[tokio::test]
    async fn a_server_that_has_not_recorded_its_pid_yet_is_still_awaited() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        // An unreadable record proves nothing: the server may not have written
        // a parsable one yet, so the wait must keep polling rather than fail.
        std::fs::write(exo_dir.join("server.pid"), "{\"pid\":").unwrap();

        assert!(ServerStartupWatch::default()
            .failure(project.path())
            .is_none());
    }

    /// The latched pid decides the exit even when the record is gone by the time
    /// the wait looks again.
    ///
    /// `serve` keeps its record on exit, so a dead record on disk is already
    /// decisive and this case does not arise in production. It does arise if a
    /// successor server overwrites the record mid-wait, and it is the case latching
    /// exists for: without the latch the wait would see a record naming a process
    /// that is alive and keep waiting out its budget for a server already gone.
    #[tokio::test]
    async fn a_latched_pid_survives_its_record_being_replaced() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        let mut watch = ServerStartupWatch::default();

        let mut child = std::process::Command::new("true").spawn().unwrap();
        let exited = child.id() as i32;
        std::fs::write(&pid_path, format!(r#"{{"pid":{exited}}}"#)).unwrap();
        watch.observe(project.path());
        // A successor taking over the record leaves no trace of the pid this wait
        // is watching.
        std::fs::remove_file(&pid_path).unwrap();
        let _ = child.wait();

        assert_eq!(
            watch.failure(project.path()),
            Some(ServerStartupFailure::ProcessExited(exited)),
            "the pid latched before the record was replaced must still report the exit"
        );
    }

    #[tokio::test]
    async fn the_wait_stops_when_a_running_server_exits_and_reaps_itself() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");

        // A stub server that records a live pid, binds the socket without ever
        // answering it, then exits and reaps its socket -- the contended
        // TCP bind, reproduced without contending a port. The recorded pid is a
        // real child so its death is observable; the test process's own pid would
        // outlive the wait. The record outlives a few polls so the wait can
        // observe the server alive before it exits, rather than racing a server
        // that came and went inside one poll interval.
        let server = tokio::spawn(async move {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            std::fs::write(&pid_path, format!(r#"{{"pid":{}}}"#, child.id())).unwrap();
            let socket = exo_dir.join("server.sock");
            let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let _ = child.kill();
            let _ = child.wait();
            drop(_listener);
            let _ = std::fs::remove_file(&socket);
            let _ = std::fs::remove_file(&pid_path);
        });

        let started = Instant::now();
        let error = wait_for_server_socket_until(
            project.path(),
            Instant::now() + SERVER_STARTUP_TIMEOUT,
            SERVER_STARTUP_TIMEOUT,
        )
        .await
        .expect_err("a server that exits must not pass the startup wait");

        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the wait must stop when the server exits, not on the budget: {error}"
        );
        assert!(
            error
                .to_string()
                .contains("exited before the server became healthy"),
            "the failure must name the exited server: {error}"
        );
        server.await.unwrap();
    }

    #[test]
    fn stale_pid_record_without_a_socket_is_cleared_before_start() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        std::fs::write(&pid_path, r#"{"pid":2147483647}"#).unwrap();

        prepare_server_socket_for_start(project.path()).unwrap();

        assert!(!pid_path.exists());
    }

    #[test]
    fn stale_server_artifacts_are_removed_when_pid_is_dead() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let socket_path = exo_dir.join("server.sock");
        let pid_path = exo_dir.join("server.pid");
        std::fs::write(&socket_path, "stale socket placeholder").unwrap();
        std::fs::write(&pid_path, r#"{"pid":2147483647}"#).unwrap();

        prepare_server_socket_for_start(project.path()).unwrap();

        assert!(!socket_path.exists());
        assert!(!pid_path.exists());
    }

    #[test]
    fn live_server_artifacts_are_preserved_before_start() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let socket_path = exo_dir.join("server.sock");
        let pid_path = exo_dir.join("server.pid");
        std::fs::write(&socket_path, "live socket placeholder").unwrap();
        std::fs::write(&pid_path, format!(r#"{{"pid":{}}}"#, std::process::id())).unwrap();

        prepare_server_socket_for_start(project.path()).unwrap();

        assert!(socket_path.exists());
        assert!(pid_path.exists());
    }

    #[test]
    fn read_server_pid_record_distinguishes_absent_from_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("server.pid");

        assert_eq!(read_server_pid_record(&pid_path), ServerPidRecord::Absent);
        // PID 0 would signal the caller's process group; PID 1 is init.
        for document in [
            r#"{"pid":0}"#,
            r#"{"pid":1}"#,
            r#"{"pid":4294967295}"#,
            r#"{"pid":"abc"}"#,
            r#"{"role":"server"}"#,
            "not a pid document",
        ] {
            std::fs::write(&pid_path, document).unwrap();
            assert_eq!(
                read_server_pid_record(&pid_path),
                ServerPidRecord::Unreadable,
                "document must be rejected: {document}"
            );
        }
        std::fs::write(&pid_path, format!(r#"{{"pid":{}}}"#, std::process::id())).unwrap();
        assert_eq!(
            read_server_pid_record(&pid_path),
            ServerPidRecord::Pid(std::process::id() as i32)
        );
    }

    #[tokio::test]
    async fn recreate_removes_stale_server_artifacts() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let socket_path = exo_dir.join("server.sock");
        let pid_path = exo_dir.join("server.pid");
        std::fs::write(&socket_path, "stale socket placeholder").unwrap();
        std::fs::write(&pid_path, r#"{"pid":2147483647}"#).unwrap();

        stop_server_for_recreate(project.path()).await.unwrap();

        assert!(!socket_path.exists());
        assert!(!pid_path.exists());
    }

    #[tokio::test]
    async fn recreate_stops_live_server_pid_before_cleanup() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        // argv and cwd carry the exomonad/serve/workspace identity the shutdown
        // verification requires, and the shell terminates on SIGTERM.
        // `read` is a shell builtin, so the fake server blocks without spawning
        // a child that could outlive the test and be reported as a leak. The
        // piped stdin stays open because the Child owns its write end.
        let mut server = std::process::Command::new("sh")
            .current_dir(project.path())
            .arg("-c")
            .arg("read _")
            .arg("exomonad")
            .arg("serve")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // `spawn` returns after the fork but does not wait for the child's
        // exec. Until that exec completes `/proc/<pid>/cmdline` still carries
        // the test process's identity, so the workspace check would race a
        // false "does not belong to this workspace" refusal under load.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !process_matches_server_record(server.id() as i32, project.path()) {
            if Instant::now() >= deadline {
                let _ = server.kill();
                let _ = server.wait();
                panic!("spawned server process did not expose its exomonad serve identity");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::write(&pid_path, format!(r#"{{"pid":{}}}"#, server.id())).unwrap();

        stop_server_for_recreate(project.path()).await.unwrap();

        let status = server.wait().unwrap();
        assert!(
            !status.success(),
            "the verified server process must have been signalled"
        );
        assert!(!pid_path.exists());
    }

    #[tokio::test]
    async fn recreate_refuses_cleanup_when_pid_is_reused_by_unrelated_process() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        let mut unrelated = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        std::fs::write(&pid_path, format!(r#"{{"pid":{}}}"#, unrelated.id())).unwrap();

        let error = stop_server_for_recreate(project.path()).await.unwrap_err();

        assert!(error.to_string().contains("refusing --recreate"));
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "an unrelated process that reused the pid must never be signalled"
        );
        assert!(pid_path.exists());
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }

    #[tokio::test]
    async fn recreate_refuses_cleanup_when_server_pid_is_in_another_workspace() {
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        // A real exomonad serve argv, but running in a different workspace.
        let mut other_server = std::process::Command::new("sh")
            .current_dir(other.path())
            .arg("-c")
            .arg("while :; do sleep 1; done")
            .arg("exomonad")
            .arg("serve")
            .spawn()
            .unwrap();
        std::fs::write(&pid_path, format!(r#"{{"pid":{}}}"#, other_server.id())).unwrap();

        let error = stop_server_for_recreate(project.path()).await.unwrap_err();

        assert!(error.to_string().contains("refusing --recreate"));
        assert!(
            other_server.try_wait().unwrap().is_none(),
            "a server in another workspace must never be signalled"
        );
        assert!(pid_path.exists());
        let _ = other_server.kill();
        let _ = other_server.wait();
    }

    #[tokio::test]
    async fn recreate_refuses_cleanup_when_live_socket_has_no_verifiable_pid() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let socket_path = exo_dir.join("server.sock");
        let _listener = tokio::net::UnixListener::bind(&socket_path).unwrap();

        let error = stop_server_for_recreate(project.path()).await.unwrap_err();

        assert!(error.to_string().contains("refusing --recreate"));
        assert!(
            socket_path.exists(),
            "a live server socket must not be removed when termination is unverified"
        );
        assert!(!exo_dir.join("server.pid").exists());
    }

    #[tokio::test]
    async fn recreate_refuses_cleanup_when_pid_record_is_invalid() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        // No listening socket: an invalid record must still stop cleanup.
        std::fs::write(&pid_path, "not a pid document").unwrap();

        let error = stop_server_for_recreate(project.path()).await.unwrap_err();

        assert!(error.to_string().contains("refusing --recreate"));
        assert!(pid_path.exists());
    }

    #[tokio::test]
    async fn recreate_refuses_cleanup_when_pid_record_is_zero() {
        let project = tempfile::tempdir().unwrap();
        let exo_dir = project.path().join(".exo");
        std::fs::create_dir_all(&exo_dir).unwrap();
        let pid_path = exo_dir.join("server.pid");
        std::fs::write(&pid_path, r#"{"pid":0}"#).unwrap();

        let error = stop_server_for_recreate(project.path()).await.unwrap_err();

        assert!(error.to_string().contains("refusing --recreate"));
        assert!(pid_path.exists());
    }

    #[test]
    fn controller_exit_reason_is_durable_and_clearable() {
        let dir = tempfile::tempdir().unwrap();

        record_controller_exit_reason(dir.path(), "plan.json is missing").unwrap();
        assert_eq!(
            controller_exit_reason(dir.path()).as_deref(),
            Some("plan.json is missing")
        );

        record_controller_exit_reason(dir.path(), "replacement reason").unwrap();
        assert_eq!(
            controller_exit_reason(dir.path()).as_deref(),
            Some("plan.json is missing")
        );

        let payload_path = controller_exit_path(dir.path());
        std::fs::write(
            &payload_path,
            r#"{"reason":"ledger tailer stopped","recent_output":"last output line"}"#,
        )
        .unwrap();
        assert_eq!(
            controller_exit_reason(dir.path()).as_deref(),
            Some("ledger tailer stopped; recent controller output: last output line")
        );

        clear_controller_exit_reason(dir.path()).unwrap();
        assert!(controller_exit_reason(dir.path()).is_none());
    }

    #[test]
    fn recreate_archives_terminal_and_live_root_checkpoints_with_evidence() {
        for phase in ["tl_done", "tl_failed", "tl_waiting"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(".exo/tl-loop/root");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("run.json"),
                format!(r#"{{"phase":"{phase}","dispatch_error":"preserve-me"}}"#),
            )
            .unwrap();
            std::fs::write(
                root.join("controller-exit.json"),
                r#"{"reason":"specific controller failure"}"#,
            )
            .unwrap();
            std::fs::write(root.join("gates.json"), "prior gate evidence").unwrap();

            let archive = archive_root_tl_run_at(dir.path(), 123).unwrap().unwrap();

            assert!(!root.exists());
            assert_eq!(
                std::fs::read_to_string(archive.join("run.json")).unwrap(),
                format!(r#"{{"phase":"{phase}","dispatch_error":"preserve-me"}}"#)
            );
            assert_eq!(
                std::fs::read_to_string(archive.join("controller-exit.json")).unwrap(),
                r#"{"reason":"specific controller failure"}"#
            );
            assert_eq!(
                std::fs::read_to_string(archive.join("gates.json")).unwrap(),
                "prior gate evidence"
            );
        }
    }

    #[test]
    fn recreate_missing_root_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();

        assert!(archive_root_tl_run_at(dir.path(), 123).unwrap().is_none());
        assert!(!dir.path().join(".exo/tl-loop").exists());
    }

    #[test]
    fn recreate_archive_collision_preserves_existing_archive() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join(".exo/tl-loop");
        let root = parent.join("root");
        let existing = parent.join("root.invalid-123");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(existing.join("run.json"), "older archive").unwrap();
        std::fs::write(root.join("run.json"), "current checkpoint").unwrap();

        let archive = archive_root_tl_run_at(dir.path(), 123).unwrap().unwrap();

        assert_eq!(archive, parent.join("root.invalid-123-1"));
        assert_eq!(
            std::fs::read_to_string(existing.join("run.json")).unwrap(),
            "older archive"
        );
        assert_eq!(
            std::fs::read_to_string(archive.join("run.json")).unwrap(),
            "current checkpoint"
        );
    }

    #[test]
    fn recreate_rejects_non_directory_root_without_overwriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".exo/tl-loop/root");
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        std::fs::write(&root, "not a checkpoint directory").unwrap();

        let error = archive_root_tl_run_at(dir.path(), 123).unwrap_err();

        assert!(error.to_string().contains("expected"));
        assert_eq!(
            std::fs::read_to_string(root).unwrap(),
            "not a checkpoint directory"
        );
    }

    #[test]
    fn startup_failure_output_keeps_fallback_and_recent_diagnostics() {
        let output = (1..=10)
            .map(|line| format!("controller-line-{line}"))
            .collect::<Vec<_>>()
            .join("\n");

        let reason = startup_failure_with_pane_output("startup fallback".to_owned(), &output);

        assert!(reason.starts_with("startup fallback; controller output:"));
        assert!(!reason.split(" | ").any(|line| line == "controller-line-1"));
        assert!(reason.contains("controller-line-3"));
        assert!(reason.contains("controller-line-10"));
    }

    #[test]
    fn recreate_archives_root_before_creating_tl_window() {
        let source = include_str!("init.rs");
        let archive = source
            .find("complete_recreate_plan_transition_locked(&cwd")
            .expect("recreate must archive the prior root checkpoint");
        let tl_window = archive
            + source[archive..]
                .find("\n    launch_tl_recovery(")
                .expect("recreate must launch a TL controller after archiving");

        assert!(archive < tl_window);
    }

    #[test]
    fn recreate_plan_validation_precedes_destructive_teardown() {
        let source = include_str!("init.rs");
        let validation = source
            .find("controller_plan_digest = apply_recreate_plan_after_validation_locked")
            .expect("recreate must validate and adopt plan identity");
        let teardown = source
            .find("destroy_recreate_resources(&cwd")
            .expect("recreate must have a destructive resource transition");

        assert!(validation < teardown);
    }

    #[test]
    fn tl_loop_command_uses_programmatic_controller() {
        let timeouts = TlLoopTimeouts {
            transport: 45.5,
            active_tail: 60.0,
            task: 90.0,
            worker_effort_level: "xhigh".to_owned(),
            role_route_configuration_fingerprint: "sha256:v1:controller-test".to_owned(),
            dispatch_retry_limit: 7,
            dispatch_retry_base_delay: 2.5,
            dispatch_retry_max_delay: 30.0,
        };
        let command = tl_loop_command(
            Path::new("/tmp/repo"),
            Path::new("/tmp/exo"),
            &timeouts,
            Some("0123456789abcdef"),
        );
        assert!(command.contains("EXOMONAD_BINARY="));
        assert!(command.contains("EXOMONAD_ROLE=tl"));
        assert!(command.contains("EXOMONAD_WORKER_EFFORT_LEVEL=xhigh"));
        let expected_route_fingerprint =
            shell_escape::escape("sha256:v1:controller-test".to_owned().into());
        assert!(command.contains(&format!(
            "EXOMONAD_ROLE_ROUTE_CONFIG_FINGERPRINT={expected_route_fingerprint}"
        )));
        assert!(!command.contains("PYTHONPATH="));
        assert!(command.contains("python3 /tmp/exo run"));
        assert!(command.contains("--wait-for-plan"));
        assert!(command.contains("--expected-plan-digest 0123456789abcdef"));
        assert!(!command.contains("--expected-plan-hex"));
        assert!(command.contains("--transport-timeout 45.5"));
        assert!(command.contains("--active-tail-timeout 60"));
        assert!(command.contains("--task-timeout 90"));
        assert!(command.contains("--dispatch-retry-limit 7"));
        assert!(command.contains("--dispatch-retry-base-delay 2.5"));
        assert!(command.contains("--dispatch-retry-max-delay 30"));
    }

    #[test]
    fn tl_loop_command_retains_pane_and_prints_failure_diagnostics() {
        let timeouts = TlLoopTimeouts {
            transport: 1.0,
            active_tail: 2.0,
            task: 3.0,
            worker_effort_level: "medium".to_owned(),
            role_route_configuration_fingerprint: "sha256:v1:controller-test".to_owned(),
            dispatch_retry_limit: DEFAULT_TL_DISPATCH_RETRY_LIMIT,
            dispatch_retry_base_delay: DEFAULT_TL_DISPATCH_RETRY_BASE_DELAY_SECONDS,
            dispatch_retry_max_delay: DEFAULT_TL_DISPATCH_RETRY_MAX_DELAY_SECONDS,
        };
        let command = tl_loop_command(
            Path::new("/tmp/repo"),
            Path::new("/tmp/exo"),
            &timeouts,
            None,
        );

        assert!(command.contains("[ \"$status\" -ne 0 ] || [ -f"));
        assert!(command.contains("tmux set-window-option"));
        assert!(command.contains("remain-on-exit on"));
        assert!(command.contains("Controller failure marker:"));
        assert!(command.contains("controller-exit.json"));
        assert!(command.contains("Controller output log:"));
        assert!(command.contains("controller-output.log"));
        assert!(Command::new("sh")
            .args(["-n", "-c", &command])
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn unexpected_tl_exit_retains_pane_and_prints_marker_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let tmux_call = dir.path().join("tmux-call");
        let tmux = bin.join("tmux");
        std::fs::write(
            &tmux,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\n",
                shell_escape::escape(tmux_call.display().to_string().into())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();

        let marker = controller_exit_path(dir.path());
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, r#"{"reason":"unexpected test failure"}"#).unwrap();
        let wrapper =
            tl_controller_wrapper_command(dir.path(), "printf 'live output\\n'; sh -c 'exit 23'");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("env")
            .args([
                format!("PATH={path}"),
                "TMUX_PANE=%0".to_owned(),
                "sh".to_owned(),
                "-c".to_owned(),
                wrapper,
            ])
            .output()
            .unwrap();

        assert_eq!(
            output.status.code(),
            Some(23),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let pane = String::from_utf8_lossy(&output.stdout);
        assert!(pane.contains("unexpected test failure"));
        assert!(pane.contains("controller-output.log"));
        assert!(std::fs::read_to_string(tmux_call)
            .unwrap()
            .contains("remain-on-exit on"));
    }

    #[test]
    fn successful_tl_exit_preserves_live_output_without_retaining_pane() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let tmux = bin.join("tmux");
        let tmux_call = dir.path().join("tmux-call");
        std::fs::write(
            &tmux,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\n",
                shell_escape::escape(tmux_call.display().to_string().into())
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();

        let wrapper =
            tl_controller_wrapper_command(dir.path(), "printf 'live output\\n'; sh -c 'exit 0'");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("env")
            .args([
                format!("PATH={path}"),
                "TMUX_PANE=%0".to_owned(),
                "sh".to_owned(),
                "-c".to_owned(),
                wrapper,
            ])
            .output()
            .unwrap();

        assert!(output.status.success());
        let pane = String::from_utf8_lossy(&output.stdout);
        assert!(pane.contains("live output"));
        assert!(!pane.contains("exited unexpectedly"));
        assert!(!tmux_call.exists());
    }

    #[test]
    fn successful_tl_startup_still_releases_pane_retention() {
        let source = include_str!("init.rs");
        let startup = source
            .find("let startup = wait_for_tl_controller_startup(&ipc, &cwd")
            .expect("init must wait for TL startup");
        let completed = source[startup..]
            .split_once("if startup.is_ok() {")
            .expect("pane retention is released only after startup succeeds")
            .1;
        let owner = completed
            .find("persist_controller_ownership(project_dir, &ownership)")
            .expect("successful startup must first persist its exact controller owner");
        let release = completed
            .find("set_window_remain_on_exit(&tl_window, false)")
            .expect("successful startup must release pane retention");
        assert!(
            owner < release,
            "controller ownership must precede pane release"
        );
    }

    #[test]
    fn recovery_command_keeps_captured_digest_after_snapshot_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let original = br#"{"plan":{"leaves":[]}}"#;
        let substituted = br#"{"plan":{"leaves":[{"name":"substituted"}]}}"#;
        std::fs::create_dir_all(dir.path().join(".exo/tl-loop")).unwrap();
        std::fs::write(plan_snapshot_path(dir.path()), original).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(original)),
        )
        .unwrap();

        let timeouts = TlLoopTimeouts {
            transport: 1.0,
            active_tail: 2.0,
            task: 3.0,
            worker_effort_level: "medium".to_owned(),
            role_route_configuration_fingerprint: "sha256:v1:controller-test".to_owned(),
            dispatch_retry_limit: DEFAULT_TL_DISPATCH_RETRY_LIMIT,
            dispatch_retry_base_delay: DEFAULT_TL_DISPATCH_RETRY_BASE_DELAY_SECONDS,
            dispatch_retry_max_delay: DEFAULT_TL_DISPATCH_RETRY_MAX_DELAY_SECONDS,
        };
        let expected = plan_digest(original);
        std::fs::write(plan_snapshot_path(dir.path()), substituted).unwrap();
        std::fs::write(
            plan_snapshot_digest_path(dir.path()),
            format!("{}\n", plan_digest(substituted)),
        )
        .unwrap();

        let command = tl_loop_command(
            dir.path(),
            Path::new("/tmp/exo"),
            &timeouts,
            Some(&expected),
        );

        assert!(command.contains(&format!("--expected-plan-digest {expected}")));
        assert!(!command.contains(&plan_digest(substituted)));
    }

    #[test]
    fn old_tl_loop_interpreter_error_names_found_and_required_versions() {
        let error = validate_tl_loop_python_version((3, 10, 9), (3, 11)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("Python 3.10.9"));
        assert!(message.contains("Python >= 3.11"));
    }

    #[test]
    fn runtime_build_validation_fails_closed_with_rebuild_instruction() {
        let error = validate_runtime_builds("old", "new").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("server/controller build identities differ"));
        assert!(message.contains("server_build=old"));
        assert!(message.contains("just install-all-dev"));
    }

    #[test]
    fn runtime_validation_ignores_unrelated_managed_project_revision() {
        let project = tempfile::tempdir().unwrap();
        validate_runtime_compatibility(project.path()).unwrap();
    }

    #[test]
    fn runtime_build_validation_rejects_unknown_identity() {
        let error = validate_runtime_builds("unknown", "bf89654f").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("unknown ExoMonad build identity"));
        assert!(message.contains("managed project revision is unrelated"));
    }

    #[test]
    fn runtime_contract_rejects_unsupported_protocol_and_schema() {
        let protocol_error =
            validate_runtime_contract(RUNTIME_PROTOCOL_VERSION + 1, 0).unwrap_err();
        assert!(protocol_error
            .to_string()
            .contains("unsupported ExoMonad runtime protocol version"));

        let schema_error = validate_runtime_contract(
            RUNTIME_PROTOCOL_VERSION,
            PUBLICATION_REGISTRY_SCHEMA_VERSION + 1,
        )
        .unwrap_err();
        assert!(schema_error
            .to_string()
            .contains("unsupported publication registry schema version"));
    }

    #[test]
    fn runtime_validation_precedes_plan_and_recreate_mutations() {
        let source = include_str!("init.rs");
        let validation = source
            .find("validate_runtime_compatibility(&cwd)?")
            .expect("init must validate runtime compatibility");
        let plan = source
            .find("write_tl_loop_plan(&cwd")
            .expect("init must locate the plan write");
        let recreate = source
            .find("complete_recreate_plan_transition_locked(&cwd")
            .expect("init must locate recreation archive");

        assert!(validation < plan);
        assert!(validation < recreate);
    }

    #[test]
    fn continuation_checks_plan_compatibility_before_snapshot_validation() {
        let source = include_str!("init.rs");
        let compatibility = source
            .find("run_tl_loop_plan_compatibility_check(&cwd, &tl_loop_root)?")
            .expect("continue must run workspace compatibility assessment");
        let snapshot = source
            .find("validate_or_record_plan_snapshot_locked(&cwd, mode)?")
            .expect("continue must validate the saved plan snapshot");
        let inbox_reset = source
            .find("if reset_inbox {")
            .expect("init inbox reset is an externally visible side effect");

        assert!(compatibility < snapshot);
        assert!(compatibility < inbox_reset);
    }

    #[test]
    fn production_controller_command_detects_unchanged_legacy_manifest_shape() {
        let project = tempfile::tempdir().unwrap();
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let fixture_script = concat!(
            "import sys; from pathlib import Path; ",
            "from tl_loop.tests.plan_reconciliation_fixtures import _project; ",
            "_project(Path(sys.argv[1]), candidate_issue_id=None, ",
            "legacy_aggregate_review_default=True, ",
            "legacy_completed_issue_binding=True, ",
            "include_completed_spawn_journal=True, legacy_completed_dispatch=True, ",
            "controller_alias='architecture', five_ordered_stages=True)"
        );
        let fixture_status = Command::new("python3")
            .arg("-c")
            .arg(fixture_script)
            .arg(project.path())
            .env("PYTHONPATH", &repository)
            .status()
            .expect("run Python test fixture builder");
        assert!(fixture_status.success());

        let archive = project.path().join("tl_loop.pyz");
        std::fs::write(&archive, TL_LOOP_ARCHIVE).unwrap();
        let before_snapshot =
            std::fs::read(project.path().join(".exo/tl-loop/plan.snapshot")).unwrap();
        let before_candidate =
            std::fs::read(project.path().join(".exo/tl-loop/plan.json")).unwrap();

        let error = run_tl_loop_plan_compatibility_check(project.path(), &archive).unwrap_err();

        assert!(error
            .to_string()
            .contains("TL plan compatibility check failed"));
        assert_eq!(
            std::fs::read(project.path().join(".exo/tl-loop/plan.snapshot")).unwrap(),
            before_snapshot
        );
        assert_eq!(
            std::fs::read(project.path().join(".exo/tl-loop/plan.json")).unwrap(),
            before_candidate
        );
    }

    #[test]
    fn plan_compatibility_versions_must_match() {
        validate_plan_compatibility_versions(2, 2).unwrap();

        let error = validate_plan_compatibility_versions(2, 1).unwrap_err();
        assert!(error
            .to_string()
            .contains("server supports plan compatibility version 2"));
        assert!(error
            .to_string()
            .contains("installed controller declares 1"));
    }

    #[test]
    fn publication_registry_schema_accepts_legacy_and_current_versions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".exo");
        std::fs::create_dir_all(&path).unwrap();
        let registry = path.join("published-heads.json");
        for document in [r#"{"heads":[]}"#, r#"{"schema_version":2,"heads":[]}"#] {
            std::fs::write(&registry, document).unwrap();
            validate_publication_registry_schema(directory.path()).unwrap();
        }
        std::fs::write(&registry, r#"{"schema_version":3,"heads":[]}"#).unwrap();
        let error = validate_publication_registry_schema(directory.path()).unwrap_err();
        assert!(error.to_string().contains("unsupported schema version 3"));
    }

    #[test]
    fn missing_controller_archive_is_rejected_without_implicit_install() {
        let directory = tempfile::tempdir().unwrap();
        let error = tl_loop_package_root_at(directory.path()).unwrap_err();
        assert!(error
            .to_string()
            .contains("installed TL controller archive is missing"));
        assert!(!directory.path().join("tl_loop.pyz").exists());
    }

    #[test]
    fn controller_interpreter_policy_is_shared_by_runtime_and_build() {
        assert!(TL_LOOP_INTERPRETER_POLICY.contains("environment = \"EXOMONAD_TL_LOOP_PYTHON\""));
        assert!(TL_LOOP_INTERPRETER_POLICY.contains("fallback = \"python3\""));
        assert!(include_str!("../../../scripts/resolve_tl_loop_python.py")
            .contains("tl_loop/interpreter_policy.toml"));
    }

    #[test]
    fn controller_build_and_runtime_resolvers_agree_for_same_environment() {
        let environment = "EXOMONAD_TL_LOOP_PYTHON";
        let policy =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tl_loop/interpreter_policy.toml");
        let resolver =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/resolve_tl_loop_python.py");

        for selected in [Some("python3"), None] {
            let mut command = Command::new("python3");
            command.arg(&resolver).arg("--policy").arg(&policy);
            match selected {
                Some(interpreter) => {
                    command.env(environment, interpreter);
                }
                None => {
                    command.env_remove(environment);
                }
            }
            let output = command.output().expect("run build-side resolver");
            assert!(output.status.success());
            let build_side = String::from_utf8(output.stdout)
                .expect("resolver output is UTF-8")
                .trim()
                .to_owned();
            let runtime_side = tl_loop_python_with(|name| {
                (name == environment)
                    .then(|| selected.map(str::to_owned))
                    .flatten()
            });
            assert_eq!(build_side, runtime_side);
        }
    }

    #[test]
    fn structured_initial_prompt_writes_plan_and_rejects_legacy_text() {
        let tmp = tempfile::tempdir().unwrap();
        write_tl_loop_plan(tmp.path(), Some(r#"{"plan":{"leaves":[]}}"#)).unwrap();
        let plan = std::fs::read_to_string(tmp.path().join(".exo/tl-loop/plan.json")).unwrap();
        assert!(plan.contains("\"plan\""));

        let invalid = tempfile::tempdir().unwrap();
        let error = write_tl_loop_plan(invalid.path(), Some("interactive TL prompt")).unwrap_err();
        assert!(error
            .to_string()
            .contains("initial_prompt must be a JSON WorkPlan"));
    }
    #[test]
    fn embedded_archive_contains_expected_source() {
        let marker = std::env::var("EXOMONAD_TL_LOOP_EXPECT_MARKER").unwrap_or_default();
        let member = std::env::var("EXOMONAD_TL_LOOP_EXPECT_MEMBER")
            .unwrap_or_else(|_| "tl_loop/__init__.py".to_owned());
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(
                "import io, sys, zipfile; source = zipfile.ZipFile(io.BytesIO(sys.stdin.buffer.read())).read(sys.argv[2]).decode(); assert not sys.argv[1] or sys.argv[1] in source",
            )
            .arg(marker)
            .arg(member)
            .stdin(Stdio::piped())
            .spawn()
            .expect("run embedded archive validator");
        child
            .stdin
            .take()
            .expect("open archive validator stdin")
            .write_all(TL_LOOP_ARCHIVE)
            .expect("write embedded archive");
        let status = child.wait().expect("wait for embedded archive validator");
        assert!(
            status.success(),
            "embedded archive validation failed: {status}"
        );
    }

    /// Only a Codex home travels into `new-session`, because that is the one value the
    /// process tmux spawns in the session's first window has to resolve. An operator who
    /// exported none gets no `-e`, which keeps `new-session` on the flags it always ran.
    #[test]
    fn only_an_exported_codex_home_travels_into_the_first_window() {
        assert_eq!(
            first_window_environment(Some("/run/codex-home")),
            vec![("CODEX_HOME", "/run/codex-home")]
        );
        assert!(first_window_environment(None).is_empty());
    }

    #[test]
    fn a_first_window_on_another_codex_home_is_refused() {
        // The session environment says one thing and the pane says another: the exact
        // state a session-environment read cannot see.
        let error = first_window_codex_home_verdict("/run/codex-home", Some("/foreign/codex-home"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("/foreign/codex-home"), "{error}");
        assert!(error.contains("/run/codex-home"), "{error}");
    }

    #[test]
    fn a_first_window_on_the_exported_codex_home_is_accepted() {
        first_window_codex_home_verdict("/run/codex-home", Some("/run/codex-home"))
            .expect("a pane born with the exported Codex home");
    }

    #[test]
    fn a_first_window_without_an_observable_codex_home_is_refused() {
        let error = first_window_codex_home_verdict("/run/codex-home", None)
            .expect_err("a pane that cannot expose CODEX_HOME cannot prove its environment")
            .to_string();

        assert!(
            error.contains("did not expose CODEX_HOME after exec"),
            "{error}"
        );
        assert!(error.contains("/run/codex-home"), "{error}");
    }

    /// A child process, killed and reaped when it goes out of scope so a failed
    /// assertion cannot leave one behind.
    struct ProcessProbe(Option<std::process::Child>);

    impl Drop for ProcessProbe {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn a_process_environment_variable_is_read_past_its_nul_separators() {
        let variable = "EXOMONAD_TEST_PROC_ENVIRONMENT";
        // `/proc/<pid>/environ` is fixed at exec time, so the probe has to be a process
        // that was *born* with the variable rather than one this test mutated.
        let probe = ProcessProbe(Some(
            Command::new("sh")
                .args(["-c", "sleep 30"])
                .env(variable, "/run/codex-home")
                .spawn()
                .expect("spawn the environment probe"),
        ));
        let pid = probe.0.as_ref().expect("probe child").id();

        // `spawn` returns before the child has finished `execve`, and
        // `/proc/<pid>/environ` only exists once it has.
        let deadline = Instant::now() + Duration::from_secs(5);
        let observed = loop {
            if let Some(value) =
                exomonad_core::services::tmux_ipc::process_environment_variable(pid, variable)
                    .expect("read the environment probe")
            {
                break value;
            }
            assert!(Instant::now() < deadline, "the probe never exec'd");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert_eq!(observed, "/run/codex-home");
        assert_eq!(
            exomonad_core::services::tmux_ipc::process_environment_variable(
                pid,
                "EXOMONAD_TEST_UNSET_VARIABLE"
            )
            .expect("read the environment probe"),
            None,
            "an absent variable reads as absent, not as an empty value"
        );
        assert!(matches!(
            exomonad_core::services::tmux_ipc::process_environment_variable(u32::MAX, variable),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ));
    }

    /// An operator who never exported `CODEX_HOME` is on the host's own `~/.codex`,
    /// which is where that configuration is written. There is nothing to propagate and
    /// nothing to verify.
    #[tokio::test]
    async fn no_exported_codex_home_skips_the_first_window_verification() {
        verify_first_window_codex_home("@0", None)
            .await
            .expect("nothing to verify");
    }

    #[test]
    fn plan_revision_startup_detects_broken_journal_links() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!plan_revision_recovery_needed(dir.path()).unwrap());

        let journal = dir
            .path()
            .join(".exo/tl-loop/plan-revision-transition.json");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing-journal"), &journal).unwrap();

        assert!(plan_revision_recovery_needed(dir.path()).unwrap());
    }
}
