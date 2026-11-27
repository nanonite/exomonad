use crate::domain::{AgentName, BranchName, RoutingInfo};
use crate::services::agent_resolver::AgentResolver;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use thiserror::Error;
use tokio::sync::Mutex;

pub const PUBLISHED_HEADS_FILENAME: &str = "published-heads.json";
const PUBLISHED_HEADS_SCHEMA_VERSION: u32 = 2;

/// Identifies whether publication metadata came from the current ledger-owned
/// filing boundary or from a migrated pre-provenance record.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicationProvenance {
    Legacy,
    LedgerOwned,
}

/// Why a new invocation was allowed to continue owning an existing
/// publication.  This is intentionally closed: a publication may only cross
/// the session boundary through an explicit, auditable reason.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SuccessionReason {
    SessionRecreate,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InvocationSuccession {
    pub from_invocation_id: String,
    pub to_invocation_id: String,
    pub reason: SuccessionReason,
    pub recorded_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicationAdoption {
    pub pr_number: u64,
    pub succession: InvocationSuccession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationAdoptionRequest<'a> {
    pub agent_name: &'a str,
    pub head_branch: &'a str,
    pub base_branch: &'a str,
    pub slice_id: &'a str,
    pub pr_number: Option<u64>,
    pub head_sha: Option<&'a str>,
    pub from_invocation_id: &'a str,
    pub to_invocation_id: &'a str,
}

/// The controller-facing result of resolving a slice's current publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivePrResolution {
    NeverPublished,
    AllAttemptsAbandoned,
    Live(u64),
}

/// Durable identity for a publication attempt that an operator abandoned.
///
/// invocation_id is the primary identity for current publications. Legacy
/// records have no invocation ID, so attempt one is treated as the implicit
/// legacy attempt and may be matched by its PR/head evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbandonedAttempt {
    pub attempt: u64,
    pub pr_number: Option<u64>,
    pub head_sha: Option<String>,
    pub invocation_id: Option<String>,
}

/// A PR head that was confirmed by the Forgejo create/update response.
///
/// This is publication metadata for the existing issue-owned PR. It is not a
/// second owner or a process lifecycle record; invocation fields only explain
/// which attempt filed the publication when that metadata was available.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublishedHead {
    pub pr_number: u64,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_role: Option<String>,
    /// Explicitly identifies the publication's provenance contract.
    pub provenance: PublicationProvenance,
    /// The server-owned TL slice identifier for ledger-owned publications.
    ///
    /// Migrated legacy publications may omit this field; the watcher must
    /// never invent a slice from a branch slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_trigger: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_runtime: Option<String>,
    /// Append-only invocation lineage.  The original publication invocation
    /// remains authoritative; current invocations are accepted only when they
    /// are reachable through this chain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invocation_succession: Vec<InvocationSuccession>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PublicationOwnershipError {
    #[error("verified publication is missing author_agent")]
    MissingAuthor,
    #[error("publication owner '{owner}' conflicts with PR owner '{expected}'")]
    OwnerMismatch { owner: String, expected: String },
    #[error("publication owner '{owner}' has no identity")]
    MissingIdentity { owner: String },
    #[error("publication branch '{publication}' conflicts with owner branch '{owner}'")]
    BranchMismatch { publication: String, owner: String },
    #[error(
        "publication base branch '{publication}' conflicts with owner parent branch '{owner}'"
    )]
    BaseBranchMismatch { publication: String, owner: String },
    #[error("ledger-owned publication is missing a non-empty resolver-backed slice")]
    MissingSlice,
    #[error("publication slice '{slice}' conflicts with registered slice '{owner}'")]
    SliceMismatch { slice: String, owner: String },
    #[error("ledger-owned publication is missing invocation provenance")]
    MissingInvocationProvenance,
    #[error("publication invocation '{invocation}' has no durable owner record")]
    MissingInvocationRecord { invocation: String },
    #[error(
        "publication invocation '{original}' conflicts with current invocation '{current}' and has no recorded succession"
    )]
    InvocationSuccessionMissing { original: String, current: String },
}

pub fn publication_owner_matches<'a>(
    publication: &'a PublishedHead,
    expected_owner: Option<&str>,
) -> Result<&'a str, PublicationOwnershipError> {
    let owner = publication
        .author_agent
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or(PublicationOwnershipError::MissingAuthor)?;
    if let Some(expected) = expected_owner.filter(|value| !value.trim().is_empty()) {
        if owner != expected {
            return Err(PublicationOwnershipError::OwnerMismatch {
                owner: owner.to_string(),
                expected: expected.to_string(),
            });
        }
    }
    Ok(owner)
}

pub fn verify_publication_ownership(
    publication: &PublishedHead,
    expected_owner: Option<&str>,
    owner_branch: Option<&str>,
    owner_parent_branch: Option<&str>,
    owner_slice_id: Option<&str>,
    current_invocation_id: Option<&str>,
) -> Result<(), PublicationOwnershipError> {
    let owner = publication_owner_matches(publication, expected_owner)?;
    let owner_branch = match owner_branch {
        Some(branch) => branch,
        None if publication.provenance == PublicationProvenance::Legacy
            && publication.slice_id.is_none()
            && publication.invocation_id.is_none() =>
        {
            return Ok(());
        }
        None => {
            return Err(PublicationOwnershipError::MissingIdentity {
                owner: owner.to_string(),
            })
        }
    };
    let owner_parent_branch =
        owner_parent_branch.ok_or_else(|| PublicationOwnershipError::MissingIdentity {
            owner: owner.to_string(),
        })?;
    if owner_branch != publication.head_branch {
        return Err(PublicationOwnershipError::BranchMismatch {
            publication: publication.head_branch.clone(),
            owner: owner_branch.to_string(),
        });
    }
    if owner_parent_branch != publication.base_branch {
        return Err(PublicationOwnershipError::BaseBranchMismatch {
            publication: publication.base_branch.clone(),
            owner: owner_parent_branch.to_string(),
        });
    }

    let publication_slice = match publication.provenance {
        PublicationProvenance::LedgerOwned => publication
            .slice_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or(PublicationOwnershipError::MissingSlice)?,
        PublicationProvenance::Legacy => publication.slice_id.as_deref().unwrap_or_default(),
    };
    if !publication_slice.is_empty() && owner_slice_id != Some(publication_slice) {
        return Err(PublicationOwnershipError::SliceMismatch {
            slice: publication_slice.to_string(),
            owner: owner_slice_id.unwrap_or("missing").to_string(),
        });
    }

    let Some(original_invocation_id) = publication.invocation_id.as_deref() else {
        if publication.provenance == PublicationProvenance::LedgerOwned {
            return Err(PublicationOwnershipError::MissingInvocationProvenance);
        }
        return Ok(());
    };
    let current_invocation_id = current_invocation_id.ok_or_else(|| {
        PublicationOwnershipError::MissingInvocationRecord {
            invocation: original_invocation_id.to_string(),
        }
    })?;
    if current_invocation_id != original_invocation_id
        && !invocation_succession_reaches_current(publication, current_invocation_id)
    {
        return Err(PublicationOwnershipError::InvocationSuccessionMissing {
            original: original_invocation_id.to_string(),
            current: current_invocation_id.to_string(),
        });
    }
    Ok(())
}

impl PublishedHead {
    pub fn matches_current(
        &self,
        pr_number: u64,
        head_branch: &str,
        base_branch: &str,
        head_sha: &str,
    ) -> bool {
        self.pr_number == pr_number
            && self.head_branch == head_branch
            && self.base_branch == base_branch
            && self.head_sha == head_sha
    }

    fn validate(&self) -> Result<()> {
        if self.pr_number == 0 {
            anyhow::bail!("verified publication must include a PR number");
        }
        for (field, value) in [
            ("head_branch", self.head_branch.as_str()),
            ("base_branch", self.base_branch.as_str()),
            ("head_sha", self.head_sha.as_str()),
        ] {
            if value.trim().is_empty() {
                anyhow::bail!("verified publication must include {field}");
            }
        }
        if self
            .slice_id
            .as_deref()
            .is_some_and(|value| value.trim().is_empty())
        {
            anyhow::bail!("verified publication must not contain an empty slice_id");
        }
        if self.provenance == PublicationProvenance::LedgerOwned {
            if self
                .slice_id
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            {
                anyhow::bail!(
                    "ledger-owned publication must include a non-empty resolver-backed slice_id"
                );
            }
            if self
                .invocation_id
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            {
                anyhow::bail!("ledger-owned publication must include a non-empty invocation_id");
            }
        }
        Ok(())
    }
}

/// Return whether a current invocation is reachable from the invocation that
/// originally published a head through the append-only succession table.
///
/// Session recreation records keep the original publisher as the stable
/// provenance root, so the table is normally a fan-out rather than a linked
/// list. Traversing every outgoing edge also preserves compatibility with
/// older chain-shaped records.
pub fn invocation_succession_reaches_current(
    publication: &PublishedHead,
    current_id: &str,
) -> bool {
    let Some(original_id) = publication.invocation_id.as_deref() else {
        return false;
    };
    let mut seen = HashSet::new();
    let mut pending = vec![original_id];
    while let Some(candidate) = pending.pop() {
        if candidate == current_id {
            return true;
        }
        if !seen.insert(candidate) {
            continue;
        }
        pending.extend(
            publication
                .invocation_succession
                .iter()
                .filter(|succession| succession.from_invocation_id == candidate)
                .map(|succession| succession.to_invocation_id.as_str()),
        );
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationDisposition {
    Added,
    Duplicate,
    Replaced,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PublishedHeadsFile {
    schema_version: u32,
    heads: Vec<PublishedHead>,
}

#[derive(Debug, Deserialize)]
struct RawPublishedHeadsFile {
    #[serde(default)]
    schema_version: Option<u32>,
    #[serde(default)]
    heads: Vec<serde_json::Value>,
}

fn published_heads_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn published_heads_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".exo").join(PUBLISHED_HEADS_FILENAME)
}

async fn read_published_heads_locked(project_dir: &Path) -> Result<Vec<PublishedHead>> {
    let path = published_heads_path(project_dir);
    let contents = match tokio::fs::read_to_string(&path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    let raw = serde_json::from_str::<RawPublishedHeadsFile>(&contents)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let schema_version = raw.schema_version.unwrap_or(0);
    if schema_version > PUBLISHED_HEADS_SCHEMA_VERSION {
        anyhow::bail!(
            "{} uses unsupported publication registry schema version {}",
            path.display(),
            schema_version
        );
    }
    let heads = raw
        .heads
        .into_iter()
        .enumerate()
        .map(|(index, mut value)| {
            if schema_version == 0 {
                let object = value.as_object_mut().ok_or_else(|| {
                    anyhow::anyhow!("{} head {} must be a JSON object", path.display(), index)
                })?;
                object.insert("provenance".to_string(), serde_json::json!("legacy"));
            }
            serde_json::from_value::<PublishedHead>(value).with_context(|| {
                format!(
                    "failed to parse publication registry head {} in {}",
                    index,
                    path.display()
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let mut deduplicated = Vec::with_capacity(heads.len());
    for head in heads {
        let Some(existing) = deduplicated
            .iter_mut()
            .find(|existing: &&mut PublishedHead| {
                existing.matches_current(
                    head.pr_number,
                    head.head_branch.as_str(),
                    head.base_branch.as_str(),
                    head.head_sha.as_str(),
                )
            })
        else {
            deduplicated.push(head);
            continue;
        };
        if existing.provenance == PublicationProvenance::Legacy
            || head.provenance == PublicationProvenance::LedgerOwned
        {
            *existing = head;
        }
    }
    Ok(deduplicated)
}

pub async fn read_published_heads(project_dir: &Path) -> Result<Vec<PublishedHead>> {
    let _guard = published_heads_lock().lock().await;
    read_published_heads_locked(project_dir).await
}

/// A publication record whose ownership is proven for an observed PR head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPublication {
    pub owner: String,
    /// The ledger-owned record that proves the observation. For a head the
    /// owning agent advanced without a new `file_pr`, this is the newly
    /// registered descendant record rather than the older record it extends.
    pub publication: PublishedHead,
}

/// Verify the current PR head against the same durable owner identity used by
/// watcher reconciliation. This is intentionally fail-closed: a matching
/// publication is not sufficient without a resolver identity, matching birth
/// and parent branches, matching slice ownership, and valid invocation
/// succession.
///
/// A head advanced by the owning agent on its own published PR branch is
/// accepted only when it descends from a ledger-owned record whose complete
/// owner identity still verifies. That repair head is registered before this
/// returns, so every exact-head consumer (merge readiness, review gating) sees
/// the same record the watcher observed.
pub async fn verify_current_publication_ownership(
    project_dir: &Path,
    resolver: &AgentResolver,
    pr_number: u64,
    head_branch: &str,
    base_branch: &str,
    head_sha: &str,
) -> Result<()> {
    verified_current_publication(
        project_dir,
        resolver,
        pr_number,
        head_branch,
        base_branch,
        head_sha,
    )
    .await
    .map(|_| ())
}

/// Return the verified publisher after applying the same exact-coordinate,
/// resolver-backed ownership checks used by merge readiness.
pub async fn verified_current_publication_owner(
    project_dir: &Path,
    resolver: &AgentResolver,
    pr_number: u64,
    head_branch: &str,
    base_branch: &str,
    head_sha: &str,
) -> Result<String> {
    Ok(verified_current_publication(
        project_dir,
        resolver,
        pr_number,
        head_branch,
        base_branch,
        head_sha,
    )
    .await?
    .owner)
}

/// Resolve the publication record that proves an observed PR head.
///
/// The exact record always wins. When no exact record exists, a ledger-owned
/// record for the same PR and branches may prove the head only when its full
/// owner identity still verifies and the observed head descends from its
/// recorded head. The descendant head is then registered with the predecessor's
/// invocation provenance, preserving the append-only history and every
/// exact-head check downstream.
pub async fn verified_current_publication(
    project_dir: &Path,
    resolver: &AgentResolver,
    pr_number: u64,
    head_branch: &str,
    base_branch: &str,
    head_sha: &str,
) -> Result<VerifiedPublication> {
    let heads = read_published_heads(project_dir).await?;
    if let Some(publication) = heads
        .iter()
        .filter(|head| head.matches_current(pr_number, head_branch, base_branch, head_sha))
        .max_by_key(|head| {
            (
                head.provenance == PublicationProvenance::LedgerOwned,
                head.invocation_succession.len(),
            )
        })
    {
        let owner = verify_publication_identity(project_dir, resolver, publication).await?;
        return Ok(VerifiedPublication {
            owner,
            publication: publication.clone(),
        });
    }

    // The newest ledger-owned record for this PR and branch pair is the head a
    // repair must descend from. Falling back to an older record would accept a
    // rewrite relative to a head the owner already published.
    let candidate = heads.iter().rev().find(|head| {
        head.provenance == PublicationProvenance::LedgerOwned
            && head.pr_number == pr_number
            && head.head_branch == head_branch
            && head.base_branch == base_branch
            && !head.head_sha.trim().is_empty()
            && head.head_sha != head_sha
    });
    let Some(candidate) = candidate else {
        return Err(anyhow::anyhow!(
            "no verified publication matches PR #{pr_number} and head {head_sha}"
        ));
    };
    let owner = verify_publication_identity(project_dir, resolver, candidate).await?;
    if !head_descends_from(project_dir, &candidate.head_sha, head_sha).await? {
        return Err(anyhow::anyhow!(
            "no verified publication matches PR #{pr_number} and head {head_sha}"
        ));
    }
    let publication = descendant_publication(candidate, head_sha);
    let disposition =
        register_descendant_publication(project_dir, publication.clone(), &candidate.head_sha)
            .await?;
    if disposition == PublicationDisposition::Duplicate {
        // A concurrent writer registered the observed head first. Return the
        // durable record rather than the locally constructed copy so watcher
        // evidence always reflects the persisted provenance.
        let durable = read_published_heads(project_dir)
            .await?
            .into_iter()
            .filter(|head| head.matches_current(pr_number, head_branch, base_branch, head_sha))
            .max_by_key(|head| {
                (
                    head.provenance == PublicationProvenance::LedgerOwned,
                    head.invocation_succession.len(),
                )
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "registered publication for PR #{pr_number} and head {head_sha} disappeared"
                )
            })?;
        return Ok(VerifiedPublication {
            owner,
            publication: durable,
        });
    }
    Ok(VerifiedPublication { owner, publication })
}

async fn verify_publication_identity(
    project_dir: &Path,
    resolver: &AgentResolver,
    publication: &PublishedHead,
) -> Result<String> {
    let owner = publication_owner_matches(publication, None)
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let owner_name = AgentName::try_from_str(owner)
        .map_err(|_| anyhow::anyhow!("publication owner '{owner}' is invalid"))?;
    let identity = resolver
        .get(&owner_name)
        .await
        .ok_or_else(|| anyhow::anyhow!("publication owner '{owner}' has no identity"))?;
    let current_invocation_id = if publication.invocation_id.is_some() {
        let invocation_dir = project_dir.join(".exo/agents").join(owner_name.as_str());
        crate::services::agent_control::read_invocation_conservatively(&invocation_dir)
            .await
            .map(|record| record.invocation_id)
    } else {
        None
    };
    let owner_branch = identity.birth_branch.to_string();
    let owner_parent_branch = identity.parent_branch.to_string();
    verify_publication_ownership(
        publication,
        None,
        Some(&owner_branch),
        Some(&owner_parent_branch),
        identity.slice_id.as_deref(),
        current_invocation_id.as_deref(),
    )
    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    Ok(owner.to_string())
}

fn descendant_publication(predecessor: &PublishedHead, head_sha: &str) -> PublishedHead {
    let mut publication = predecessor.clone();
    publication.head_sha = head_sha.to_string();
    publication
}

/// Prove the observed head descends from the recorded head.
///
/// Commit-ish values are restricted to plain hexadecimal object names so a
/// forged registry value can never be parsed as a Git option. A repository
/// that cannot answer fails closed instead of implying coverage.
async fn head_descends_from(project_dir: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let is_object_name = |value: &str| {
        !value.is_empty()
            && value.len() <= 64
            && value.chars().all(|character| character.is_ascii_hexdigit())
    };
    if !is_object_name(ancestor) || !is_object_name(descendant) {
        return Ok(false);
    }
    let output = tokio::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(project_dir)
        .output()
        .await
        .context("git merge-base --is-ancestor could not be started")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "git could not determine publication head ancestry: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Recover a slice's PR number from the durable publication registry when the
/// checkpoint never persisted it (e.g. a crash between `pr.filed` being
/// acknowledged and identity association). Ledger-owned publications are
/// preferred over migrated legacy ones; among equally-provenanced matches,
/// the most recently published entry wins.
pub fn publication_history_for_slice<'a>(
    heads: &'a [PublishedHead],
    slice_id: &str,
) -> Vec<&'a PublishedHead> {
    if slice_id.trim().is_empty() {
        return Vec::new();
    }
    heads
        .iter()
        .filter(|head| head.slice_id.as_deref() == Some(slice_id))
        .collect()
}

/// Resolve the live PR for a slice from history and Forgejo-derived liveness.
///
/// The caller supplies the PR numbers that Forgejo reported as open and
/// unmerged. Ledger-owned publications retain precedence over legacy entries;
/// among equally-provenanced candidates the newest publication wins.
pub fn resolve_live_pr_for_slice(
    heads: &[PublishedHead],
    slice_id: &str,
    live_pr_numbers: &HashSet<u64>,
) -> LivePrResolution {
    resolve_live_pr_for_slice_with_abandonments(heads, slice_id, live_pr_numbers, &[])
}

/// Resolve a live PR while excluding publications whose durable attempt was
/// explicitly abandoned. Replayed abandonment events are harmless because
/// the matching projection is set-like.
pub fn resolve_live_pr_for_slice_with_abandonments(
    heads: &[PublishedHead],
    slice_id: &str,
    live_pr_numbers: &HashSet<u64>,
    abandoned_attempts: &[AbandonedAttempt],
) -> LivePrResolution {
    let history = publication_history_for_slice(heads, slice_id);
    if history.is_empty() {
        return LivePrResolution::NeverPublished;
    }
    let is_abandoned = |head: &PublishedHead| {
        abandoned_attempts.iter().any(|abandoned| {
            if abandoned
                .invocation_id
                .as_deref()
                .is_some_and(|invocation_id| head.invocation_id.as_deref() == Some(invocation_id))
            {
                return true;
            }
            if abandoned.attempt != 1 || head.invocation_id.is_some() {
                return false;
            }
            abandoned.pr_number.is_none_or(|pr| pr == head.pr_number)
                && abandoned
                    .head_sha
                    .as_deref()
                    .is_none_or(|sha| sha == head.head_sha)
        })
    };
    let matching = || {
        history
            .iter()
            .copied()
            .filter(|head| live_pr_numbers.contains(&head.pr_number) && !is_abandoned(head))
    };
    matching()
        .rfind(|head| head.provenance == PublicationProvenance::LedgerOwned)
        .or_else(|| matching().next_back())
        .map_or(LivePrResolution::AllAttemptsAbandoned, |head| {
            LivePrResolution::Live(head.pr_number)
        })
}

/// Persist a verified publication without allowing duplicate events to grow
/// the registry. Different SHAs remain durable so the watcher can reject an
/// old publication when Forgejo has already confirmed a newer head.
pub async fn publish_verified_head(
    project_dir: &Path,
    publication: PublishedHead,
) -> Result<PublicationDisposition> {
    publication.validate()?;
    let _guard = published_heads_lock().lock().await;
    let mut file = PublishedHeadsFile {
        schema_version: PUBLISHED_HEADS_SCHEMA_VERSION,
        heads: read_published_heads_locked(project_dir).await?,
    };
    publish_verified_head_locked(project_dir, &mut file, publication).await
}

/// Register an already proven descendant head.
///
/// The caller proved identity and ancestry against `predecessor_head`. This
/// re-checks the newest ledger-owned record under the registry lock, so a
/// concurrent publication that landed between the read and the write cannot be
/// silently bypassed by a rewrite relative to an older record.
pub async fn register_descendant_publication(
    project_dir: &Path,
    publication: PublishedHead,
    predecessor_head: &str,
) -> Result<PublicationDisposition> {
    publication.validate()?;
    let _guard = published_heads_lock().lock().await;
    let mut file = PublishedHeadsFile {
        schema_version: PUBLISHED_HEADS_SCHEMA_VERSION,
        heads: read_published_heads_locked(project_dir).await?,
    };
    if file.heads.iter().any(|existing| {
        existing.matches_current(
            publication.pr_number,
            publication.head_branch.as_str(),
            publication.base_branch.as_str(),
            publication.head_sha.as_str(),
        )
    }) {
        return Ok(PublicationDisposition::Duplicate);
    }
    let newest = file
        .heads
        .iter()
        .rev()
        .find(|head| {
            head.provenance == PublicationProvenance::LedgerOwned
                && head.pr_number == publication.pr_number
                && head.head_branch == publication.head_branch
                && head.base_branch == publication.base_branch
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "descendant publication for PR #{} has no ledger-owned predecessor",
                publication.pr_number
            )
        })?;
    if newest.head_sha != predecessor_head {
        anyhow::bail!(
            "publication head for PR #{} advanced during descendant proof",
            publication.pr_number
        );
    }
    publish_verified_head_locked(project_dir, &mut file, publication).await
}

async fn publish_verified_head_locked(
    project_dir: &Path,
    file: &mut PublishedHeadsFile,
    mut publication: PublishedHead,
) -> Result<PublicationDisposition> {
    if file.heads.iter().any(|existing| {
        existing.pr_number == publication.pr_number
            && (existing.head_branch != publication.head_branch
                || existing.base_branch != publication.base_branch)
    }) {
        anyhow::bail!(
            "verified publication changes branch ownership for PR #{}",
            publication.pr_number
        );
    }

    inherit_publication_invocation_lineage(&file.heads, &mut publication)?;

    if file.heads.iter().any(|existing| existing == &publication) {
        return Ok(PublicationDisposition::Duplicate);
    }

    let disposition = if let Some(index) = file.heads.iter().position(|existing| {
        existing.matches_current(
            publication.pr_number,
            publication.head_branch.as_str(),
            publication.base_branch.as_str(),
            publication.head_sha.as_str(),
        )
    }) {
        if file.heads[index].provenance == PublicationProvenance::LedgerOwned
            && publication.provenance == PublicationProvenance::Legacy
        {
            return Ok(PublicationDisposition::Duplicate);
        }
        file.heads[index] = publication;
        PublicationDisposition::Replaced
    } else {
        file.heads.push(publication);
        PublicationDisposition::Added
    };
    write_published_heads_locked(project_dir, file).await?;
    Ok(disposition)
}

fn inherit_publication_invocation_lineage(
    heads: &[PublishedHead],
    publication: &mut PublishedHead,
) -> Result<()> {
    if publication.provenance != PublicationProvenance::LedgerOwned {
        return Ok(());
    }
    let same_pr = ledger_owned_publications_for_pr(heads, publication)?;
    let Some(invocation_id) = publication.invocation_id.as_deref() else {
        anyhow::bail!("ledger-owned publication is missing its invocation ID");
    };
    let predecessor = find_publication_predecessor(&same_pr, publication, invocation_id);
    let Some(predecessor) = predecessor else {
        if !same_pr.is_empty() {
            anyhow::bail!(
                "verified publication invocation is outside the durable owner lineage for PR #{}",
                publication.pr_number
            );
        }
        return Ok(());
    };

    publication.invocation_id = predecessor.invocation_id.clone();
    publication.invocation_trigger = predecessor.invocation_trigger.clone();
    publication.invocation_runtime = predecessor.invocation_runtime.clone();
    publication.invocation_succession = predecessor.invocation_succession.clone();
    Ok(())
}

fn ledger_owned_publications_for_pr<'a>(
    heads: &'a [PublishedHead],
    publication: &PublishedHead,
) -> Result<Vec<&'a PublishedHead>> {
    let same_pr = heads
        .iter()
        .filter(|head| {
            head.pr_number == publication.pr_number
                && head.provenance == PublicationProvenance::LedgerOwned
        })
        .collect::<Vec<_>>();
    for existing in &same_pr {
        if existing.author_agent != publication.author_agent
            || existing.slice_id != publication.slice_id
        {
            anyhow::bail!(
                "verified publication changes owner identity for PR #{}",
                publication.pr_number
            );
        }
    }
    Ok(same_pr)
}

fn find_publication_predecessor<'a>(
    same_pr: &[&'a PublishedHead],
    publication: &PublishedHead,
    invocation_id: &str,
) -> Option<&'a PublishedHead> {
    same_pr
        .iter()
        .copied()
        .filter(|existing| {
            existing.head_branch == publication.head_branch
                && existing.base_branch == publication.base_branch
                && (existing.invocation_id.as_deref() == Some(invocation_id)
                    || invocation_succession_reaches_current(existing, invocation_id))
        })
        .max_by_key(|existing| existing.invocation_succession.len())
}

/// Remove publication records for PRs that were explicitly destroyed by a
/// confirmed session recreation. The operation is idempotent and preserves
/// every unrelated publication record.
pub async fn remove_published_heads_for_prs(
    project_dir: &Path,
    pr_numbers: &HashSet<u64>,
) -> Result<usize> {
    if pr_numbers.is_empty() {
        return Ok(0);
    }
    let _guard = published_heads_lock().lock().await;
    let mut file = PublishedHeadsFile {
        schema_version: PUBLISHED_HEADS_SCHEMA_VERSION,
        heads: read_published_heads_locked(project_dir).await?,
    };
    let before = file.heads.len();
    file.heads
        .retain(|head| !pr_numbers.contains(&head.pr_number));
    let removed = before.saturating_sub(file.heads.len());
    if removed > 0 {
        write_published_heads_locked(project_dir, &file).await?;
    }
    Ok(removed)
}

async fn write_published_heads_locked(project_dir: &Path, file: &PublishedHeadsFile) -> Result<()> {
    let path = published_heads_path(project_dir);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temporary = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(file)?;
    if let Err(error) = tokio::fs::write(&temporary, bytes).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error).with_context(|| format!("failed to write {}", temporary.display()));
    }
    if let Err(error) = tokio::fs::rename(&temporary, &path).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error).with_context(|| format!("failed to replace {}", path.display()));
    }
    Ok(())
}

/// Adopt a ledger-owned publication when a same-owner invocation is recreated.
///
/// Every identity dimension other than invocation ID must match exactly. When
/// supplied, PR and head coordinates further scope a direct `resume_pr`.
/// The operation is append-only and idempotent: repeated startup reconciliation
/// never creates duplicate succession records or changes the original
/// publication invocation.
pub async fn adopt_publication_for_invocation(
    project_dir: &Path,
    request: PublicationAdoptionRequest<'_>,
) -> Result<Vec<PublicationAdoption>> {
    let PublicationAdoptionRequest {
        agent_name,
        head_branch,
        base_branch,
        slice_id,
        pr_number,
        head_sha,
        from_invocation_id,
        to_invocation_id,
    } = request;
    if agent_name.trim().is_empty()
        || head_branch.trim().is_empty()
        || base_branch.trim().is_empty()
        || slice_id.trim().is_empty()
        || from_invocation_id.trim().is_empty()
        || to_invocation_id.trim().is_empty()
        || pr_number == Some(0)
        || head_sha.is_some_and(|value| value.trim().is_empty())
    {
        return Ok(Vec::new());
    }
    if from_invocation_id == to_invocation_id {
        return Ok(Vec::new());
    }
    let _guard = published_heads_lock().lock().await;
    let mut file = PublishedHeadsFile {
        schema_version: PUBLISHED_HEADS_SCHEMA_VERSION,
        heads: read_published_heads_locked(project_dir).await?,
    };
    let recorded_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut adoptions = Vec::new();
    for head in &mut file.heads {
        if head.provenance != PublicationProvenance::LedgerOwned
            || head.author_agent.as_deref() != Some(agent_name)
            || head.head_branch != head_branch
            || head.base_branch != base_branch
            || head.slice_id.as_deref() != Some(slice_id)
            || pr_number.is_some_and(|expected| head.pr_number != expected)
            || head_sha.is_some_and(|expected| head.head_sha != expected)
        {
            continue;
        }
        let Some(original_invocation_id) = head.invocation_id.as_deref() else {
            continue;
        };
        // Resumes can themselves be resumed. Accept only a previous invocation
        // already reachable from the original publisher, then keep the registry's
        // succession table as a fan-out from that stable provenance root.
        if !invocation_succession_reaches_current(head, from_invocation_id)
            || invocation_succession_reaches_current(head, to_invocation_id)
        {
            continue;
        }
        if head.invocation_succession.iter().any(|succession| {
            succession.from_invocation_id == original_invocation_id
                && succession.to_invocation_id == to_invocation_id
        }) {
            continue;
        }
        let succession = InvocationSuccession {
            from_invocation_id: original_invocation_id.to_string(),
            to_invocation_id: to_invocation_id.to_string(),
            reason: SuccessionReason::SessionRecreate,
            recorded_at,
        };
        head.invocation_succession.push(succession.clone());
        adoptions.push(PublicationAdoption {
            pr_number: head.pr_number,
            succession,
        });
    }
    if !adoptions.is_empty() {
        write_published_heads_locked(project_dir, &file).await?;
    }
    Ok(adoptions)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    #[default]
    Open,
    Merged,
    Closed,
    Stuck,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ForgejoReviewState {
    #[default]
    PendingReview,
    Commented,
    ChangesRequested,
    Approved,
}

/// Durable lifecycle for one reviewer process attempt.
///
/// The attempt is scoped to the existing PR owner and is never a workflow
/// owner.  Its PR/SHA/round tuple is the identity used to reject duplicate
/// spawns and stale verdicts across watcher restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerAttemptPhase {
    #[default]
    Claimed,
    Running,
    Failed,
    Approved,
    ChangesRequested,
    Commented,
    Disposed,
    Stuck,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReviewerAttempt {
    pub pr_number: u64,
    pub head_sha: String,
    pub round: u32,
    pub attempt_id: String,
    #[serde(default)]
    pub phase: ReviewerAttemptPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingInfo>,
    pub claimed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrEntry {
    pub number: u64,
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub author_agent: String,
    pub author_role: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub state: PrState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_review_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub approved_at_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reviewer_birth_branch: Option<String>,
    #[serde(default)]
    pub rounds: u32,
    #[serde(default)]
    pub stuck: bool,
    #[serde(default)]
    pub needs_human_review: bool,
    #[serde(default)]
    pub merge_blocked_on_ci: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub chainlink_issue_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrRegistry {
    pub prs: HashMap<u64, PrEntry>,
    #[serde(default = "default_next_number")]
    pub next_number: u64,
}

fn default_next_number() -> u64 {
    1
}

impl Default for PrRegistry {
    fn default() -> Self {
        Self {
            prs: HashMap::new(),
            next_number: 1,
        }
    }
}

impl PrRegistry {
    pub fn find_by_branch(&self, head_branch: &BranchName) -> Option<&PrEntry> {
        let branch_str = head_branch.as_str();
        self.prs.values().find(|pr| pr.head_branch == branch_str)
    }

    pub fn reviewer_for_pr(
        &self,
        pr_number: u64,
    ) -> Option<(BranchName, crate::services::agent_control::AgentType)> {
        let entry = self.prs.get(&pr_number)?;
        let birth_branch = entry.reviewer_birth_branch.as_ref()?;
        let agent_name = entry.reviewer_agent.as_ref()?;
        let agent_type = crate::services::agent_control::AgentType::from_dir_name(agent_name);
        Some((
            BranchName::try_from_str(birth_branch.as_str())
                .expect("validated string input is non-empty"),
            agent_type,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publication(sha: &str) -> PublishedHead {
        PublishedHead {
            pr_number: 42,
            head_branch: "main.feature-codex".to_string(),
            base_branch: "main".to_string(),
            head_sha: sha.to_string(),
            author_agent: Some("feature-codex".to_string()),
            author_role: Some("dev".to_string()),
            provenance: PublicationProvenance::Legacy,
            slice_id: None,
            invocation_id: Some("invocation-1".to_string()),
            invocation_trigger: Some("resume_pr".to_string()),
            invocation_runtime: Some("codex".to_string()),
            invocation_succession: Vec::new(),
        }
    }

    #[test]
    fn invocation_succession_fanout_reaches_current_and_rejects_other_graphs() {
        let mut head = publication("sha-1");
        head.invocation_succession = [
            "invocation-2",
            "invocation-3",
            "invocation-4",
            "invocation-5",
        ]
        .into_iter()
        .map(|to_invocation_id| InvocationSuccession {
            from_invocation_id: "invocation-1".to_string(),
            to_invocation_id: to_invocation_id.to_string(),
            reason: SuccessionReason::SessionRecreate,
            recorded_at: 1,
        })
        .collect();
        head.invocation_succession.extend([
            InvocationSuccession {
                from_invocation_id: "invocation-2".to_string(),
                to_invocation_id: "cycle-a".to_string(),
                reason: SuccessionReason::SessionRecreate,
                recorded_at: 2,
            },
            InvocationSuccession {
                from_invocation_id: "cycle-a".to_string(),
                to_invocation_id: "cycle-b".to_string(),
                reason: SuccessionReason::SessionRecreate,
                recorded_at: 3,
            },
            InvocationSuccession {
                from_invocation_id: "cycle-b".to_string(),
                to_invocation_id: "cycle-a".to_string(),
                reason: SuccessionReason::SessionRecreate,
                recorded_at: 4,
            },
            InvocationSuccession {
                from_invocation_id: "unrelated-root".to_string(),
                to_invocation_id: "invocation-unrelated".to_string(),
                reason: SuccessionReason::SessionRecreate,
                recorded_at: 5,
            },
        ]);

        assert!(invocation_succession_reaches_current(&head, "invocation-5"));
        assert!(!invocation_succession_reaches_current(
            &head,
            "invocation-unrelated"
        ));
        assert!(!invocation_succession_reaches_current(&head, "not-present"));
    }

    #[test]
    fn publication_ownership_verdict_covers_shared_refusal_cases() {
        let mut publication = publication("sha-1");
        publication.provenance = PublicationProvenance::LedgerOwned;
        publication.slice_id = Some("slice-a".to_string());
        let valid = verify_publication_ownership(
            &publication,
            Some("feature-codex"),
            Some("main.feature-codex"),
            Some("main"),
            Some("slice-a"),
            Some("invocation-1"),
        );
        assert!(valid.is_ok());

        assert!(matches!(
            verify_publication_ownership(
                &publication,
                Some("other-owner"),
                Some("main.feature-codex"),
                Some("main"),
                Some("slice-a"),
                Some("invocation-1"),
            ),
            Err(PublicationOwnershipError::OwnerMismatch { .. })
        ));
        assert!(matches!(
            verify_publication_ownership(
                &publication,
                Some("feature-codex"),
                Some("other-branch"),
                Some("main"),
                Some("slice-a"),
                Some("invocation-1"),
            ),
            Err(PublicationOwnershipError::BranchMismatch { .. })
        ));
        assert!(matches!(
            verify_publication_ownership(
                &publication,
                Some("feature-codex"),
                Some("main.feature-codex"),
                Some("main"),
                Some("other-slice"),
                Some("invocation-1"),
            ),
            Err(PublicationOwnershipError::SliceMismatch { .. })
        ));

        let mut missing_author = publication.clone();
        missing_author.author_agent = None;
        assert!(matches!(
            verify_publication_ownership(
                &missing_author,
                Some("feature-codex"),
                Some("main.feature-codex"),
                Some("main"),
                Some("slice-a"),
                Some("invocation-1"),
            ),
            Err(PublicationOwnershipError::MissingAuthor)
        ));

        let mut unrelated = publication;
        unrelated.invocation_succession.push(InvocationSuccession {
            from_invocation_id: "unrelated-root".to_string(),
            to_invocation_id: "invocation-unrelated".to_string(),
            reason: SuccessionReason::SessionRecreate,
            recorded_at: 1,
        });
        assert!(matches!(
            verify_publication_ownership(
                &unrelated,
                Some("feature-codex"),
                Some("main.feature-codex"),
                Some("main"),
                Some("slice-a"),
                Some("invocation-unrelated"),
            ),
            Err(PublicationOwnershipError::InvocationSuccessionMissing { .. })
        ));
    }

    #[tokio::test]
    async fn canonical_verifier_selects_registry_head_resolves_identity_and_follows_succession() {
        use crate::services::agent_control::{AgentType, InvocationTrigger, Topology};
        use crate::services::agent_resolver::AgentIdentityRecord;

        let directory = tempfile::tempdir().unwrap();
        let resolver = AgentResolver::load(directory.path().to_path_buf()).await;
        resolver
            .register(AgentIdentityRecord {
                agent_name: AgentName::try_from_str("leaf-codex").unwrap(),
                slug: crate::domain::Slug::try_from_str("feature-codex").unwrap(),
                agent_type: AgentType::Codex,
                birth_branch: crate::domain::BirthBranch::try_from_str("main.feature-codex")
                    .unwrap(),
                parent_branch: crate::domain::BirthBranch::try_from_str("main").unwrap(),
                working_dir: PathBuf::from(".exo/worktrees/leaf-codex"),
                display_name: "leaf-codex".to_string(),
                topology: Topology::WorktreePerAgent,
                model: None,
                effort: None,
                role_route: None,
                ledger_owned: true,
                slice_id: Some("slice-a".to_string()),
            })
            .await
            .unwrap();
        let agent_dir = directory.path().join(".exo/agents/leaf-codex");
        let record = crate::services::agent_control::start_invocation(
            &agent_dir,
            AgentType::Codex,
            InvocationTrigger::Spawn,
            RoutingInfo::window(crate::services::tmux_ipc::WindowId::parse("@42").unwrap()),
            Some(43),
            Some("head-current".to_string()),
        )
        .await
        .unwrap();
        let mut invocation = serde_json::to_value(record).unwrap();
        invocation["invocation_id"] = serde_json::json!("invocation-current");
        tokio::fs::write(
            agent_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&invocation).unwrap(),
        )
        .await
        .unwrap();

        let mut old = publication("head-old");
        old.pr_number = 43;
        old.author_agent = Some("leaf-codex".to_string());
        old.provenance = PublicationProvenance::LedgerOwned;
        old.slice_id = Some("slice-a".to_string());
        old.invocation_id = Some("invocation-original".to_string());
        publish_verified_head(directory.path(), old).await.unwrap();
        adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "leaf-codex",
                head_branch: "main.feature-codex",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(43),
                head_sha: Some("head-old"),
                from_invocation_id: "invocation-original",
                to_invocation_id: "invocation-current",
            },
        )
        .await
        .unwrap();

        let mut current = publication("head-current");
        current.pr_number = 43;
        current.author_agent = Some("leaf-codex".to_string());
        current.provenance = PublicationProvenance::LedgerOwned;
        current.slice_id = Some("slice-a".to_string());
        current.invocation_id = Some("invocation-current".to_string());
        publish_verified_head(directory.path(), current)
            .await
            .unwrap();

        verify_current_publication_ownership(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            "head-current",
        )
        .await
        .unwrap();
    }

    fn publication_git(project_dir: &Path, arguments: &[&str]) -> String {
        let output = exomonad_test_support::run_fixture_git_command(project_dir, arguments)
            .unwrap_or_else(|error| panic!("git {arguments:?} failed: {error}"));
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    async fn descendant_publication_fixture(
        identity_slice: &str,
        current_invocation_id: &str,
    ) -> (tempfile::TempDir, String, String, AgentResolver) {
        use crate::services::agent_control::{AgentType, InvocationTrigger, Topology};
        use crate::services::agent_resolver::AgentIdentityRecord;

        let directory = tempfile::tempdir().unwrap();
        let project_dir = directory.path();
        exomonad_test_support::init_fixture_git_repository(project_dir)
            .expect("fixture Git repository initializes");
        publication_git(project_dir, &["config", "user.name", "Publication Test"]);
        publication_git(
            project_dir,
            &["config", "user.email", "publication@example.invalid"],
        );
        std::fs::write(project_dir.join("work.txt"), "old\n").unwrap();
        publication_git(project_dir, &["add", "work.txt"]);
        publication_git(project_dir, &["commit", "-m", "old"]);
        let old_head = publication_git(project_dir, &["rev-parse", "HEAD"]);
        std::fs::write(project_dir.join("work.txt"), "repaired\n").unwrap();
        publication_git(project_dir, &["add", "work.txt"]);
        publication_git(project_dir, &["commit", "-m", "repair"]);
        let repair_head = publication_git(project_dir, &["rev-parse", "HEAD"]);

        let resolver = AgentResolver::load(project_dir.to_path_buf()).await;
        resolver
            .register(AgentIdentityRecord {
                agent_name: AgentName::try_from_str("leaf-codex").unwrap(),
                slug: crate::domain::Slug::try_from_str("feature-codex").unwrap(),
                agent_type: AgentType::Codex,
                birth_branch: crate::domain::BirthBranch::try_from_str("main.feature-codex")
                    .unwrap(),
                parent_branch: crate::domain::BirthBranch::try_from_str("main").unwrap(),
                working_dir: PathBuf::from(".exo/worktrees/leaf-codex"),
                display_name: "leaf-codex".to_string(),
                topology: Topology::WorktreePerAgent,
                model: None,
                effort: None,
                role_route: None,
                ledger_owned: true,
                slice_id: Some(identity_slice.to_string()),
            })
            .await
            .unwrap();
        let agent_dir = project_dir.join(".exo/agents/leaf-codex");
        let record = crate::services::agent_control::start_invocation(
            &agent_dir,
            AgentType::Codex,
            InvocationTrigger::Spawn,
            RoutingInfo::window(crate::services::tmux_ipc::WindowId::parse("@42").unwrap()),
            Some(43),
            Some(old_head.clone()),
        )
        .await
        .unwrap();
        let mut invocation = serde_json::to_value(record).unwrap();
        invocation["invocation_id"] = serde_json::json!(current_invocation_id);
        tokio::fs::write(
            agent_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&invocation).unwrap(),
        )
        .await
        .unwrap();
        (directory, old_head, repair_head, resolver)
    }

    async fn publish_old_ledger_head(project_dir: &Path, head_sha: &str) {
        let mut publication = publication(head_sha);
        publication.pr_number = 43;
        publication.author_agent = Some("leaf-codex".to_string());
        publication.provenance = PublicationProvenance::LedgerOwned;
        publication.slice_id = Some("slice-a".to_string());
        publication.invocation_id = Some("invocation-1".to_string());
        publish_verified_head(project_dir, publication)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn descendant_repair_head_is_registered_with_owner_provenance() {
        let (directory, old_head, repair_head, resolver) =
            descendant_publication_fixture("slice-a", "invocation-1").await;
        publish_old_ledger_head(directory.path(), &old_head).await;

        let verified = verified_current_publication(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &repair_head,
        )
        .await
        .unwrap();
        assert_eq!(verified.owner, "leaf-codex");
        assert_eq!(verified.publication.head_sha, repair_head);
        assert_eq!(
            verified.publication.invocation_id.as_deref(),
            Some("invocation-1")
        );

        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads.len(), 2);
        assert!(heads.iter().any(|head| head.head_sha == old_head));
        assert!(heads.iter().any(|head| head.head_sha == repair_head));

        verify_current_publication_ownership(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &repair_head,
        )
        .await
        .unwrap();

        let verified_again = verified_current_publication(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &repair_head,
        )
        .await
        .unwrap();
        assert_eq!(verified_again.publication.head_sha, repair_head);
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn descendant_repair_head_preserves_recorded_succession_provenance() {
        let (directory, old_head, repair_head, resolver) =
            descendant_publication_fixture("slice-a", "invocation-2").await;
        let mut old = publication(&old_head);
        old.pr_number = 43;
        old.author_agent = Some("leaf-codex".to_string());
        old.provenance = PublicationProvenance::LedgerOwned;
        old.slice_id = Some("slice-a".to_string());
        old.invocation_id = Some("invocation-1".to_string());
        old.invocation_succession.push(InvocationSuccession {
            from_invocation_id: "invocation-1".to_string(),
            to_invocation_id: "invocation-2".to_string(),
            reason: SuccessionReason::SessionRecreate,
            recorded_at: 1,
        });
        publish_verified_head(directory.path(), old).await.unwrap();

        let verified = verified_current_publication(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &repair_head,
        )
        .await
        .unwrap();
        assert_eq!(verified.owner, "leaf-codex");
        let heads = read_published_heads(directory.path()).await.unwrap();
        let registered = heads
            .iter()
            .find(|head| head.head_sha == repair_head)
            .expect("repair head is registered");
        assert_eq!(registered.invocation_id.as_deref(), Some("invocation-1"));
        assert!(registered
            .invocation_succession
            .iter()
            .any(|succession| succession.to_invocation_id == "invocation-2"));
    }

    #[tokio::test]
    async fn descendant_head_with_mismatched_owner_slice_is_refused() {
        let (directory, old_head, repair_head, resolver) =
            descendant_publication_fixture("slice-other", "invocation-1").await;
        publish_old_ledger_head(directory.path(), &old_head).await;

        let error = verified_current_publication(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &repair_head,
        )
        .await
        .expect_err("a descendant head owned by another slice must not verify");
        assert!(error
            .to_string()
            .contains("conflicts with registered slice"));
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn rewrite_relative_to_the_newest_publication_is_refused() {
        let (directory, old_head, repair_head, resolver) =
            descendant_publication_fixture("slice-a", "invocation-1").await;
        publish_old_ledger_head(directory.path(), &old_head).await;
        let mut repaired = publication(&repair_head);
        repaired.pr_number = 43;
        repaired.author_agent = Some("leaf-codex".to_string());
        repaired.provenance = PublicationProvenance::LedgerOwned;
        repaired.slice_id = Some("slice-a".to_string());
        repaired.invocation_id = Some("invocation-1".to_string());
        publish_verified_head(directory.path(), repaired)
            .await
            .unwrap();

        publication_git(directory.path(), &["checkout", &old_head]);
        std::fs::write(directory.path().join("other.txt"), "rewrite\n").unwrap();
        publication_git(directory.path(), &["add", "other.txt"]);
        publication_git(directory.path(), &["commit", "-m", "rewrite from old head"]);
        let rewritten = publication_git(directory.path(), &["rev-parse", "HEAD"]);

        let error = verified_current_publication(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &rewritten,
        )
        .await
        .expect_err("a rewrite relative to the newest published head must not verify");
        assert!(error
            .to_string()
            .contains("no verified publication matches"));
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn descendant_registration_refuses_when_the_newest_predecessor_moved() {
        let directory = tempfile::tempdir().unwrap();
        publish_old_ledger_head(directory.path(), "head-a").await;
        publish_old_ledger_head(directory.path(), "head-b").await;
        let mut descendant = publication("head-c");
        descendant.pr_number = 43;
        descendant.author_agent = Some("leaf-codex".to_string());
        descendant.provenance = PublicationProvenance::LedgerOwned;
        descendant.slice_id = Some("slice-a".to_string());
        descendant.invocation_id = Some("invocation-1".to_string());

        let error = register_descendant_publication(directory.path(), descendant, "head-a")
            .await
            .expect_err("the newest registered head is not the proven predecessor");
        assert!(error
            .to_string()
            .contains("advanced during descendant proof"));
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn divergent_head_is_not_registered() {
        let (directory, old_head, _repair_head, resolver) =
            descendant_publication_fixture("slice-a", "invocation-1").await;
        publish_old_ledger_head(directory.path(), &old_head).await;
        let tree = publication_git(
            directory.path(),
            &["rev-parse", &format!("{old_head}^{{tree}}")],
        );
        let divergent =
            publication_git(directory.path(), &["commit-tree", &tree, "-m", "divergent"]);

        let error = verified_current_publication(
            directory.path(),
            &resolver,
            43,
            "main.feature-codex",
            "main",
            &divergent,
        )
        .await
        .expect_err("a rewritten non-descendant head must not verify");
        assert!(error
            .to_string()
            .contains("no verified publication matches"));
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn duplicate_publication_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let first = publication("sha-1");

        assert_eq!(
            publish_verified_head(directory.path(), first.clone())
                .await
                .unwrap(),
            PublicationDisposition::Added
        );
        assert_eq!(
            publish_verified_head(directory.path(), first)
                .await
                .unwrap(),
            PublicationDisposition::Duplicate
        );
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn removing_destroyed_pr_publications_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        publish_verified_head(directory.path(), publication("sha-1"))
            .await
            .unwrap();
        let numbers = HashSet::from([42_u64]);
        assert_eq!(
            remove_published_heads_for_prs(directory.path(), &numbers)
                .await
                .unwrap(),
            1
        );
        assert!(read_published_heads(directory.path())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            remove_published_heads_for_prs(directory.path(), &numbers)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn newer_head_is_retained_without_overwriting_publication_history() {
        let directory = tempfile::tempdir().unwrap();

        publish_verified_head(directory.path(), publication("sha-1"))
            .await
            .unwrap();
        publish_verified_head(directory.path(), publication("sha-2"))
            .await
            .unwrap();

        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads.len(), 2);
        assert!(heads.iter().any(|head| head.matches_current(
            42,
            "main.feature-codex",
            "main",
            "sha-2"
        )));
        assert!(!heads[0].matches_current(42, "main.feature-codex", "main", "sha-2"));
    }

    #[tokio::test]
    async fn same_head_publication_upgrades_legacy_authority() {
        let directory = tempfile::tempdir().unwrap();
        publish_verified_head(directory.path(), publication("sha-1"))
            .await
            .unwrap();

        let mut authoritative = publication("sha-1");
        authoritative.provenance = PublicationProvenance::LedgerOwned;
        authoritative.slice_id = Some("slice-a".to_string());
        assert_eq!(
            publish_verified_head(directory.path(), authoritative)
                .await
                .unwrap(),
            PublicationDisposition::Replaced
        );

        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].provenance, PublicationProvenance::LedgerOwned);
        assert_eq!(heads[0].slice_id.as_deref(), Some("slice-a"));
    }

    #[tokio::test]
    async fn legacy_publication_cannot_shadow_ledger_owned_head() {
        let directory = tempfile::tempdir().unwrap();
        let mut authoritative = publication("sha-1");
        authoritative.provenance = PublicationProvenance::LedgerOwned;
        authoritative.slice_id = Some("slice-a".to_string());
        publish_verified_head(directory.path(), authoritative)
            .await
            .unwrap();

        assert_eq!(
            publish_verified_head(directory.path(), publication("sha-1"))
                .await
                .unwrap(),
            PublicationDisposition::Duplicate
        );
        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].provenance, PublicationProvenance::LedgerOwned);
    }

    #[test]
    fn stale_sha_does_not_match_the_current_forgejo_head() {
        let old = publication("sha-old");

        assert!(!old.matches_current(42, "main.feature-codex", "main", "sha-new"));
        assert!(old.matches_current(42, "main.feature-codex", "main", "sha-old"));
    }

    #[test]
    fn ledger_owned_publication_requires_slice_and_invocation() {
        let mut ledger_owned = publication("sha-1");
        ledger_owned.provenance = PublicationProvenance::LedgerOwned;
        assert!(ledger_owned
            .validate()
            .unwrap_err()
            .to_string()
            .contains("slice_id"));

        ledger_owned.slice_id = Some("slice-a".to_string());
        ledger_owned.invocation_id = None;
        assert!(ledger_owned
            .validate()
            .unwrap_err()
            .to_string()
            .contains("invocation_id"));
    }

    #[tokio::test]
    async fn legacy_registry_entries_are_explicitly_migrated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".exo").join(PUBLISHED_HEADS_FILENAME);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &path,
            br#"{"heads":[{"pr_number":42,"head_branch":"main.feature-codex","base_branch":"main","head_sha":"sha-1","author_agent":"feature-codex","author_role":"dev","provenance":"ledger_owned"}]}"#,
        )
        .await
        .unwrap();

        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads[0].provenance, PublicationProvenance::Legacy);
        assert!(heads[0].slice_id.is_none());
    }

    #[tokio::test]
    async fn new_registry_entries_persist_explicit_provenance() {
        let directory = tempfile::tempdir().unwrap();
        let mut publication = publication("sha-1");
        publication.provenance = PublicationProvenance::LedgerOwned;
        publication.slice_id = Some("slice-a".to_string());

        publish_verified_head(directory.path(), publication)
            .await
            .unwrap();
        let document: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(directory.path().join(".exo").join(PUBLISHED_HEADS_FILENAME))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(document["schema_version"], PUBLISHED_HEADS_SCHEMA_VERSION);
        assert_eq!(document["heads"][0]["provenance"], "ledger_owned");
    }

    #[tokio::test]
    async fn publication_adoption_is_identity_bound_and_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let mut publication = publication("sha-1");
        publication.provenance = PublicationProvenance::LedgerOwned;
        publication.slice_id = Some("slice-a".to_string());
        publish_verified_head(directory.path(), publication)
            .await
            .unwrap();

        let adoptions = adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "feature-codex",
                head_branch: "main.feature-codex",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(42),
                head_sha: Some("sha-1"),
                from_invocation_id: "invocation-1",
                to_invocation_id: "invocation-2",
            },
        )
        .await
        .unwrap();
        assert_eq!(adoptions.len(), 1);
        assert_eq!(
            adoptions[0].succession.reason,
            SuccessionReason::SessionRecreate
        );
        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads[0].invocation_id.as_deref(), Some("invocation-1"));
        assert_eq!(heads[0].invocation_succession.len(), 1);

        assert!(adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "feature-codex",
                head_branch: "main.other-branch",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(42),
                head_sha: Some("sha-1"),
                from_invocation_id: "invocation-1",
                to_invocation_id: "invocation-3",
            },
        )
        .await
        .unwrap()
        .is_empty());
        assert!(adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "feature-codex",
                head_branch: "main.feature-codex",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(41),
                head_sha: Some("sha-1"),
                from_invocation_id: "invocation-1",
                to_invocation_id: "invocation-2",
            },
        )
        .await
        .unwrap()
        .is_empty());
        assert!(adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "feature-codex",
                head_branch: "main.feature-codex",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(42),
                head_sha: Some("stale-sha"),
                from_invocation_id: "invocation-1",
                to_invocation_id: "invocation-3",
            },
        )
        .await
        .unwrap()
        .is_empty());
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap()[0]
                .invocation_succession
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn publication_adoption_continues_from_a_reachable_successor() {
        let directory = tempfile::tempdir().unwrap();
        let mut publication = publication("sha-1");
        publication.provenance = PublicationProvenance::LedgerOwned;
        publication.slice_id = Some("slice-a".to_string());
        publish_verified_head(directory.path(), publication)
            .await
            .unwrap();

        assert_eq!(
            adopt_publication_for_invocation(
                directory.path(),
                PublicationAdoptionRequest {
                    agent_name: "feature-codex",
                    head_branch: "main.feature-codex",
                    base_branch: "main",
                    slice_id: "slice-a",
                    pr_number: Some(42),
                    head_sha: Some("sha-1"),
                    from_invocation_id: "invocation-1",
                    to_invocation_id: "invocation-2",
                },
            )
            .await
            .unwrap()
            .len(),
            1
        );
        let adoptions = adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "feature-codex",
                head_branch: "main.feature-codex",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(42),
                head_sha: Some("sha-1"),
                from_invocation_id: "invocation-2",
                to_invocation_id: "invocation-3",
            },
        )
        .await
        .unwrap();
        assert_eq!(adoptions.len(), 1);
        assert_eq!(adoptions[0].succession.from_invocation_id, "invocation-1");
        let heads = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads[0].invocation_id.as_deref(), Some("invocation-1"));
        assert_eq!(heads[0].invocation_succession.len(), 2);
        assert!(invocation_succession_reaches_current(
            &heads[0],
            "invocation-3"
        ));

        assert!(adopt_publication_for_invocation(
            directory.path(),
            PublicationAdoptionRequest {
                agent_name: "feature-codex",
                head_branch: "main.feature-codex",
                base_branch: "main",
                slice_id: "slice-a",
                pr_number: Some(42),
                head_sha: Some("sha-1"),
                from_invocation_id: "invocation-2",
                to_invocation_id: "invocation-3",
            },
        )
        .await
        .unwrap()
        .is_empty());
        assert_eq!(
            read_published_heads(directory.path()).await.unwrap()[0]
                .invocation_succession
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn resumed_publication_update_preserves_owner_lineage_and_rejects_unrelated_invocation() {
        let directory = tempfile::tempdir().unwrap();
        let mut original = publication("sha-1");
        original.provenance = PublicationProvenance::LedgerOwned;
        original.slice_id = Some("slice-a".to_string());
        publish_verified_head(directory.path(), original)
            .await
            .unwrap();

        assert_eq!(
            adopt_publication_for_invocation(
                directory.path(),
                PublicationAdoptionRequest {
                    agent_name: "feature-codex",
                    head_branch: "main.feature-codex",
                    base_branch: "main",
                    slice_id: "slice-a",
                    pr_number: Some(42),
                    head_sha: Some("sha-1"),
                    from_invocation_id: "invocation-1",
                    to_invocation_id: "invocation-2",
                },
            )
            .await
            .unwrap()
            .len(),
            1
        );

        let mut resumed = publication("sha-2");
        resumed.provenance = PublicationProvenance::LedgerOwned;
        resumed.slice_id = Some("slice-a".to_string());
        resumed.invocation_id = Some("invocation-2".to_string());
        resumed.invocation_trigger = Some("resume_pr".to_string());
        assert_eq!(
            publish_verified_head(directory.path(), resumed.clone())
                .await
                .unwrap(),
            PublicationDisposition::Added
        );

        let heads = read_published_heads(directory.path()).await.unwrap();
        let current = heads
            .iter()
            .find(|head| head.head_sha == "sha-2")
            .expect("new PR head is retained");
        assert_eq!(current.invocation_id.as_deref(), Some("invocation-1"));
        assert_eq!(current.invocation_succession.len(), 1);
        assert!(invocation_succession_reaches_current(
            current,
            "invocation-2"
        ));
        verify_publication_ownership(
            current,
            Some("feature-codex"),
            Some("main.feature-codex"),
            Some("main"),
            Some("slice-a"),
            Some("invocation-2"),
        )
        .expect("the resumed invocation remains authorized");

        let mut unrelated = resumed;
        unrelated.head_sha = "sha-3".to_string();
        unrelated.invocation_id = Some("invocation-unrelated".to_string());
        assert!(publish_verified_head(directory.path(), unrelated)
            .await
            .is_err());
        let heads_after_rejection = read_published_heads(directory.path()).await.unwrap();
        assert_eq!(heads_after_rejection.len(), 2);
        assert!(heads_after_rejection
            .iter()
            .any(|head| head.head_sha == "sha-2"));
    }

    #[tokio::test]
    async fn missing_head_fields_cannot_be_published() {
        let directory = tempfile::tempdir().unwrap();
        let mut missing_sha = publication("sha-1");
        missing_sha.head_sha.clear();

        assert!(publish_verified_head(directory.path(), missing_sha)
            .await
            .is_err());
        assert!(!directory
            .path()
            .join(".exo")
            .join(PUBLISHED_HEADS_FILENAME)
            .exists());
    }

    #[test]
    fn publication_history_for_slice_keeps_terminal_publications() {
        let mut legacy = publication("sha-1");
        legacy.slice_id = Some("slice-a".to_string());
        legacy.provenance = PublicationProvenance::Legacy;

        let mut ledger_owned = publication("sha-2");
        ledger_owned.pr_number = 43;
        ledger_owned.slice_id = Some("slice-a".to_string());
        ledger_owned.provenance = PublicationProvenance::LedgerOwned;

        let heads = vec![legacy, ledger_owned];
        let history = publication_history_for_slice(&heads, "slice-a");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].pr_number, 42);
        assert_eq!(history[1].pr_number, 43);
    }

    #[test]
    fn live_resolver_preserves_ledger_owned_precedence() {
        let mut legacy = publication("sha-1");
        legacy.slice_id = Some("slice-a".to_string());
        legacy.provenance = PublicationProvenance::Legacy;

        let mut ledger_owned = publication("sha-2");
        ledger_owned.pr_number = 43;
        ledger_owned.slice_id = Some("slice-a".to_string());
        ledger_owned.provenance = PublicationProvenance::LedgerOwned;

        let heads = vec![legacy, ledger_owned];
        let live = [42, 43].into_iter().collect();
        assert_eq!(
            resolve_live_pr_for_slice(&heads, "slice-a", &live),
            LivePrResolution::Live(43)
        );
    }

    #[test]
    fn live_resolver_skips_terminal_publications() {
        let mut terminal = publication("sha-1");
        terminal.slice_id = Some("slice-a".to_string());
        let mut live = publication("sha-2");
        live.pr_number = 43;
        live.slice_id = Some("slice-a".to_string());

        let heads = vec![terminal, live];
        let live_numbers = [43].into_iter().collect();
        assert_eq!(
            resolve_live_pr_for_slice(&heads, "slice-a", &live_numbers),
            LivePrResolution::Live(43)
        );
    }

    #[test]
    fn live_resolver_classifies_absence() {
        let mut other = publication("sha-1");
        other.slice_id = Some("slice-b".to_string());

        let heads = vec![other];
        let none = HashSet::new();
        assert_eq!(
            resolve_live_pr_for_slice(&heads, "slice-a", &none),
            LivePrResolution::NeverPublished
        );
        assert_eq!(
            resolve_live_pr_for_slice(&heads, "slice-b", &none),
            LivePrResolution::AllAttemptsAbandoned
        );
        assert_eq!(
            resolve_live_pr_for_slice(&[], "slice-a", &none),
            LivePrResolution::NeverPublished
        );
    }

    #[test]
    fn abandoned_publication_is_excluded_but_retained_in_history() {
        let mut first = publication("sha-1");
        first.slice_id = Some("slice-a".to_string());
        first.invocation_id = Some("invocation-1".to_string());
        let mut second = publication("sha-2");
        second.pr_number = 43;
        second.slice_id = Some("slice-a".to_string());
        second.invocation_id = Some("invocation-2".to_string());

        let heads = vec![first, second];
        let abandoned = vec![AbandonedAttempt {
            attempt: 1,
            pr_number: Some(42),
            head_sha: Some("sha-1".to_string()),
            invocation_id: Some("invocation-1".to_string()),
        }];
        let live = [42, 43].into_iter().collect();

        assert_eq!(publication_history_for_slice(&heads, "slice-a").len(), 2);
        assert_eq!(
            resolve_live_pr_for_slice_with_abandonments(&heads, "slice-a", &live, &abandoned),
            LivePrResolution::Live(43)
        );
    }

    #[test]
    fn replayed_abandonment_is_idempotent() {
        let mut head = publication("sha-1");
        head.slice_id = Some("slice-a".to_string());
        head.invocation_id = Some("invocation-1".to_string());
        let heads = vec![head];
        let abandoned = AbandonedAttempt {
            attempt: 1,
            pr_number: Some(42),
            head_sha: Some("sha-1".to_string()),
            invocation_id: Some("invocation-1".to_string()),
        };
        let live = [42].into_iter().collect();

        assert_eq!(
            resolve_live_pr_for_slice_with_abandonments(
                &heads,
                "slice-a",
                &live,
                &[abandoned.clone(), abandoned]
            ),
            LivePrResolution::AllAttemptsAbandoned
        );
    }

    #[test]
    fn legacy_publication_uses_implicit_first_attempt() {
        let mut legacy = publication("sha-legacy");
        legacy.slice_id = Some("slice-a".to_string());
        legacy.invocation_id = None;
        let heads = vec![legacy];
        let live = [42].into_iter().collect();
        let abandoned = [AbandonedAttempt {
            attempt: 1,
            pr_number: Some(42),
            head_sha: Some("sha-legacy".to_string()),
            invocation_id: None,
        }];

        assert_eq!(
            resolve_live_pr_for_slice_with_abandonments(&heads, "slice-a", &live, &abandoned),
            LivePrResolution::AllAttemptsAbandoned
        );
    }
}
