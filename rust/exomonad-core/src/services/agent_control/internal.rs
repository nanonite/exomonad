use super::*;

use crate::services::pr_registry::{
    invocation_succession_reaches_current, read_published_heads, PublishedHead,
};

struct OrderedInvocationPlan {
    trigger: invocation::InvocationTrigger,
    recovery_lineage: Option<invocation::RecoveryInvocationLineage>,
    expected_live_invocation_id: Option<String>,
    pr_number: Option<u64>,
    head_sha: Option<String>,
}

fn ordered_provision_failure(
    kind: super::OrderedSubTLProvisionFailureKind,
    message: &'static str,
) -> anyhow::Error {
    anyhow::Error::new(super::OrderedSubTLProvisionFailure { kind, message })
}

/// A missing controller target is the one read outcome that legitimately has no
/// epoch to record. Every other `read_controller_target_for_routing` failure
/// means a target record exists but cannot be trusted, and must fail closed.
fn controller_target_is_missing(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

fn validate_prior_ordered_invocation(
    prior: &invocation::InvocationRecord,
    identity: &AgentIdentityRecord,
) -> anyhow::Result<()> {
    let matches_identity = prior.runtime == AgentType::Codex
        && prior.mode == invocation::InvocationMode::Interactive
        && matches!(
            prior.trigger,
            invocation::InvocationTrigger::Spawn
                | invocation::InvocationTrigger::ControllerRestart
                | invocation::InvocationTrigger::ResumePr
        )
        && prior.runtime_agent_id.as_deref() == Some(identity.agent_name.as_str())
        && prior.slice_id == identity.slice_id
        && prior.branch.as_deref() == Some(identity.birth_branch.as_str())
        && prior.worktree.as_deref() == Some(identity.working_dir.to_string_lossy().as_ref());
    if prior.invocation_id.trim().is_empty() || !matches_identity {
        return Err(ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
            "the prior controller invocation does not match the accepted child identity",
        ));
    }
    if prior.is_live() {
        return Ok(());
    }
    let terminal = matches!(
        prior.status,
        invocation::InvocationStatus::Exited
            | invocation::InvocationStatus::Failed
            | invocation::InvocationStatus::Killed
            | invocation::InvocationStatus::TimedOut
    ) && prior.ended_at.is_some();
    if !terminal {
        return Err(ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
            "the prior controller outcome is unresolved; reconcile its invocation before retrying",
        ));
    }
    Ok(())
}

fn ordered_invocation_history_exists(project_dir: &Path, agent_name: &str) -> anyhow::Result<bool> {
    let segments = project_dir.join(".exo/ledger/segments");
    if segments.is_dir() {
        let event_log = crate::services::EventLog::open(project_dir.join(".exo/events"))
            .map_err(|_| {
                ordered_provision_failure(
                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                    "controller invocation history is unavailable; inspect the durable lifecycle ledger",
                )
            })?;
        let records = event_log.ledger().read_events().map_err(|_| {
            ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "controller invocation history is unreadable; inspect the durable lifecycle ledger",
            )
        })?;
        if records.iter().any(|record| {
            record.event.agent_id.as_deref() == Some(agent_name)
                && record.event.event_type == "agent.invocation.started"
        }) {
            return Ok(true);
        }
    }

    let event_path = project_dir
        .join(".exo/events")
        .join(format!("{agent_name}.jsonl"));
    let contents = match std::fs::read_to_string(&event_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "controller invocation history is unreadable; inspect the durable lifecycle ledger",
            ));
        }
    };
    for line in contents.lines() {
        let event: serde_json::Value = serde_json::from_str(line).map_err(|_| {
            ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "controller invocation history is malformed; inspect the durable lifecycle ledger",
            )
        })?;
        if event.get("type").and_then(serde_json::Value::as_str) == Some("agent.invocation.started")
            && event.get("agent_id").and_then(serde_json::Value::as_str) == Some(agent_name)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn published_ordered_owner_heads<'a>(
    publications: &'a [PublishedHead],
    identity: &AgentIdentityRecord,
) -> Vec<&'a PublishedHead> {
    publications
        .iter()
        .filter(|head| {
            head.author_agent.as_deref() == Some(identity.agent_name.as_str())
                || head.head_branch == identity.birth_branch.as_str()
        })
        .collect()
}

fn matching_ordered_publication_count(
    publications: &[&PublishedHead],
    identity: &AgentIdentityRecord,
    prior_invocation_id: &str,
    pr_number: u64,
    head_sha: &str,
) -> usize {
    publications
        .iter()
        .filter(|head| {
            head.author_agent.as_deref() == Some(identity.agent_name.as_str())
                && head.matches_current(
                    pr_number,
                    identity.birth_branch.as_str(),
                    identity.parent_branch.as_str(),
                    head_sha,
                )
                && head.slice_id.as_deref() == identity.slice_id.as_deref()
                && invocation_succession_reaches_current(head, prior_invocation_id)
        })
        .count()
}

fn ordered_invocation_plan(
    prior: Option<&invocation::InvocationRecord>,
    identity: &AgentIdentityRecord,
    publications: &[PublishedHead],
    requested_pr: Option<u64>,
    requested_head: Option<&str>,
) -> anyhow::Result<OrderedInvocationPlan> {
    if requested_pr.is_some() != requested_head.is_some()
        || requested_head.is_some_and(|head| head.trim().is_empty())
    {
        return Err(ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::PublicationResumeRequired,
            "published controller continuation requires both a PR number and exact head SHA",
        ));
    }
    let owned_publications = published_ordered_owner_heads(publications, identity);
    let Some(prior) = prior else {
        if requested_pr.is_some() || !owned_publications.is_empty() {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::PublicationResumeRequired,
                "published work cannot be resumed without its durable prior invocation and verified PR coordinates",
            ));
        }
        return Ok(OrderedInvocationPlan {
            trigger: invocation::InvocationTrigger::Spawn,
            recovery_lineage: None,
            expected_live_invocation_id: None,
            pr_number: None,
            head_sha: None,
        });
    };

    if prior.is_live() {
        if requested_pr.is_some()
            && ((prior.pr_number.is_some() && prior.pr_number != requested_pr)
                || (prior.head_sha.is_some() && prior.head_sha.as_deref() != requested_head)
                || matching_ordered_publication_count(
                    &owned_publications,
                    identity,
                    &prior.invocation_id,
                    requested_pr.unwrap_or_default(),
                    requested_head.unwrap_or_default(),
                ) != 1)
        {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "requested publication coordinates conflict with the live controller invocation",
            ));
        }
        return Ok(OrderedInvocationPlan {
            trigger: prior.trigger,
            recovery_lineage: None,
            expected_live_invocation_id: Some(prior.invocation_id.clone()),
            pr_number: prior.pr_number,
            head_sha: prior.head_sha.clone(),
        });
    }

    let has_prior_publication = prior.pr_number.is_some() || prior.head_sha.is_some();
    if !has_prior_publication && requested_pr.is_none() && owned_publications.is_empty() {
        let invocation_generation = prior.generation.checked_add(1).ok_or_else(|| {
            ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "controller invocation generation is exhausted; manual recovery is required",
            )
        })?;
        let recovery_round = prior.recovery_round.checked_add(1).ok_or_else(|| {
            ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "controller recovery lineage is exhausted; manual recovery is required",
            )
        })?;
        return Ok(OrderedInvocationPlan {
            trigger: invocation::InvocationTrigger::ControllerRestart,
            recovery_lineage: Some(invocation::RecoveryInvocationLineage {
                prior_invocation_id: prior.invocation_id.clone(),
                invocation_generation,
                recovery_round,
                authorization_source: invocation::RecoveryAuthorization::Controller,
            }),
            expected_live_invocation_id: None,
            pr_number: None,
            head_sha: None,
        });
    }

    if requested_pr.is_none() {
        return Err(ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::PublicationResumeRequired,
            "published controller continuation requires current PR and head coordinates",
        ));
    }

    if prior.pr_number.is_some() != prior.head_sha.is_some()
        || prior
            .pr_number
            .is_some_and(|number| Some(number) != requested_pr)
        || prior
            .head_sha
            .as_deref()
            .is_some_and(|sha| Some(sha) != requested_head)
    {
        return Err(ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::PublicationResumeRequired,
            "published controller continuation requires PR and head coordinates matching the prior invocation",
        ));
    }
    let pr_number = requested_pr.expect("publication coordinates were checked above");
    let head_sha = requested_head.expect("publication coordinates were checked above");
    let matching_publication_count = matching_ordered_publication_count(
        &owned_publications,
        identity,
        &prior.invocation_id,
        pr_number,
        head_sha,
    );
    if matching_publication_count != 1 {
        return Err(ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::PublicationResumeRequired,
            "published controller continuation lacks one exact owner, branch, slice, PR, head, and invocation binding",
        ));
    }
    let invocation_generation = prior.generation.checked_add(1).ok_or_else(|| {
        ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
            "controller invocation generation is exhausted; manual recovery is required",
        )
    })?;
    let recovery_round = prior.recovery_round.checked_add(1).ok_or_else(|| {
        ordered_provision_failure(
            super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
            "controller recovery lineage is exhausted; manual recovery is required",
        )
    })?;
    Ok(OrderedInvocationPlan {
        trigger: invocation::InvocationTrigger::ResumePr,
        recovery_lineage: Some(invocation::RecoveryInvocationLineage {
            prior_invocation_id: prior.invocation_id.clone(),
            invocation_generation,
            recovery_round,
            authorization_source: invocation::RecoveryAuthorization::Controller,
        }),
        expected_live_invocation_id: None,
        pr_number: Some(pr_number),
        head_sha: Some(head_sha.to_string()),
    })
}

// `opencode run` is non-interactive. Keep it on a private server so workers in
// separate projects cannot collide through OpenCode's shared background service.
// Current OpenCode CLIs take reasoning variants as `provider/model#variant`.
fn opencode_model_ref(model: &str, variant: Option<&str>) -> String {
    match variant.filter(|value| !value.is_empty()) {
        Some(variant) => {
            let base = model.split_once('#').map_or(model, |(base, _)| base);
            format!("{base}#{variant}")
        }
        None => model.to_string(),
    }
}

#[cfg(test)]
fn select_ordered_sub_tl_window(
    windows: &[super::tmux_ipc::WindowInfo],
) -> Result<&super::tmux_ipc::WindowInfo> {
    let mut matching = windows.iter().filter(|window| window.window_name == "TL");
    let window = matching
        .next()
        .ok_or_else(|| anyhow!("no existing TL tmux window can route an ordered sub-TL"))?;
    if matching.next().is_some() {
        return Err(anyhow!(
            "multiple TL tmux windows make ordered sub-TL routing ambiguous"
        ));
    }
    Ok(window)
}

fn generate_opencode_agent_settings(
    agent_name: &str,
    role: &str,
    extra_mcp_servers: &HashMap<String, serde_json::Value>,
    role_context: &str,
    effort: Option<&str>,
) -> serde_json::Value {
    let mut mcp_servers = serde_json::Map::new();
    mcp_servers.insert(
        "exomonad".to_string(),
        serde_json::json!({
            "type": "local",
            "command": ["exomonad", "mcp-stdio", "--role", role, "--name", agent_name]
        }),
    );
    for (name, config) in extra_mcp_servers {
        mcp_servers.insert(name.clone(), config.clone());
    }

    let protocol = match role {
        "root" | "tl" => "",
        "worker" => super::spawn::OPENCODE_WORKER_INSTRUCTIONS,
        _ => super::spawn::OPENCODE_DEV_INSTRUCTIONS,
    };
    let instructions = serde_json::json!([format!("{protocol}\n\n{role_context}")]);

    let mut settings = serde_json::json!({
        "mcp": mcp_servers,
        "instructions": instructions,
        "plugin": ["./.exo/opencode-plugin"],
        "permission": "allow",
    });
    if let Some(effort) = effort.filter(|value| !value.is_empty()) {
        settings["agent"] = serde_json::json!({
            format!("exomonad-{role}"): {"reasoningEffort": effort}
        });
    }
    settings
}

async fn write_opencode_agent_plugin_files(dir: &Path) -> Result<()> {
    use crate::opencode_plugin::{OPENCODE_PLUGIN_PKG_JSON, OPENCODE_PLUGIN_TS};

    let plugin_dir = dir.join(".exo/opencode-plugin");
    fs::create_dir_all(&plugin_dir).await?;
    fs::write(plugin_dir.join("index.ts"), OPENCODE_PLUGIN_TS).await?;
    fs::write(plugin_dir.join("package.json"), OPENCODE_PLUGIN_PKG_JSON).await?;
    info!(path = %plugin_dir.display(), "Wrote OpenCode plugin files");
    Ok(())
}

impl<
        C: super::super::HasGitHubClient
            + super::super::HasTeamRegistry
            + super::super::HasAgentResolver
            + super::super::HasProjectDir
            + super::super::HasGitWorktreeService
            + 'static,
    > AgentControlService<C>
{
    /// Provision an ordered sub-TL's durable identity and worktree as one
    /// serialized lifecycle operation. Existing ownership is reusable only
    /// when every field matches exactly; no existing workspace is removed.
    pub async fn provision_ordered_sub_tl(&self, record: AgentIdentityRecord) -> Result<String> {
        self.provision_ordered_sub_tl_with_publication(record, None, None)
            .await
    }

    /// Provision or continue an ordered controller using exact PR coordinates
    /// supplied by the accepted child checkpoint when that scope has published.
    pub async fn provision_ordered_sub_tl_with_publication(
        &self,
        record: AgentIdentityRecord,
        pr_number: Option<u64>,
        head_sha: Option<String>,
    ) -> Result<String> {
        let _guard = self.ordered_sub_tl_provision_lock.lock().await;
        let agent_name = record.agent_name.clone();
        if agent_name.as_str() == "root"
            || agent_name.as_str() == "."
            || agent_name.as_str() == ".."
            || agent_name.as_str().contains(['/', '\\'])
            || record.agent_type != AgentType::Codex
            || record.topology != Topology::WorktreePerAgent
            || !record.ledger_owned
            || record
                .slice_id
                .as_deref()
                .is_none_or(|slice_id| slice_id.trim().is_empty())
        {
            return Err(anyhow!("invalid ordered sub-TL identity for {agent_name}"));
        }
        if record.birth_branch.parent().as_ref() != Some(&record.parent_branch)
            || record.birth_branch.slug() != agent_name.as_str()
        {
            return Err(anyhow!(
                "ordered sub-TL identity branch does not belong to {agent_name}"
            ));
        }

        let worktree_path = record.working_dir.clone();
        let default_worktree_base = self.project_dir().join(".exo/worktrees");
        if !record.working_dir.is_absolute()
            || (!record.working_dir.starts_with(&self.worktree_base)
                && !record.working_dir.starts_with(&default_worktree_base))
            || record
                .working_dir
                .components()
                .any(|component| component == std::path::Component::ParentDir)
            || record
                .working_dir
                .file_name()
                .and_then(|name| name.to_str())
                != Some(agent_name.as_str())
        {
            return Err(anyhow!(
                "ordered sub-TL identity has an unexpected working directory"
            ));
        }
        let project_dir = self
            .project_dir()
            .canonicalize()
            .unwrap_or_else(|_| self.project_dir().to_path_buf());
        if !worktree_path.starts_with(&project_dir) {
            return Err(anyhow!(
                "ordered sub-TL working directory is outside the project"
            ));
        }

        let agent_dir = project_dir.join(".exo/agents").join(agent_name.as_str());
        let mut prior_invocation = read_invocation(&agent_dir).await.map_err(|_| {
            ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "the prior controller invocation is malformed or unreadable; reconcile it before provisioning",
            )
        })?;
        if let Some(prior) = prior_invocation.as_ref() {
            validate_prior_ordered_invocation(prior, &record)?;
        } else if ordered_invocation_history_exists(&project_dir, agent_name.as_str())? {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "controller invocation history exists without its current checkpoint; reconcile the durable lifecycle history before provisioning",
            ));
        }

        let routing_path = agent_dir.join("routing.json");
        if prior_invocation.is_none() && routing_path.exists() {
            let persisted_routing = RoutingInfo::read_from_dir(&agent_dir).await.map_err(|_| {
                ordered_provision_failure(
                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                    "routing evidence exists without a readable invocation; reconcile controller ownership before provisioning",
                )
            })?;
            if persisted_routing.has_ownership_proof()
                || persisted_routing.owner_agent_id.is_some()
                || persisted_routing.owner_invocation_id.is_some()
                || persisted_routing.owner_generation.is_some()
            {
                return Err(ordered_provision_failure(
                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                    "routing ownership exists without its invocation checkpoint; reconcile controller ownership before provisioning",
                ));
            }
        }

        let publications = read_published_heads(&project_dir).await.map_err(|_| {
            ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "publication history is unavailable; ordered controller continuation is blocked",
            )
        })?;
        let existing_identity = self.agent_resolver().get(&agent_name).await;
        if prior_invocation.is_some() && existing_identity.as_ref() != Some(&record) {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                "the durable controller identity does not match its prior invocation",
            ));
        }
        let branch = BranchName::try_from_str(record.birth_branch.as_str())?;
        let branch_exists = {
            let git_wt = self.git_wt().clone();
            let branch = branch.clone();
            tokio::task::spawn_blocking(move || git_wt.branch_exists(&branch))
                .await
                .context("ordered sub-TL branch inspection failed")??
        };
        if existing_identity.is_none() && branch_exists {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                "ordered sub-TL branch exists without matching durable identity",
            ));
        }

        let worktree_preexisting = worktree_path.exists();
        if worktree_preexisting {
            let git_wt = self.git_wt().clone();
            let path = worktree_path.clone();
            let current_branch =
                tokio::task::spawn_blocking(move || git_wt.get_workspace_bookmark(&path))
                    .await
                    .context("ordered sub-TL worktree inspection failed")??;
            if current_branch.as_deref() != Some(record.birth_branch.as_str()) {
                return Err(ordered_provision_failure(
                    super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                    "ordered sub-TL worktree has a conflicting branch",
                ));
            }
        }
        if prior_invocation.is_some() && !worktree_preexisting {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                "the prior controller worktree is missing; recovery will not recreate or reset it",
            ));
        }

        let routing = self.ordered_sub_tl_routing().await.map_err(|error| {
            anyhow::Error::new(super::OrderedSubTLProvisionFailure {
                kind: super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                message: "no unique current TL delivery target is available for ordered controller provisioning",
            })
            .context(error)
        })?;
        if let Some(prior) = prior_invocation
            .as_ref()
            .filter(|invocation| invocation.is_live())
            .cloned()
        {
            if routing_path.exists() {
                let persisted_routing = RoutingInfo::read_from_dir(&agent_dir).await.map_err(|_| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "the prior controller routing record is unreadable; reconcile it before provisioning",
                    )
                })?;
                let has_owner_fields = persisted_routing.owner_agent_id.is_some()
                    || persisted_routing.owner_invocation_id.is_some()
                    || persisted_routing.owner_generation.is_some();
                let owned_by_prior = persisted_routing.has_ownership_proof()
                    && persisted_routing.owner_agent_id.as_deref() == Some(agent_name.as_str())
                    && persisted_routing.owner_invocation_id.as_deref()
                        == Some(prior.invocation_id.as_str())
                    && persisted_routing.owner_generation == Some(prior.generation);
                if has_owner_fields && !owned_by_prior {
                    return Err(ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                        "routing ownership conflicts with the prior controller invocation",
                    ));
                }
                if !persisted_routing.same_delivery_target(&prior.routing) {
                    return Err(ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                        "the live controller checkpoint conflicts with its durable routing target",
                    ));
                }
            } else {
                return Err(ordered_provision_failure(
                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                    "the live controller routing record is missing; liveness cannot be proven",
                ));
            }

            #[cfg(test)]
            let synthetic_route = self.ordered_sub_tl_routing_override.is_some();
            #[cfg(not(test))]
            let synthetic_route = false;
            let tmux = if synthetic_route {
                None
            } else {
                Some(self.tmux().map_err(|_| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "tmux liveness inspection is unavailable; controller replacement is blocked",
                    )
                })?)
            };
            let mut superseded_lifetime: Option<&'static str> = None;
            let target_alive = match tmux.as_ref() {
                Some(tmux) => {
                    let current_target_alive =
                        crate::services::tmux_ipc::routing_target_alive(&routing, tmux)
                            .await
                            .map_err(|error| {
                                warn!(
                                    project = %project_dir.display(),
                                    agent = %agent_name,
                                    error = %error,
                                    error_chain = ?error.chain().collect::<Vec<_>>(),
                                    "Ordered controller provisioning refused: the current TL target could not be inspected"
                                );
                                ordered_provision_failure(
                                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                    "the current TL delivery target could not be inspected",
                                )
                            })?;
                    if !current_target_alive {
                        return Err(ordered_provision_failure(
                            super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                            "the current TL delivery target disappeared during provisioning",
                        ));
                    }
                    let owner_state =
                        tmux.routing_owner_state(&routing).await.map_err(|error| {
                            warn!(
                                project = %project_dir.display(),
                                agent = %agent_name,
                                error = %error,
                                error_chain = ?error.chain().collect::<Vec<_>>(),
                                "Ordered controller provisioning refused: the current TL target ownership could not be inspected"
                            );
                            ordered_provision_failure(
                                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                "the current TL delivery target ownership could not be inspected",
                            )
                        })?;
                    let same_delivery_target = prior.routing.same_delivery_target(&routing);
                    let mut owned_by_prior = false;
                    match &owner_state {
                        super::super::tmux_ipc::RoutingOwnerState::Unowned => {}
                        super::super::tmux_ipc::RoutingOwnerState::Partial => {
                            return Err(ordered_provision_failure(
                                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                "the current TL delivery target has incomplete ownership evidence",
                            ));
                        }
                        super::super::tmux_ipc::RoutingOwnerState::Owned(owner) => {
                            let owner_is_scoped =
                                invocation::routing_owner_matches_invocation_or_parent(
                                    &agent_dir,
                                    &prior,
                                    owner,
                                    &routing,
                                )
                                .await
                                .map_err(|error| {
                                    warn!(
                                        project = %project_dir.display(),
                                        agent = %agent_name,
                                        error = %error,
                                        error_chain = ?error.chain().collect::<Vec<_>>(),
                                        "Ordered controller provisioning refused: the current TL target owner relationship could not be verified"
                                    );
                                    ordered_provision_failure(
                                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                        "the current TL target owner relationship could not be verified",
                                    )
                                })?;
                            if !owner_is_scoped {
                                return Err(ordered_provision_failure(
                                    super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                                    "tmux target ownership conflicts with the accepted parent or controller",
                                ));
                            }
                            owned_by_prior = owner.agent_id == agent_name.as_str()
                                && owner.invocation_id == prior.invocation_id
                                && owner.generation == prior.generation;
                        }
                    }
                    // Shared TL delivery means a sibling or the parent may
                    // legitimately hold the window/pane ownership tag while
                    // this prior invocation is a separate logical controller
                    // lifetime. Reconcile the prior binding unless its own
                    // exact ownership proof is live.
                    if same_delivery_target && !owned_by_prior {
                        match super::controller_lifecycle::reconcile_controller_binding(
                            &project_dir,
                            tmux,
                            &prior.routing,
                            prior.controller_epoch.as_deref(),
                        )
                        .await
                        .map_err(|error| {
                            warn!(
                                project = %project_dir.display(),
                                agent = %agent_name,
                                invocation_id = %prior.invocation_id,
                                error = %error,
                                error_chain = ?error.chain().collect::<Vec<_>>(),
                                "Ordered controller reconciliation refused: the prior target lifetime could not be inspected"
                            );
                            ordered_provision_failure(
                                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                "the prior controller target lifetime could not be inspected; replacement is blocked",
                            )
                        })? {
                            super::ControllerBindingReconciliation::Superseded {
                                classification,
                            } => superseded_lifetime = Some(classification),
                            super::ControllerBindingReconciliation::Current => {}
                            super::ControllerBindingReconciliation::Unverified {
                                diagnostic,
                            } => {
                                return Err(ordered_provision_failure(
                                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                    diagnostic,
                                ));
                            }
                        }
                    }
                    crate::services::tmux_ipc::routing_target_alive(&prior.routing, tmux)
                        .await
                        .map_err(|error| {
                            warn!(
                                project = %project_dir.display(),
                                agent = %agent_name,
                                error = %error,
                                error_chain = ?error.chain().collect::<Vec<_>>(),
                                "Ordered controller provisioning refused: the recorded controller target could not be inspected"
                            );
                            ordered_provision_failure(
                                super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                                "the recorded controller target could not be inspected; replacement is blocked",
                            )
                        })?
                }
                None => true,
            };
            if let Some(classification) = superseded_lifetime {
                let tmux = tmux.as_ref().ok_or_else(|| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "tmux target supersession cannot be confirmed for a synthetic routing observation",
                    )
                })?;
                let finished = invocation::finish_invocation_after_superseded_target(
                    &agent_dir,
                    &prior,
                    tmux,
                    &project_dir,
                    classification,
                    "controller_target_superseded_on_reprovision",
                )
                .await
                .map_err(|_| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "the superseded-target observation no longer matches the durable controller invocation; retry reconciliation",
                    )
                })?;
                prior_invocation = Some(finished);
            } else if target_alive {
                if !prior.routing.same_delivery_target(&routing) {
                    return Err(ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "the live controller is bound to a different delivery target and will not be replaced",
                    ));
                }
            } else {
                let tmux = tmux.as_ref().ok_or_else(|| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "tmux target loss cannot be confirmed for a synthetic routing observation",
                    )
                })?;
                let finished = invocation::finish_invocation_for_missing_target(
                    &agent_dir,
                    &prior,
                    tmux,
                    InvocationStatus::Killed,
                    "controller delivery target was absent during reprovisioning",
                    "controller_target_missing_on_reprovision",
                )
                .await
                .map_err(|_| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "the absent-target observation no longer matches the durable controller invocation; retry reconciliation",
                    )
                })?;
                prior_invocation = Some(finished);
            }
        } else if let Some(prior) = prior_invocation.as_ref() {
            if routing_path.exists() {
                let persisted_routing = RoutingInfo::read_from_dir(&agent_dir).await.map_err(|_| {
                    ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                        "the prior controller routing record is unreadable; reconcile it before provisioning",
                    )
                })?;
                let has_owner_fields = persisted_routing.owner_agent_id.is_some()
                    || persisted_routing.owner_invocation_id.is_some()
                    || persisted_routing.owner_generation.is_some();
                let owned_by_prior = persisted_routing.has_ownership_proof()
                    && persisted_routing.owner_agent_id.as_deref() == Some(agent_name.as_str())
                    && persisted_routing.owner_invocation_id.as_deref()
                        == Some(prior.invocation_id.as_str())
                    && persisted_routing.owner_generation == Some(prior.generation);
                if has_owner_fields && !owned_by_prior {
                    return Err(ordered_provision_failure(
                        super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                        "routing ownership conflicts with the prior controller invocation",
                    ));
                }
            }
        }

        let invocation_plan = ordered_invocation_plan(
            prior_invocation.as_ref(),
            &record,
            &publications,
            pr_number,
            head_sha.as_deref(),
        )?;

        self.agent_resolver()
            .ensure_ordered_sub_tl_identity(record.clone())
            .await?;
        if !worktree_preexisting {
            let git_wt = self.git_wt().clone();
            let path = worktree_path.clone();
            let branch = branch.clone();
            let parent = BranchName::try_from_str(record.parent_branch.as_str())?;
            let result = tokio::task::spawn_blocking(move || {
                if branch_exists {
                    git_wt.create_workspace_from_existing_branch(&path, &branch)
                } else {
                    git_wt.create_workspace(&path, &branch, &parent)
                }
            })
            .await
            .context("ordered sub-TL worktree creation failed")?;
            result.map_err(|error| anyhow::Error::from(EffectError::from(error)))?;

            let git_wt = self.git_wt().clone();
            let path = worktree_path.clone();
            let expected = record.birth_branch.to_string();
            let actual = tokio::task::spawn_blocking(move || git_wt.get_workspace_bookmark(&path))
                .await
                .context("ordered sub-TL worktree verification failed")??;
            if actual.as_deref() != Some(expected.as_str()) {
                return Err(anyhow!(
                    "ordered sub-TL worktree branch verification failed"
                ));
            }
        }

        let identity_path = agent_dir.join("identity.json");
        let durable_identity: AgentIdentityRecord =
            serde_json::from_slice(&fs::read(&identity_path).await.with_context(|| {
                format!(
                    "failed to read ordered sub-TL identity {}",
                    identity_path.display()
                )
            })?)
            .with_context(|| {
                format!(
                    "failed to parse ordered sub-TL identity {}",
                    identity_path.display()
                )
            })?;
        if durable_identity != record {
            return Err(ordered_provision_failure(
                super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                "ordered sub-TL identity changed during provisioning",
            ));
        }

        let identity_context = InvocationIdentityContext {
            runtime_agent_id: Some(agent_name.to_string()),
            slice_id: durable_identity.slice_id.clone(),
            branch: Some(durable_identity.birth_branch.to_string()),
            worktree: Some(durable_identity.working_dir.to_string_lossy().into_owned()),
        };
        let controller_epoch = self
            .ordered_sub_tl_controller_epoch(
                &agent_name,
                prior_invocation
                    .as_ref()
                    .map(|prior| prior.invocation_id.as_str()),
            )
            .await?;
        self.finalize_spawn_with_invocation(
            &agent_name,
            routing,
            Some(durable_identity.clone()),
            InvocationMetadata {
                launch_command: None,
                launch_command_source: None,
                config_sources: None,
                build: None,
                runtime: durable_identity.agent_type,
                trigger: invocation_plan.trigger,
                pr_number: invocation_plan.pr_number,
                head_sha: invocation_plan.head_sha,
                model: durable_identity.model.clone(),
                effort: durable_identity.effort.clone(),
                identity: Some(identity_context),
                recovery_lineage: invocation_plan.recovery_lineage,
                expected_live_invocation_id: invocation_plan.expected_live_invocation_id,
                mode: InvocationMode::Interactive,
                role_route: None,
                controller_epoch,
            },
            true,
        )
        .await?;
        let invocation = read_invocation(&agent_dir)
            .await?
            .ok_or_else(|| anyhow!("ordered sub-TL provisioning wrote no invocation record"))?;
        if !invocation.is_live() || invocation.invocation_id.trim().is_empty() {
            return Err(anyhow!(
                "ordered sub-TL provisioning did not leave a live invocation"
            ));
        }
        Ok(invocation.invocation_id)
    }

    async fn ordered_sub_tl_routing(&self) -> Result<RoutingInfo> {
        #[cfg(test)]
        if let Some(routing) = self.ordered_sub_tl_routing_override.as_ref() {
            return Ok(routing.clone());
        }
        let tmux = self
            .tmux()
            .context("ordered sub-TL tmux session is unavailable")?;
        let target = super::read_controller_target_for_routing(self.project_dir())
            .await
            .context("exact root controller ownership is unavailable for ordered sub-TL routing")?;
        if !super::controller_ownership_is_live(self.project_dir(), &tmux, &target)
            .await
            .context("exact root controller pane could not be validated")?
        {
            anyhow::bail!(
                "exact root controller pane is stopped; ordered sub-TL routing is blocked"
            );
        }
        Ok(RoutingInfo::window_pane(target.window_id, target.pane_id))
    }

    /// The controller epoch of the exact target that owns this provisioning
    /// transaction. Recorded with the successor so a retry inside the same
    /// startup window reuses it instead of reconciling it as a stale lifetime.
    ///
    /// A controller target that is absent records no epoch: there is nothing to
    /// read and no epoch to record, which is the established outcome for the
    /// synthetic test routing seam and for callers without a durable root
    /// controller target. Every other read failure is an unreadable, malformed
    /// or incomplete target; recording no epoch there would make a same-window
    /// retry reconcile the successor as a stale lifetime, so provisioning fails
    /// closed instead.
    async fn ordered_sub_tl_controller_epoch(
        &self,
        agent_name: &AgentName,
        prior_invocation_id: Option<&str>,
    ) -> Result<Option<String>> {
        #[cfg(test)]
        if self.ordered_sub_tl_routing_override.is_some() {
            debug!(
                agent = %agent_name,
                invocation = ?prior_invocation_id,
                "Ordered controller provisioning uses the synthetic test route and records no controller epoch"
            );
            return Ok(None);
        }
        match super::read_controller_target_for_routing(self.project_dir()).await {
            Ok(target) => Ok(Some(target.controller_epoch)),
            Err(error) if controller_target_is_missing(&error) => {
                warn!(
                    project = %self.project_dir().display(),
                    agent = %agent_name,
                    invocation = ?prior_invocation_id,
                    error = %error,
                    error_chain = ?error.chain().collect::<Vec<_>>(),
                    "Ordered controller provisioning found no controller target and records no controller epoch"
                );
                Ok(None)
            }
            Err(error) => {
                warn!(
                    project = %self.project_dir().display(),
                    agent = %agent_name,
                    invocation = ?prior_invocation_id,
                    error = %error,
                    error_chain = ?error.chain().collect::<Vec<_>>(),
                    "Ordered controller provisioning refused: the controller target is unreadable or malformed, so no controller epoch can be recorded"
                );
                Err(ordered_provision_failure(
                    super::OrderedSubTLProvisionFailureKind::LifecycleBlocked,
                    "the controller target is unreadable or malformed; controller epoch recording is blocked",
                ))
            }
        }
    }

    pub(crate) fn runtime_role_context(&self, role: &crate::domain::Role) -> Result<String> {
        let context_path =
            resolve_role_context_path(self.project_dir(), self.wasm_name.as_str(), role.as_str())
                .ok_or_else(|| {
                anyhow!(
                    "Missing role context for {} at .exo/roles/{}/context/{}.md",
                    role,
                    self.wasm_name,
                    role
                )
            })?;
        let context = crate::services::agent_control::load_role_context(
            self.project_dir(),
            self.wasm_name.as_str(),
            role.as_str(),
        )
        .ok_or_else(|| {
            anyhow!(
                "Failed to read role context for {} from {}",
                role,
                context_path.display()
            )
        })?;
        Ok(context.replace("{{spawn_agent_type}}", self.spawn_agent_type.suffix()))
    }

    pub(crate) fn effort_for_role(&self, role: &str) -> Option<&str> {
        if role == "reviewer" {
            self.reviewer_effort()
        } else {
            self.spawn_agent_effort()
        }
    }

    pub(crate) fn resolve_tmux_session(&self) -> Result<String> {
        self.tmux_session
            .clone()
            .ok_or_else(|| anyhow!("No tmux session configured (call with_tmux_session)"))
    }

    /// Get the direct tmux IPC client, falling back to creating one from config or env.
    pub(crate) fn tmux(&self) -> Result<super::tmux_ipc::TmuxIpc> {
        if let Some(ref ipc) = self.tmux_ipc {
            return Ok(ipc.clone());
        }
        let session = self.resolve_tmux_session()?;
        Ok(super::tmux_ipc::TmuxIpc::new(&session))
    }

    /// Clean up an existing worktree (if present) and create a fresh one.
    ///
    /// Consolidates the idempotent cleanup + spawn_blocking + catch_unwind boilerplate
    /// shared across spawn_agent, spawn_subtree, and spawn_leaf_subtree.
    pub(crate) async fn create_worktree_checked(
        &self,
        worktree_path: &Path,
        branch_name: &BranchName,
        base_branch: &BranchName,
    ) -> Result<()> {
        self.create_worktree_checked_at(
            worktree_path,
            branch_name,
            base_branch.as_str(),
            false,
            false,
        )
        .await
    }

    /// Create a worktree from an exact revision while retaining the supplied branch name.
    pub(crate) async fn create_worktree_from_revision_checked(
        &self,
        worktree_path: &Path,
        branch_name: &BranchName,
        revision: &str,
    ) -> Result<()> {
        if revision.trim().is_empty() {
            return Err(anyhow!("worktree start revision is empty"));
        }
        self.create_worktree_checked_at(worktree_path, branch_name, revision, true, false)
            .await
    }

    /// Reattach a worktree to an already-created branch during a retry.
    pub(crate) async fn create_worktree_from_existing_branch_checked(
        &self,
        worktree_path: &Path,
        branch_name: &BranchName,
    ) -> Result<()> {
        self.create_worktree_checked_at(
            worktree_path,
            branch_name,
            branch_name.as_str(),
            false,
            true,
        )
        .await
    }

    async fn create_worktree_checked_at(
        &self,
        worktree_path: &Path,
        branch_name: &BranchName,
        base_ref: &str,
        from_revision: bool,
        existing_branch: bool,
    ) -> Result<()> {
        if worktree_path.exists() {
            info!(path = %worktree_path.display(), "Removing existing workspace for idempotency");
            let git_wt = self.git_wt().clone();
            let path = worktree_path.to_path_buf();
            match tokio::task::spawn_blocking(move || git_wt.remove_workspace(&path)).await {
                Err(join_err) => {
                    warn!(error = %join_err, "Join error while removing existing workspace (non-fatal)");
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "Failed to remove existing workspace (non-fatal)");
                }
                Ok(Ok(_)) => {}
            }
        }

        info!(
            base_ref,
            branch_name = %branch_name,
            worktree_path = %worktree_path.display(),
            "Creating git worktree"
        );

        let git_wt = self.git_wt().clone();
        let path = worktree_path.to_path_buf();
        let bookmark = branch_name.clone();
        let base_ref = base_ref.to_string();
        let result = tokio::task::spawn_blocking(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if existing_branch {
                    git_wt.create_workspace_from_existing_branch(&path, &bookmark)
                } else if from_revision {
                    git_wt.create_workspace_from_revision(&path, &bookmark, &base_ref)
                } else {
                    let base = BranchName::try_from_str(&base_ref)
                        .expect("validated branch name is non-empty");
                    git_wt.create_workspace(&path, &bookmark, &base)
                }
            }))
        })
        .await
        .context("tokio task join error while creating git worktree")?;

        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(anyhow::Error::from(EffectError::from(e)))
                    .context("Failed to create git worktree");
            }
            Err(panic_val) => {
                let msg = panic_val
                    .downcast_ref::<String>()
                    .map(|s| s.as_str())
                    .or_else(|| panic_val.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                return Err(anyhow!("git worktree creation panicked: {}", msg));
            }
        }

        // Verify the worktree is on the expected branch
        let git_wt = self.git_wt().clone();
        let verify_path = worktree_path.to_path_buf();
        let expected = branch_name.to_string();
        let actual =
            tokio::task::spawn_blocking(move || git_wt.get_workspace_bookmark(&verify_path))
                .await
                .context("spawn_blocking failed during branch verification")?
                .map_err(|e| anyhow!("Failed to verify worktree branch: {}", e))?;

        if actual.as_deref() != Some(&expected) {
            return Err(anyhow!(
                "Worktree branch mismatch: expected '{}', got {:?}",
                expected,
                actual
            ));
        }

        Ok(())
    }

    /// Build the common env vars shared by all spawn functions.
    ///
    /// `session_id` is the agent's birth-branch: for worktree agents this is the child's
    /// branch name; for inline workers it's the parent's birth-branch (they share context).
    pub(crate) fn common_spawn_env(
        &self,
        agent_name: &AgentName,
        session_id: &BranchName,
        role: &crate::domain::Role,
    ) -> HashMap<String, String> {
        let mut env_vars = HashMap::new();
        env_vars.insert("EXOMONAD_AGENT_ID".to_string(), agent_name.to_string());
        env_vars.insert("EXOMONAD_SESSION_ID".to_string(), session_id.to_string());
        env_vars.insert("EXOMONAD_ROLE".to_string(), role.as_str().to_string());
        env_vars.insert(
            "EXOMONAD_INVOCATION_USAGE_FILE".to_string(),
            self.ctx
                .project_dir()
                .join(".exo/agents")
                .join(agent_name.as_str())
                .join(super::INVOCATION_USAGE_FILENAME)
                .display()
                .to_string(),
        );
        env_vars.insert(
            "EXOMONAD_SPAWN_AGENT_TYPE".to_string(),
            self.spawn_agent_type.suffix().to_string(),
        );
        if let Some(ref session) = self.tmux_session {
            env_vars.insert("EXOMONAD_TMUX_SESSION".to_string(), session.clone());
        }
        if let Ok(value) = std::env::var("EXOMONAD_MAILBOX_PROTOCOL_AVAILABLE") {
            if !value.is_empty() {
                env_vars.insert("EXOMONAD_MAILBOX_PROTOCOL_AVAILABLE".to_string(), value);
            }
        }

        // CHAINLINK_DB anchors every spawned agent to the project-root chainlink DB so a
        // dev-leaf inside its git worktree (which contains no `.chainlink/`) still resolves
        // issues against the canonical tracker. The directory form is canonical (chainlink
        // CLI accepts either, but the directory is the resource and `issues.db` is an
        // artifact inside it). init.rs uses the same directory form when seeding the tmux
        // session env as a fallback for processes that bypass this HashMap.
        //
        // Propagation contract: this HashMap flows into `build_agent_command` which renders
        // entries as `KEY=value` shell-prefix tokens (see line ~343) ahead of the agent
        // command. tmux executes that string, the agent process inherits the env, and every
        // subsequent subprocess — MCP servers, hook scripts, direct `chainlink` calls —
        // inherits it transitively. The same path covers windows (TLs, dev-leaves, sub-TLs)
        // and panes (workers), so adding an entry here reaches all five agent runtimes
        // (Claude, Codex, OpenCode, worker) uniformly.
        env_vars.insert(
            "CHAINLINK_DB".to_string(),
            self.ctx
                .project_dir()
                .join(".chainlink")
                .display()
                .to_string(),
        );

        // Propagate CODEX_HOME to every spawned codex pane. The Codex lifecycle
        // seeds [hooks.state] entries in `$CODEX_HOME/config.toml`; without this
        // pass-through, spawned codex agents fall back to ~/.codex and see the hooks
        // as untrusted, firing "3 hooks need review" (chainlink #259). The tmux session
        // carries CODEX_HOME from creation — `init` hands it to `new-session` as
        // `-e CODEX_HOME=<path>`, so every window and pane the controller creates
        // inherits it — but this shell-prefix entry resolves the home from the process
        // that reads it, which is this function's server, and so it also covers a pane
        // created outside that session. Harmless for non-codex agents (they ignore an
        // unfamiliar env var).
        if let Ok(codex_home) = std::env::var("CODEX_HOME") {
            if !codex_home.is_empty() {
                env_vars.insert("CODEX_HOME".to_string(), codex_home);
            }
        }

        for var in [
            "FORGEJO_HOST",
            "GH_HOST",
            "FORGEJO_TOKEN",
            "GH_TOKEN",
            "FORGEJO_REVIEWER_TOKEN",
            "FORGEJO_URL",
            "FORGEJO_OWNER",
            "FORGEJO_REPO",
            "REPO",
        ] {
            if let Ok(value) = std::env::var(var) {
                if !value.is_empty() {
                    env_vars.insert(var.to_string(), value);
                }
            }
        }

        if let Some(config_env) = &self.forgejo_spawn_env {
            config_env.apply_to(&mut env_vars);
        }

        if role.as_str() == "reviewer" {
            if let Some(reviewer_token) = env_vars.get("FORGEJO_REVIEWER_TOKEN").cloned() {
                env_vars.insert("FORGEJO_TOKEN".to_string(), reviewer_token.clone());
                env_vars.insert("GH_TOKEN".to_string(), reviewer_token);
            }
        }

        // Propagate swarm run_id and parent agent identity for OTel resource attributes
        if let Ok(v) = std::env::var("EXOMONAD_SWARM_RUN_ID") {
            env_vars.insert("EXOMONAD_SWARM_RUN_ID".to_string(), v);
        }
        env_vars.insert(
            "EXOMONAD_PARENT_AGENT".to_string(),
            self.effective_birth_branch(None).to_string(),
        );

        // Propagate W3C traceparent for cross-agent trace correlation
        {
            use tracing_opentelemetry::OpenTelemetrySpanExt;
            let cx = tracing::Span::current().context();
            let mut injector = std::collections::HashMap::new();
            opentelemetry::global::get_text_map_propagator(|propagator| {
                propagator.inject_context(&cx, &mut injector);
            });
            if let Some(traceparent) = injector.get("traceparent") {
                env_vars.insert("TRACEPARENT".to_string(), traceparent.clone());
            }
        }

        // Route Claude CLI calls through OpenRouter when configured.
        // ANTHROPIC_AUTH_TOKEN + empty ANTHROPIC_API_KEY tells Claude Code to use the token
        // against ANTHROPIC_BASE_URL (OpenRouter's Anthropic-compatible endpoint).
        if let Some(ref api_key) = self.openrouter_api_key {
            env_vars.insert(
                "ANTHROPIC_BASE_URL".to_string(),
                "https://openrouter.ai/api".to_string(),
            );
            env_vars.insert("ANTHROPIC_AUTH_TOKEN".to_string(), api_key.clone());
            env_vars.insert("ANTHROPIC_API_KEY".to_string(), String::new());
            // OpenCode uses OPENROUTER_API_KEY directly
            env_vars.insert("OPENROUTER_API_KEY".to_string(), api_key.clone());
        }

        env_vars
    }

    /// Emit an agent:started event if tmux_session is configured.
    pub(crate) fn emit_agent_started(&self, agent_name: &AgentName) -> Result<()> {
        if let Some(ref session) = self.tmux_session {
            let agent_id = crate::ui_protocol::AgentId::try_from(agent_name.to_string())
                .map_err(|e| anyhow!("Invalid agent_id: {}", e))?;
            let event = crate::ui_protocol::AgentEvent::AgentStarted {
                agent_id,
                timestamp: tmux_events::now_iso8601(),
            };
            if let Err(e) = tmux_events::emit_event(session, &event) {
                warn!("Failed to emit agent:started event: {}", e);
            }
        }
        Ok(())
    }

    /// Copy a role context file with template interpolation.
    ///
    /// Replaces `{{spawn_agent_type}}` with the configured spawn agent type suffix.
    /// Falls back to raw copy if the source is not valid UTF-8.
    pub(crate) async fn copy_role_context_with_interpolation(
        src: &std::path::Path,
        dest: &std::path::Path,
        spawn_type: &str,
    ) -> std::io::Result<()> {
        match tokio::fs::read_to_string(src).await {
            Ok(content) => {
                let interpolated = content.replace("{{spawn_agent_type}}", spawn_type);
                tokio::fs::write(dest, interpolated).await
            }
            Err(_) => {
                tokio::fs::copy(src, dest).await?;
                Ok(())
            }
        }
    }

    pub(crate) async fn new_tmux_window(
        &self,
        name: &str,
        cwd: &Path,
        agent_type: AgentType,
        prompt: Option<&str>,
        env_vars: HashMap<String, String>,
    ) -> Result<super::tmux_ipc::WindowId> {
        self.new_tmux_window_inner(
            name, cwd, agent_type, prompt, env_vars, None, None, None, None, None,
        )
        .await
    }

    /// Build the full shell command string for an agent.
    /// Handles: agent CLI + prompt/flags → env var prefix → nix develop wrapping.
    /// Used by both `new_tmux_window_inner` and `new_tmux_pane`.
    ///
    /// `prompt_file` is an absolute path to a file containing the prompt text.
    /// The prompt is read at runtime via `$(cat ...)` to avoid shell quoting issues
    /// with arbitrary prompt content (apostrophes, backticks, $(), etc.).
    #[allow(dead_code, clippy::too_many_arguments)]
    pub(crate) fn build_agent_command(
        agent_type: AgentType,
        prompt_file: Option<&Path>,
        fork_session_id: Option<&str>,
        env_vars: &HashMap<String, String>,
        cwd: &Path,
        claude_flags: Option<&ClaudeSpawnFlags>,
        yolo: bool,
        model: Option<&str>,
    ) -> String {
        Self::build_agent_command_with_effort(
            agent_type,
            prompt_file,
            fork_session_id,
            env_vars,
            cwd,
            claude_flags,
            yolo,
            model,
            None,
            super::InvocationMode::Interactive,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_agent_command_with_effort(
        agent_type: AgentType,
        prompt_file: Option<&Path>,
        fork_session_id: Option<&str>,
        env_vars: &HashMap<String, String>,
        cwd: &Path,
        claude_flags: Option<&ClaudeSpawnFlags>,
        yolo: bool,
        model: Option<&str>,
        effort: Option<&str>,
        mode: super::InvocationMode,
    ) -> String {
        let cmd = agent_type.command();

        // Build permission flags for Claude agents
        let perms_flags = match agent_type {
            AgentType::Claude => {
                let mut flags = String::new();
                let mode = claude_flags.and_then(|f| f.permission_mode.as_ref());
                match mode {
                    Some(m) => {
                        flags.push_str(" --permission-mode ");
                        flags.push_str(m.as_str());
                    }
                    None => flags.push_str(" --dangerously-skip-permissions"),
                }
                if let Some(f) = claude_flags {
                    for tool in &f.allowed_tools {
                        flags.push_str(" --allowedTools ");
                        flags.push_str(&shell_escape::escape(tool.into()));
                    }
                    for tool in &f.disallowed_tools {
                        flags.push_str(" --disallowedTools ");
                        flags.push_str(&shell_escape::escape(tool.into()));
                    }
                }
                flags
            }
            AgentType::Codex => String::new(),
            AgentType::OpenCode => String::new(),
            AgentType::Shoal | AgentType::Process => String::new(),
        };

        let model_flag = model
            .map(|m| {
                let model_ref = if agent_type == AgentType::OpenCode {
                    opencode_model_ref(m, effort)
                } else {
                    m.to_string()
                };
                format!(" --model {}", shell_escape::escape(model_ref.into()))
            })
            .unwrap_or_default();
        let effort_flag = if agent_type == AgentType::Claude {
            effort
                .map(|level| format!(" --effort {}", shell_escape::escape(level.into())))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let opencode_auto_flag = if agent_type == AgentType::OpenCode && yolo {
            " --auto"
        } else {
            ""
        };
        let one_shot_flag = if mode == super::InvocationMode::OneShot {
            agent_type.one_shot_flag()
        } else {
            ""
        };
        let one_shot_flag = if one_shot_flag.is_empty() {
            String::new()
        } else {
            format!(" {}", one_shot_flag)
        };

        // Claude's `-p --output-format json` envelope is captured directly by
        // redirecting its stdout. Codex and OpenCode report their own counters
        // through hooks instead (see `usage_source`), so only Claude needs the
        // output flag. Only a prompted one-shot Claude invocation that has an
        // invocation-owned usage file requests it.
        let usage_file = env_vars.get("EXOMONAD_INVOCATION_USAGE_FILE");
        let writes_claude_usage = agent_type == AgentType::Claude
            && mode == super::InvocationMode::OneShot
            && prompt_file.is_some()
            && usage_file.is_some();
        let usage_output_flag = if writes_claude_usage {
            " --output-format json"
        } else {
            ""
        };

        let agent_command = match (prompt_file, fork_session_id) {
            (Some(pf), Some(session_id)) => {
                let escaped_session = Self::escape_for_shell_command(session_id);
                let escaped_path = Self::escape_for_shell_command(&pf.display().to_string());
                match agent_type {
                    AgentType::Codex => Self::build_codex_command_for_agent(
                        agent_type.command(),
                        cwd,
                        Some(pf),
                        model,
                        effort,
                        Some(session_id),
                    ),
                    AgentType::OpenCode => {
                        format!(
                            "{} {} --standalone{} --session {} --fork{} \"$(cat {})\"",
                            cmd,
                            agent_type.prompt_flag(),
                            opencode_auto_flag,
                            escaped_session,
                            model_flag,
                            escaped_path
                        )
                    }
                    _ => {
                        format!(
                            "{}{}{}{}{}{} --resume {} --fork-session \"$(cat {})\"",
                            cmd,
                            one_shot_flag,
                            perms_flags,
                            model_flag,
                            effort_flag,
                            usage_output_flag,
                            escaped_session,
                            escaped_path
                        )
                    }
                }
            }
            (Some(pf), None) => {
                let escaped_path = Self::escape_for_shell_command(&pf.display().to_string());
                match agent_type {
                    AgentType::Codex => Self::build_codex_command_for_agent(
                        agent_type.command(),
                        cwd,
                        Some(pf),
                        model,
                        effort,
                        None,
                    ),
                    AgentType::OpenCode => {
                        format!(
                            "{} {} --standalone{}{} \"$(cat {})\"",
                            cmd,
                            agent_type.prompt_flag(),
                            opencode_auto_flag,
                            model_flag,
                            escaped_path
                        )
                    }
                    _ => format!(
                        "{}{}{}{}{}{} \"$(cat {})\"",
                        cmd,
                        one_shot_flag,
                        perms_flags,
                        model_flag,
                        effort_flag,
                        usage_output_flag,
                        escaped_path
                    ),
                }
            }
            _ => match agent_type {
                AgentType::Codex => Self::build_codex_command_for_agent(
                    agent_type.command(),
                    cwd,
                    None,
                    model,
                    effort,
                    fork_session_id,
                ),
                _ => format!("{}{}{}{}", cmd, perms_flags, model_flag, effort_flag),
            },
        };

        // Shell-prefix every entry in env_vars (`KEY=value KEY2=value2 ...`) ahead of the
        // agent command. This is the single propagation point that delivers everything
        // common_spawn_env adds — EXOMONAD_*, CHAINLINK_DB, TRACEPARENT, model API keys — to
        // the spawned agent process and every subprocess it forks. Both new_tmux_window_inner
        // and new_tmux_pane (worker panes) call build_agent_command, so this covers all five
        // agent runtimes uniformly. If a future agent type needs out-of-band propagation
        // (e.g., a per-process config file), wire it next to this prefix, not instead of it.
        let env_prefix = env_vars
            .iter()
            .map(|(k, v)| format!("{}={}", k, shell_escape::escape(v.into())))
            .collect::<Vec<_>>()
            .join(" ");
        let full_command = if env_prefix.is_empty() {
            agent_command
        } else {
            format!("{} {}", env_prefix, agent_command)
        };

        // Record the agent's own exit status before any wrapper that replaces
        // the last command's status. A `tee` pipeline below ends in tee, so the
        // status capture has to sit inside the pipeline rather than around it;
        // otherwise a failed agent would be reported as a clean tee exit.
        let escaped_exit_status_file = env_vars
            .get("EXOMONAD_INVOCATION_EXIT_FILE")
            .map(|path| Self::escape_for_shell_command(path));
        let full_command = if let Some(escaped_path) = escaped_exit_status_file.as_deref() {
            format!(
                "{}; status=$?; printf '%s\\n' \"$status\" > {}; exit \"$status\"",
                full_command, escaped_path
            )
        } else {
            full_command
        };

        // One-shot Claude writes its JSON usage envelope to stdout. `tee` keeps
        // that envelope visible in the pane, so the operator still sees the
        // final answer, while the invocation-owned file stays the authoritative
        // usage source. The agent status was already captured above; restore it
        // as this command's status instead of reporting tee's success.
        let full_command = if writes_claude_usage {
            let escaped_path = Self::escape_for_shell_command(
                usage_file.expect("checked when writes_claude_usage is true"),
            );
            let teed = format!("{{ {}; }} | tee {}", full_command, escaped_path);
            match escaped_exit_status_file.as_deref() {
                Some(escaped_status) => format!(
                    "{}; status=$(cat {} 2>/dev/null); exit \"${{status:-1}}\"",
                    teed, escaped_status
                ),
                None => teed,
            }
        } else {
            full_command
        };

        // Retire any previous invocation's source before the harness starts, so
        // an absent or failed source can never inherit stale numbers. This runs
        // for every harness that carries the env var; one-shot Claude, the
        // Codex Stop hook, and the OpenCode terminal hook write the file back.
        // It is deliberately not scoped to Claude alone: since Codex and
        // OpenCode also own this file, scoping the retirement to Claude would
        // let a Codex or OpenCode launch inherit the previous invocation's
        // numbers whenever its own hook reports none.
        //
        // The retirement is prepended last and therefore runs before the tee
        // pipeline starts. Inside it, `rm` and `tee` would run concurrently and
        // tee could open the file before rm unlinked it, leaving the envelope in
        // an unlinked inode. For the same reason the redirect this replaced was
        // already broken: `{ rm -f U; cmd; } > U` opens U first and then deletes
        // it, so one-shot Claude usage was never actually captured.
        let full_command = if let Some(usage_file) = usage_file {
            let escaped_path = Self::escape_for_shell_command(usage_file);
            format!("rm -f {}; {}", escaped_path, full_command)
        } else {
            full_command
        };

        // Wrap in nix develop shell if flake.nix exists in cwd
        let full_command = if cwd.join("flake.nix").exists() {
            info!("Wrapping agent command in nix develop shell");
            let escaped = full_command.replace('\'', "'\\''");
            format!("nix develop -c sh -c '{}'", escaped)
        } else {
            full_command
        };

        // Preserve the worker's diagnostic output for the invocation-finished
        // event. The monitor reads and bounds this file after the tmux target exits.
        if let Some(stderr_file) = env_vars.get("EXOMONAD_INVOCATION_STDERR_FILE") {
            let escaped_path = Self::escape_for_shell_command(stderr_file);
            format!("{{ {}; }} 2> {}", full_command, escaped_path)
        } else {
            full_command
        }
    }

    #[allow(dead_code)]
    pub(crate) fn build_codex_command(
        worktree_dir: &Path,
        prompt_file: Option<&Path>,
        model: Option<&str>,
        fork_session_id: Option<&str>,
    ) -> String {
        Self::build_codex_command_with_effort(
            worktree_dir,
            prompt_file,
            model,
            None,
            fork_session_id,
        )
    }

    pub(crate) fn build_codex_command_with_effort(
        worktree_dir: &Path,
        prompt_file: Option<&Path>,
        model: Option<&str>,
        effort: Option<&str>,
        fork_session_id: Option<&str>,
    ) -> String {
        Self::build_codex_command_for_agent(
            "codex",
            worktree_dir,
            prompt_file,
            model,
            effort,
            fork_session_id,
        )
    }

    fn build_codex_command_for_agent(
        command: &str,
        worktree_dir: &Path,
        prompt_file: Option<&Path>,
        model: Option<&str>,
        effort: Option<&str>,
        fork_session_id: Option<&str>,
    ) -> String {
        let escaped_dir = Self::escape_for_shell_command(&worktree_dir.display().to_string());
        let model_flag = model
            .map(|model| format!(" --model {}", shell_escape::escape(model.into())))
            .unwrap_or_default();
        let effort_flag = effort
            .map(|level| format!(" -c model_reasoning_effort=\"{}\"", level))
            .unwrap_or_default();

        match fork_session_id {
            Some(session_id) => format!(
                "{} fork {} --dangerously-bypass-approvals-and-sandbox --cd {}{}{}",
                command,
                Self::escape_for_shell_command(session_id),
                escaped_dir,
                model_flag,
                effort_flag
            ),
            None => {
                let prompt = prompt_file
                    .map(|path| {
                        format!(
                            " \"$(cat {})\"",
                            Self::escape_for_shell_command(&path.display().to_string())
                        )
                    })
                    .unwrap_or_default();
                format!(
                    "{} --dangerously-bypass-approvals-and-sandbox --cd {}{}{}{}",
                    command, escaped_dir, model_flag, effort_flag, prompt
                )
            }
        }
    }

    /// Write a prompt to a temp file and return the absolute path.
    /// Files are written to `.exo/tmp/` in the project directory.
    /// Uses UUID filenames to avoid races when multiple agents spawn concurrently.
    pub(crate) async fn write_prompt_file(
        project_dir: &Path,
        agent_name: &str,
        prompt: &str,
    ) -> Result<PathBuf> {
        let tmp_dir = project_dir.join(".exo/tmp");
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .context("Failed to create .exo/tmp/")?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = tmp_dir.join(format!("prompt-{}-{}.txt", ts, std::process::id()));
        tokio::fs::write(&path, prompt)
            .await
            .context("Failed to write prompt file")?;
        info!(path = %path.display(), agent = %agent_name, "Wrote prompt to temp file");
        Ok(path)
    }

    fn default_model_for_spawn(&self, agent_type: AgentType, role: Option<&str>) -> Option<&str> {
        if role == Some("reviewer") {
            None
        } else if matches!(agent_type, AgentType::OpenCode | AgentType::Codex) {
            self.spawn_agent_model()
        } else {
            None
        }
    }

    fn default_effort_for_spawn(&self, role: Option<&str>) -> Option<&str> {
        self.effort_for_role(role.unwrap_or("worker"))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_tmux_window_inner(
        &self,
        name: &str,
        cwd: &Path,
        agent_type: AgentType,
        prompt: Option<&str>,
        env_vars: HashMap<String, String>,
        fork_session_id: Option<&str>,
        claude_flags: Option<&ClaudeSpawnFlags>,
        role: Option<&str>,
        model_override: Option<&str>,
        effort_override: Option<&str>,
    ) -> Result<super::tmux_ipc::WindowId> {
        info!(name, cwd = %cwd.display(), agent_type = ?agent_type, fork = fork_session_id.is_some(), "Creating tmux window");

        // Write prompt to file to avoid shell quoting issues
        let prompt_file = match prompt {
            Some(p) => Some(Self::write_prompt_file(self.project_dir(), name, p).await?),
            None => None,
        };

        let full_command = self.build_launch_command(
            agent_type,
            prompt_file.as_deref(),
            fork_session_id,
            &env_vars,
            cwd,
            claude_flags,
            role,
            model_override,
            effort_override,
            true,
        );
        self.new_tmux_window_with_command(name, cwd, &full_command)
            .await
    }

    /// Open a tmux window that runs the already-built launch command.
    pub(crate) async fn new_tmux_window_with_command(
        &self,
        name: &str,
        cwd: &Path,
        full_command: &str,
    ) -> Result<super::tmux_ipc::WindowId> {
        let _dispatch = self
            .acquire_dispatch_permit("start an agent in a tmux window")
            .await?;
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let tmux = self.tmux()?;
        let window_name = name.to_string();
        let window_cwd = cwd.to_path_buf();
        tmux.new_window(&window_name, &window_cwd, &shell, full_command)
            .await
            .context("Failed to create tmux window")
    }

    /// Resolve a leaf's model and effort from its spawn options and build the
    /// launch command it will run. Kept separate so the launch-command boundary
    /// can be tested starting from `SpawnLeafOptions.model`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn leaf_launch_command(
        &self,
        agent_type: AgentType,
        role: &str,
        options: &SpawnLeafOptions,
        prompt_file: Option<&Path>,
        env_vars: &HashMap<String, String>,
        cwd: &Path,
    ) -> String {
        let (model, effort) = if options.role_route.is_some() {
            (options.model.clone(), options.effort.clone())
        } else {
            (
                self.effective_model_for(agent_type, role, options.model.as_deref()),
                self.effective_effort_for(role, options.effort.as_deref()),
            )
        };
        self.build_launch_command(
            agent_type,
            prompt_file,
            None,
            env_vars,
            cwd,
            Some(&options.claude_flags),
            Some(role),
            model.as_deref(),
            effort.as_deref(),
            options.role_route.is_none(),
        )
    }

    /// Build the shell command a spawned window will run, resolving the model
    /// and effort from the per-spawn override or the static per-role default.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_launch_command(
        &self,
        agent_type: AgentType,
        prompt_file: Option<&Path>,
        fork_session_id: Option<&str>,
        env_vars: &HashMap<String, String>,
        cwd: &Path,
        claude_flags: Option<&ClaudeSpawnFlags>,
        role: Option<&str>,
        model_override: Option<&str>,
        effort_override: Option<&str>,
        use_role_defaults: bool,
    ) -> String {
        let model = model_override.or_else(|| {
            if use_role_defaults {
                self.default_model_for_spawn(agent_type, role)
            } else {
                None
            }
        });
        Self::build_agent_command_with_effort(
            agent_type,
            prompt_file,
            fork_session_id,
            env_vars,
            cwd,
            claude_flags,
            self.yolo,
            model,
            if use_role_defaults {
                effort_override.or_else(|| self.default_effort_for_spawn(role))
            } else {
                effort_override
            },
            super::InvocationMode::from_role(role),
        )
    }

    pub(crate) async fn get_tmux_windows(&self) -> Result<Vec<String>> {
        debug!("Querying tmux window names via direct IPC");
        let tmux = match self.tmux() {
            Ok(t) => t,
            Err(e) => {
                warn!("Failed to get tmux IPC client for list-windows: {}", e);
                return Ok(Vec::new());
            }
        };

        let result = timeout(TMUX_TIMEOUT, tmux.list_windows())
            .await
            .map_err(|_| {
                anyhow!(
                    "tmux list-windows timed out after {}s",
                    TMUX_TIMEOUT.as_secs()
                )
            })?;

        match result {
            Ok(windows) => Ok(windows.into_iter().map(|w| w.window_name).collect()),
            Err(e) => {
                warn!("tmux list-windows IPC failed, assuming no windows: {}", e);
                Ok(Vec::new())
            }
        }
    }

    /// Check if a tmux window with the given display name exists.
    pub(crate) async fn is_tmux_window_alive(&self, display_name: &str) -> bool {
        self.get_tmux_windows()
            .await
            .unwrap_or_default()
            .iter()
            .any(|window| window == display_name)
    }

    pub(crate) async fn close_tmux_window(&self, name: &str) -> Result<()> {
        info!(name, "Closing tmux window");

        let tmux = self.tmux()?;
        let window_name = name.to_string();

        let window_id = {
            let windows = tmux.list_windows().await?;
            windows
                .into_iter()
                .find(|w| w.window_name == window_name)
                .map(|w| w.window_id)
                .ok_or_else(|| anyhow!("Window not found: {}", window_name))?
        };

        let tmux = self.tmux()?;
        timeout(TMUX_TIMEOUT, tmux.kill_window(&window_id))
            .await
            .map_err(|_| {
                anyhow::Error::new(TimeoutError {
                    message: format!(
                        "tmux kill-window timed out after {}s",
                        TMUX_TIMEOUT.as_secs()
                    ),
                })
            })??;

        info!(name, "tmux kill-window successful");
        Ok(())
    }

    pub(crate) async fn verify_tmux_window_startup(
        &self,
        window_id: &super::tmux_ipc::WindowId,
    ) -> Result<()> {
        let tmux = self.tmux()?;
        let ready = timeout(
            super::INVOCATION_STARTUP_TIMEOUT,
            tmux.wait_for_window(window_id, super::INVOCATION_STARTUP_TIMEOUT),
        )
        .await
        .map_err(|_| {
            anyhow::Error::new(TimeoutError {
                message: format!(
                    "tmux startup readiness timed out after {}s",
                    super::INVOCATION_STARTUP_TIMEOUT.as_secs()
                ),
            })
        })??;
        if matches!(
            super::tmux_ipc::classify_window_startup(ready),
            super::tmux_ipc::WindowStartupStatus::ExitedBeforeReady
        ) {
            anyhow::bail!(
                "tmux window {} exited before startup readiness was confirmed",
                window_id
            );
        }
        Ok(())
    }

    pub(crate) async fn kill_tmux_window_id(
        &self,
        window_id: &super::tmux_ipc::WindowId,
    ) -> Result<()> {
        let tmux = self.tmux()?;
        timeout(TMUX_TIMEOUT, tmux.kill_window(window_id))
            .await
            .map_err(|_| {
                anyhow::Error::new(TimeoutError {
                    message: format!(
                        "tmux kill-window timed out after {}s",
                        TMUX_TIMEOUT.as_secs()
                    ),
                })
            })??;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_tmux_pane(
        &self,
        name: &str,
        cwd: &Path,
        agent_type: AgentType,
        prompt: Option<&str>,
        env_vars: HashMap<String, String>,
        parent_window_name: Option<&str>,
        claude_flags: Option<&ClaudeSpawnFlags>,
        model_override: Option<&str>,
        effort_override: Option<&str>,
        use_role_defaults: bool,
    ) -> Result<(super::tmux_ipc::PaneId, String)> {
        let _dispatch = self
            .acquire_dispatch_permit("start a worker in a tmux pane")
            .await?;
        info!(name, cwd = %cwd.display(), agent_type = ?agent_type, parent = ?parent_window_name, "Creating tmux pane");

        // Write prompt to file to avoid shell quoting issues
        let prompt_file = match prompt {
            Some(p) => Some(Self::write_prompt_file(self.project_dir(), name, p).await?),
            None => None,
        };

        let model = model_override.or_else(|| {
            if use_role_defaults {
                match agent_type {
                    AgentType::OpenCode | AgentType::Codex => self.spawn_agent_model(),
                    _ => None,
                }
            } else {
                None
            }
        });
        let full_command = Self::build_agent_command_with_effort(
            agent_type,
            prompt_file.as_deref(),
            None,
            &env_vars,
            cwd,
            claude_flags,
            self.yolo,
            model,
            if use_role_defaults {
                effort_override.or_else(|| self.effort_for_role("worker"))
            } else {
                effort_override
            },
            super::InvocationMode::OneShot,
        );
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
        let tmux = self.tmux()?;

        // Find parent window ID by name
        let target_window = if let Some(wname) = parent_window_name {
            let wname = wname.to_string();
            let windows = tmux
                .list_windows()
                .await
                .context("Failed to list tmux windows")?;
            windows
                .iter()
                .find(|w| w.window_name == wname)
                .map(|w| w.window_id.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "No tmux window found matching '{}' — cannot create pane",
                        wname
                    )
                })?
        } else {
            // Default to first window if no name provided
            let windows = tmux
                .list_windows()
                .await
                .context("Failed to list tmux windows")?;
            windows
                .first()
                .map(|w| w.window_id.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "No windows found in session {} — cannot create pane",
                        tmux.session_name()
                    )
                })?
        };

        let pane_cwd = cwd.to_path_buf();
        let pane_id = tmux
            .split_window(&target_window, &pane_cwd, &shell, &full_command)
            .await
            .context("Failed to create tmux pane")?;

        // Rebalance panes into a grid after each split to prevent
        // exponential height decay (60 → 29 → 14 → 6 → 2 → 1 lines).
        if let Err(e) = tmux
            .select_layout(&target_window, crate::domain::TmuxLayout::Tiled)
            .await
        {
            tracing::warn!(error = %e, "Failed to apply tiled layout (non-fatal)");
        }

        info!(name, pane_id = %pane_id, "Successfully created tmux pane");
        Ok((pane_id, full_command))
    }

    /// Write MCP config for the agent directory.
    ///
    /// Claude agents get `.mcp.json`.
    /// Codex agents get `.codex/config.toml`; shared hooks live in Codex user config.
    /// Uses stdio transport via `exomonad mcp-stdio`.
    pub(crate) async fn write_agent_mcp_config(
        &self,
        _effective_dir: &Path,
        agent_dir: &Path,
        agent_type: AgentType,
        role: &crate::domain::Role,
    ) -> Result<()> {
        self.write_agent_mcp_config_with_route(
            _effective_dir,
            agent_dir,
            agent_type,
            role,
            RoleRouteLaunchSettings {
                model: None,
                effort: None,
                route_bound: false,
            },
        )
        .await
    }

    pub(crate) async fn write_agent_mcp_config_with_route(
        &self,
        _effective_dir: &Path,
        agent_dir: &Path,
        agent_type: AgentType,
        role: &crate::domain::Role,
        route_settings: RoleRouteLaunchSettings<'_>,
    ) -> Result<()> {
        let agent_name = agent_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        let mcp_content = Self::generate_mcp_config(
            agent_name,
            agent_type,
            role.as_str(),
            &self.wasm_name,
            &self.extra_mcp_servers,
        );

        match agent_type {
            AgentType::Claude => {
                fs::write(agent_dir.join(".mcp.json"), mcp_content).await?;
                info!(agent_dir = %agent_dir.display(), role = %role.as_str(), "Wrote .mcp.json for Claude agent");
            }
            AgentType::Process => {} // No MCP config for process companions
            AgentType::Shoal => {
                let exo_dir = agent_dir.join(".exo");
                fs::create_dir_all(&exo_dir).await?;
                fs::write(exo_dir.join("mcp.json"), mcp_content).await?;
                info!(agent_dir = %agent_dir.display(), role = %role.as_str(), "Wrote .exo/mcp.json for Shoal agent");
            }
            AgentType::OpenCode => {
                let role_context = self.runtime_role_context(role)?;
                let opencode_config = generate_opencode_agent_settings(
                    agent_name,
                    role.as_str(),
                    &self.extra_mcp_servers,
                    &role_context,
                    if route_settings.route_bound {
                        route_settings.effort
                    } else {
                        route_settings
                            .effort
                            .or_else(|| self.effort_for_role(role.as_str()))
                    },
                );
                fs::write(
                    agent_dir.join("opencode.json"),
                    serde_json::to_string_pretty(&opencode_config)?,
                )
                .await?;
                write_opencode_agent_plugin_files(agent_dir).await?;
                info!(agent_dir = %agent_dir.display(), role = %role.as_str(), "Wrote opencode.json and plugin for OpenCode agent");
            }
            AgentType::Codex => {
                let model = if route_settings.route_bound {
                    route_settings.model
                } else {
                    route_settings.model.or_else(|| {
                        if role.as_str() == "reviewer" {
                            self.reviewer_model.as_deref()
                        } else {
                            self.spawn_agent_model()
                        }
                    })
                };
                self.write_codex_config_files_with_effort(
                    agent_dir,
                    role,
                    &AgentName::try_from_str(agent_name)
                        .expect("validated string input is non-empty"),
                    RoleRouteLaunchSettings {
                        model,
                        ..route_settings
                    },
                    &self.extra_mcp_servers,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Provision the Codex configuration for one agent through the single
    /// lifecycle contract shared by leaves, workers, reviewers, and companions.
    ///
    /// Renders `<dir>/.codex/config.toml`, grants Codex project trust, and
    /// installs the matching hook trust. Nothing else may write a Codex config:
    /// a config written outside the lifecycle has no trust state, so Codex
    /// fires "3 hooks need review" on first tool use.
    #[cfg(test)]
    pub(crate) async fn write_codex_config_files(
        &self,
        dir: &Path,
        role: &crate::domain::Role,
        agent_name: &AgentName,
        model: Option<&str>,
        extra_mcp_servers: &HashMap<String, serde_json::Value>,
    ) -> Result<()> {
        self.write_codex_config_files_with_effort(
            dir,
            role,
            agent_name,
            RoleRouteLaunchSettings {
                model,
                effort: None,
                route_bound: false,
            },
            extra_mcp_servers,
        )
        .await
    }

    pub(crate) async fn write_codex_config_files_with_effort(
        &self,
        dir: &Path,
        role: &crate::domain::Role,
        agent_name: &AgentName,
        route_settings: RoleRouteLaunchSettings<'_>,
        extra_mcp_servers: &HashMap<String, serde_json::Value>,
    ) -> Result<()> {
        let role_context = self.runtime_role_context(role)?;
        let exomonad_binary = crate::util::find_exomonad_binary();
        let spec = codex_lifecycle::CodexAgentSpec {
            agent_dir: dir,
            agent_name: agent_name.as_str(),
            role: role.as_str(),
            role_context: Some(&role_context),
            model: route_settings.model,
            effort: if route_settings.route_bound {
                route_settings.effort
            } else {
                route_settings
                    .effort
                    .or_else(|| self.effort_for_role(role.as_str()))
            },
            extra_mcp_servers,
            exomonad_binary: &exomonad_binary,
        };
        let provisioned = codex_lifecycle::provision_codex_agent(&spec)
            .with_context(|| format!("Failed to provision Codex config in {}", dir.display()))?;
        info!(
            agent_dir = %dir.display(),
            role = %role.as_str(),
            path = %provisioned.config_path.display(),
            codex_user_config = ?provisioned.user_config_path,
            "Provisioned .codex/config.toml and Codex trust for Codex agent"
        );
        Ok(())
    }

    /// Symlink server socket into worktree so agents find it without walk-up.
    pub(crate) async fn create_socket_symlink(&self, worktree_path: &Path) {
        let source = self.server_socket_source();
        let target_dir = worktree_path.join(".exo");
        let target = target_dir.join("server.sock");

        if let Err(e) = tokio::fs::create_dir_all(&target_dir).await {
            warn!(path = %target_dir.display(), error = %e, "Failed to create .exo/ in worktree");
            return;
        }

        // Ensure worktree .exo/ has a .gitignore so runtime artifacts don't cause
        // untracked file warnings (which force `git worktree remove --force`).
        let gitignore = target_dir.join(".gitignore");
        if !gitignore.exists() {
            if let Err(e) = tokio::fs::write(
                &gitignore,
                "# Runtime artifacts\nserver.sock\nserver.pid\ntmp/\n",
            )
            .await
            {
                tracing::warn!(path = %gitignore.display(), error = %e, "Failed to write .gitignore");
            }
        }

        if let Err(e) = tokio::fs::create_dir_all(target_dir.join("tmp")).await {
            warn!(
                path = %target_dir.join("tmp").display(),
                error = %e,
                "Failed to create .exo/tmp in worktree"
            );
        }

        if let Err(e) = tokio::fs::remove_file(&target).await {
            tracing::debug!(path = %target.display(), error = %e, "Could not remove old socket symlink");
        }

        match tokio::fs::symlink(&source, &target).await {
            Ok(()) => info!(
                source = %source.display(),
                target = %target.display(),
                "Symlinked server socket into worktree"
            ),
            Err(e) => warn!(
                source = %source.display(),
                target = %target.display(),
                error = %e,
                "Failed to symlink server socket"
            ),
        }
    }

    fn server_socket_source(&self) -> PathBuf {
        let project_dir = self.project_dir();
        let absolute_project_dir = project_dir.canonicalize().unwrap_or_else(|_| {
            if project_dir.is_absolute() {
                project_dir.to_path_buf()
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(project_dir)
            }
        });
        absolute_project_dir.join(".exo/server.sock")
    }

    /// Resolve role context file with two-tier fallback: project-local > global.
    pub(crate) fn resolve_role_context(&self, role: &crate::domain::Role) -> Option<PathBuf> {
        resolve_role_context_path(self.project_dir(), &self.wasm_name, role.as_str())
    }

    /// Generate MCP configuration JSON for an agent using stdio transport.
    ///
    /// `extra_mcp_servers` are merged into the `mcpServers` object alongside the
    /// core exomonad entry, giving spawned agents access to the same extra servers
    /// (e.g. metacog, notebooklm) configured in the project's `config.toml`.
    pub(crate) fn generate_mcp_config(
        name: &str,
        agent_type: AgentType,
        role: &str,
        _wasm_name: &str,
        extra_mcp_servers: &HashMap<String, serde_json::Value>,
    ) -> String {
        match agent_type {
            AgentType::Claude => {
                let mut config = serde_json::json!({
                    "mcpServers": {
                        "exomonad": {
                            "type": "stdio",
                            "command": "exomonad",
                            "args": ["mcp-stdio", "--role", role, "--name", name]
                        }
                    }
                });
                if let Some(servers) = config["mcpServers"].as_object_mut() {
                    for (k, v) in extra_mcp_servers {
                        servers.insert(k.clone(), v.clone());
                    }
                }
                serde_json::to_string_pretty(&config).unwrap()
            }
            AgentType::Shoal => serde_json::to_string_pretty(&serde_json::json!({
                "command": "exomonad",
                "args": ["mcp-stdio", "--role", role, "--name", name]
            }))
            .unwrap(),
            AgentType::OpenCode => {
                let mut config = serde_json::json!({
                    "mcp": {
                        "exomonad": {
                            "type": "local",
                            "command": ["exomonad", "mcp-stdio", "--role", role, "--name", name]
                        }
                    }
                });
                if let Some(mcp) = config["mcp"].as_object_mut() {
                    for (k, v) in extra_mcp_servers {
                        mcp.insert(k.clone(), v.clone());
                    }
                }
                serde_json::to_string_pretty(&config).unwrap()
            }
            AgentType::Codex => String::new(),
            AgentType::Process => String::new(),
        }
    }

    /// Build the initial prompt for a spawned agent.
    pub(crate) fn build_initial_prompt(
        issue_id: &str,
        title: &str,
        body: &str,
        labels: &[String],
        issue_url: &str,
    ) -> String {
        let labels_str = if labels.is_empty() {
            "None".to_string()
        } else {
            labels
                .iter()
                .map(|l| format!("`{}`", l))
                .collect::<Vec<_>>()
                .join(", ")
        };

        format!(
            r###"# Issue #{issue_id}: {title}

**Issue URL:** {issue_url}
**Labels:** {labels_str}

## Description

{body}"###,
            issue_id = issue_id,
            title = title,
            issue_url = issue_url,
            labels_str = labels_str,
            body = body,
        )
    }

    /// Escape a string for safe use in shell command with single quotes.
    ///
    /// Wraps the string in single quotes and escapes any embedded single quotes.
    /// Used for fork_session_id (branch names). Prompts use file-based passing instead.
    ///
    /// Example: "user's issue" -> "'user'\''s issue'"
    pub(crate) fn escape_for_shell_command(s: &str) -> String {
        // Replace ' with '\'' (end quote, escaped quote, start quote)
        let escaped = s.replace('\'', r"'\''");
        format!("'{}'", escaped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_tracing::global_test_event_sink;
    use super::*;
    use exomonad_test_support::TmuxTestServer;
    #[allow(clippy::upper_case_acronyms)]
    type ACS = AgentControlService<crate::services::Services>;

    #[test]
    fn test_escape_for_shell_command_simple() {
        assert_eq!(
            ACS::escape_for_shell_command("hello world"),
            "'hello world'"
        );
    }

    #[test]
    fn test_escape_for_shell_command_with_quote() {
        // Standard shell escaping: end quote, escaped quote, start quote
        // 'user'\''s issue' = 'user' + \' + 's issue'
        assert_eq!(
            ACS::escape_for_shell_command("user's issue"),
            r"'user'\''s issue'"
        );
    }

    #[test]
    fn test_escape_for_shell_command_shell_chars() {
        let result = ACS::escape_for_shell_command("Test $VAR and `code`");
        assert!(result.contains("$VAR"));
        assert!(result.contains("`code`"));
        assert_eq!(result, "'Test $VAR and `code`'");
    }

    #[test]
    fn test_build_initial_prompt_format() {
        let prompt = ACS::build_initial_prompt(
            "123",
            "Fix the bug",
            "Description",
            &["bug".to_string(), "priority".to_string()],
            "https://github.com/owner/repo/issues/123",
        );

        assert!(prompt.contains("# Issue #123: Fix the bug"));
        assert!(prompt.contains("Description"));
        assert!(prompt.contains("https://github.com/owner/repo/issues/123"));
        assert!(prompt.contains("**Labels:** `bug`, `priority`"));
    }

    #[test]
    fn test_build_initial_prompt_no_labels() {
        let prompt = ACS::build_initial_prompt(
            "123",
            "Fix the bug",
            "Description",
            &[],
            "https://github.com/owner/repo/issues/123",
        );

        assert!(prompt.contains("**Labels:** None"));
    }

    #[test]
    fn test_claude_mcp_config_format() {
        let config = ACS::generate_mcp_config(
            "test-claude",
            AgentType::Claude,
            "tl",
            "devswarm",
            &HashMap::new(),
        );
        let parsed: serde_json::Value = serde_json::from_str(&config).unwrap();
        assert_eq!(parsed["mcpServers"]["exomonad"]["type"], "stdio");
        assert_eq!(parsed["mcpServers"]["exomonad"]["command"], "exomonad");
        let args = parsed["mcpServers"]["exomonad"]["args"].as_array().unwrap();
        assert_eq!(
            args,
            &["mcp-stdio", "--role", "tl", "--name", "test-claude"]
        );
    }

    #[test]
    fn test_opencode_worker_settings_use_worker_instructions() {
        let settings = ACS::generate_opencode_tl_settings("test-worker", "worker", &HashMap::new());
        let command = settings["mcp"]["exomonad"]["command"]
            .as_array()
            .expect("OpenCode MCP command must be an array");
        assert_eq!(command[2], "--role");
        assert_eq!(command[3], "worker");
        assert_eq!(command[4], "--name");
        assert_eq!(command[5], "test-worker");

        let instructions = settings["instructions"]
            .as_array()
            .expect("instructions must be an array")[0]
            .as_str()
            .expect("first instruction entry must be a string");

        assert!(instructions.contains("# ExoMonad Worker Agent Protocol"));
        assert!(instructions.contains("chainlink_session_work"));
        assert!(instructions.contains("chainlink_session_end"));
        assert!(instructions.contains("notify_parent"));
        assert!(instructions.contains("review-stuck"));
        assert!(instructions.contains("Never create Chainlink issues"));
        assert!(!instructions.contains("# ExoMonad Dev Agent Protocol"));
        assert!(!instructions.contains("file_pr"));
    }

    #[test]
    fn test_opencode_tl_settings_define_chainlink_review_ownership() {
        let context_path = Path::new("/tmp/sentinel-root.md");
        let settings = ACS::generate_opencode_root_settings_with_context(
            "test-tl",
            context_path,
            &HashMap::new(),
            None,
        );
        let instructions = settings["instructions"]
            .as_array()
            .expect("instructions must be an array")[0]
            .as_str()
            .expect("first instruction entry must be a string");

        assert_eq!(instructions, "/tmp/sentinel-root.md");
    }

    #[test]
    fn test_opencode_dev_settings_keep_dev_instructions() {
        let settings = ACS::generate_opencode_tl_settings("test-dev", "dev", &HashMap::new());
        let instructions = settings["instructions"]
            .as_array()
            .expect("instructions must be an array")[0]
            .as_str()
            .expect("first instruction entry must be a string");

        assert!(instructions.contains("# ExoMonad Dev Agent Protocol"));
        assert!(instructions.contains("file_pr"));
        assert!(instructions.contains("check_inbox"));
        assert!(!instructions.contains("# ExoMonad Worker Agent Protocol"));
        assert!(instructions.contains("chainlink_session_work"));
    }

    #[tokio::test]
    async fn test_write_agent_mcp_config_opencode_writes_full_config_and_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("test-opencode-dev");
        fs::create_dir_all(&agent_dir).await.unwrap();

        let service = ACS::new(std::sync::Arc::new(crate::services::Services::test()));
        service
            .write_agent_mcp_config(
                dir.path(),
                &agent_dir,
                AgentType::OpenCode,
                &crate::domain::Role::dev(),
            )
            .await
            .unwrap();

        let opencode_json = fs::read_to_string(agent_dir.join("opencode.json"))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&opencode_json).unwrap();
        assert_eq!(parsed["plugin"][0], "./.exo/opencode-plugin");
        assert!(parsed["instructions"][0]
            .as_str()
            .unwrap()
            .contains("# ExoMonad Dev Agent Protocol"));
        assert!(parsed["instructions"][0]
            .as_str()
            .unwrap()
            .contains("Call `check_inbox`"));
        assert!(agent_dir.join(".exo/opencode-plugin/index.ts").exists());
        assert!(agent_dir.join(".exo/opencode-plugin/package.json").exists());
    }

    #[tokio::test]
    async fn test_opencode_context_missing_fails_config_generation() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let service = AgentControlService::new(test_services(project_dir.clone()));
        let agent_dir = project_dir.join("missing-context-agent");
        fs::create_dir_all(&agent_dir).await.unwrap();

        let error = service
            .write_agent_mcp_config(
                &project_dir,
                &agent_dir,
                AgentType::OpenCode,
                &crate::domain::Role::shoal(),
            )
            .await
            .expect_err("missing role context must fail OpenCode config generation");

        assert!(error.to_string().contains("Missing role context"));
    }

    fn test_services(project_dir: PathBuf) -> Arc<crate::services::Services> {
        let git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir;
        services.git_wt = git_wt;
        Arc::new(services)
    }

    fn ordered_epoch_service(project_dir: &Path) -> AgentControlService<crate::services::Services> {
        AgentControlService::new(test_services(project_dir.to_path_buf()))
    }

    fn persist_test_readable_controller_target(project_dir: &Path, epoch: &str) {
        let root = project_dir.join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).expect("create test root checkpoint directory");
        let target = super::ControllerPaneOwnership {
            schema_version: 1,
            controller_epoch: epoch.to_string(),
            run_id: "root".to_string(),
            tmux_session: "test-session".to_string(),
            window_id: super::super::tmux_ipc::WindowId::parse("@1").unwrap(),
            pane_id: super::super::tmux_ipc::PaneId::parse("%1").unwrap(),
            pane_pid: 1234,
            pane_start_ticks: 5678,
            tmux_server_pid: 9012,
            tmux_server_start_ticks: 3456,
        };
        std::fs::write(
            super::controller_lifecycle::controller_ownership_path(project_dir),
            serde_json::to_vec(&target).unwrap(),
        )
        .expect("write readable test controller target");
    }

    #[test]
    fn ordered_sub_tl_route_requires_one_existing_tl_window() {
        use super::super::tmux_ipc::{PaneId, WindowId, WindowInfo};

        let make_window = |id: &str, name: &str| WindowInfo {
            window_id: WindowId::parse(id).unwrap(),
            window_name: name.to_owned(),
            pane_id: PaneId::parse("%7").unwrap(),
        };
        let one = vec![make_window("@1", "TL"), make_window("@2", "Server")];
        assert_eq!(
            select_ordered_sub_tl_window(&one)
                .unwrap()
                .window_id
                .as_str(),
            "@1"
        );
        assert!(select_ordered_sub_tl_window(&[])
            .err()
            .expect("missing TL window is rejected")
            .to_string()
            .contains("no existing TL tmux window"));
        let ambiguous = vec![make_window("@1", "TL"), make_window("@2", "TL")];
        assert!(select_ordered_sub_tl_window(&ambiguous)
            .err()
            .expect("multiple TL windows are rejected")
            .to_string()
            .contains("ambiguous"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_routing_uses_exact_persisted_target_not_window_name() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "renamed-controller");
        persist_test_controller_ownership(&project_dir, &tmux.session, &target).await;
        let service = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target).await;

        let route = service
            .ordered_sub_tl_routing()
            .await
            .expect("exact persisted controller target is used after a rename");
        assert_eq!(route.window_id.as_ref(), Some(&target));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_routing_refuses_a_named_window_without_controller_ownership() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir).await);
        let service =
            AgentControlService::new(Arc::new(services)).with_tmux_session(tmux.session.clone());

        let error = service
            .ordered_sub_tl_routing()
            .await
            .expect_err("a display name cannot authorize controller routing");
        assert!(
            format!("{error:#}").contains("exact root controller ownership is unavailable"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn ordered_sub_tl_controller_epoch_records_the_readable_target_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        persist_test_readable_controller_target(&project_dir, "epoch-readable");
        let service = ordered_epoch_service(&project_dir);
        let agent_name = AgentName::try_from_str("ordered-epoch").unwrap();

        let epoch = service
            .ordered_sub_tl_controller_epoch(&agent_name, Some("prior-invocation"))
            .await
            .expect("a readable controller target yields its epoch");

        assert_eq!(epoch.as_deref(), Some("epoch-readable"));
    }

    #[tokio::test]
    async fn ordered_sub_tl_controller_epoch_records_none_for_an_absent_target_and_logs_why() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let service = ordered_epoch_service(&project_dir);
        let agent_name = AgentName::try_from_str("ordered-epoch-absent").unwrap();
        let sink = global_test_event_sink().clone();

        let epoch = service
            .ordered_sub_tl_controller_epoch(&agent_name, Some("prior-invocation"))
            .await
            .expect("an absent controller target records no epoch");

        assert_eq!(epoch, None);
        let captured = sink.lock().unwrap().join("\n");
        let logs = captured
            .lines()
            .filter(|line| line.contains("ordered-epoch-absent"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(logs.contains("LEVEL_Level(Warn)"), "{logs}");
        assert!(
            logs.contains("found no controller target and records no controller epoch"),
            "{logs}"
        );
        assert!(logs.contains("prior-invocation"), "{logs}");
        assert!(logs.contains("error_chain"), "{logs}");
    }

    #[tokio::test]
    async fn ordered_sub_tl_controller_epoch_refuses_a_malformed_target() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let root = project_dir.join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            super::controller_lifecycle::controller_ownership_path(&project_dir),
            b"{not-json",
        )
        .unwrap();
        let service = ordered_epoch_service(&project_dir);
        let agent_name = AgentName::try_from_str("ordered-epoch-malformed").unwrap();
        let sink = global_test_event_sink().clone();

        let error = service
            .ordered_sub_tl_controller_epoch(&agent_name, Some("prior-invocation"))
            .await
            .expect_err("a malformed controller target must fail closed");

        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .expect("the epoch failure carries a provisioning failure")
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert!(
            format!("{error:#}").contains("controller target is unreadable or malformed"),
            "{error:#}"
        );
        let captured = sink.lock().unwrap().join("\n");
        let logs = captured
            .lines()
            .filter(|line| line.contains("ordered-epoch-malformed"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(logs.contains("LEVEL_Level(Warn)"), "{logs}");
        assert!(
            logs.contains("the controller target is unreadable or malformed"),
            "{logs}"
        );
        assert!(logs.contains("prior-invocation"), "{logs}");
        assert!(logs.contains("error_chain"), "{logs}");
    }

    #[tokio::test]
    async fn ordered_sub_tl_controller_epoch_refuses_an_unreadable_target() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        std::fs::create_dir_all(super::controller_lifecycle::controller_ownership_path(
            &project_dir,
        ))
        .unwrap();
        let service = ordered_epoch_service(&project_dir);
        let agent_name = AgentName::try_from_str("ordered-epoch-unreadable").unwrap();

        let error = service
            .ordered_sub_tl_controller_epoch(&agent_name, Some("prior-invocation"))
            .await
            .expect_err("an unreadable controller target must fail closed");

        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .expect("the epoch failure carries a provisioning failure")
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
    }

    #[tokio::test]
    async fn ordered_sub_tl_controller_epoch_refuses_an_incomplete_target_identity() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let root = project_dir.join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).unwrap();
        let target = super::ControllerPaneOwnership {
            schema_version: 1,
            controller_epoch: "epoch-incomplete".to_string(),
            run_id: "root".to_string(),
            tmux_session: "test-session".to_string(),
            window_id: super::super::tmux_ipc::WindowId::parse("@1").unwrap(),
            pane_id: super::super::tmux_ipc::PaneId::parse("%1").unwrap(),
            pane_pid: 0,
            pane_start_ticks: 5678,
            tmux_server_pid: 9012,
            tmux_server_start_ticks: 3456,
        };
        std::fs::write(
            super::controller_lifecycle::controller_ownership_path(&project_dir),
            serde_json::to_vec(&target).unwrap(),
        )
        .unwrap();
        let service = ordered_epoch_service(&project_dir);
        let agent_name = AgentName::try_from_str("ordered-epoch-incomplete").unwrap();

        let error = service
            .ordered_sub_tl_controller_epoch(&agent_name, None)
            .await
            .expect_err("an incomplete controller target identity must fail closed");

        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .expect("the epoch failure carries a provisioning failure")
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_controller_route_keeps_owned_pane_when_worker_is_selected() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let tmux = OrderedTestTmux::new();
        let window = tmux.window_id_for_session();
        let panes = super::super::tmux_ipc::TmuxIpc::new(&tmux.session)
            .pane_snapshots()
            .await
            .unwrap();
        let worker = panes
            .iter()
            .find(|pane| pane.window_id == window)
            .unwrap()
            .pane_id
            .clone();
        let controller = tmux.split_pane(&window);
        tmux.rename_window(&window, "renamed-controller");
        tmux.select_pane(&worker);
        persist_test_controller_ownership_for_pane(
            &project_dir,
            &tmux.session,
            &window,
            &controller,
        )
        .await;
        let service = ordered_service_using_tmux_route(&project_dir, &tmux.session, &window).await;

        let route = service
            .ordered_sub_tl_routing()
            .await
            .expect("controller route survives worker selection and window rename");

        assert_eq!(route.window_id.as_ref(), Some(&window));
        assert_eq!(route.pane_id.as_ref(), Some(&controller));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_controller_route_is_not_live_when_only_worker_pane_survives() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let tmux = OrderedTestTmux::new();
        let window = tmux.window_id_for_session();
        let panes = super::super::tmux_ipc::TmuxIpc::new(&tmux.session)
            .pane_snapshots()
            .await
            .unwrap();
        let worker = panes
            .iter()
            .find(|pane| pane.window_id == window)
            .unwrap()
            .pane_id
            .clone();
        let controller = tmux.split_pane(&window);
        persist_test_controller_ownership_for_pane(
            &project_dir,
            &tmux.session,
            &window,
            &controller,
        )
        .await;
        tmux.kill_pane(&controller);
        let service = ordered_service_using_tmux_route(&project_dir, &tmux.session, &window).await;
        let ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);

        assert!(ipc.pane_exists(&worker).await.unwrap());
        assert!(service.ordered_sub_tl_routing().await.is_err());
    }

    #[tokio::test]
    async fn ordered_sub_tl_provisioning_is_idempotent_and_rejects_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        services.agent_resolver = resolver;
        let expected_window = super::super::tmux_ipc::WindowId::parse("@71").unwrap();
        let expected_routing = RoutingInfo::window(expected_window.clone());
        let service = AgentControlService::new(Arc::new(services))
            .with_ordered_sub_tl_routing_for_test(expected_routing.clone());
        let agent_name = AgentName::try_from_str("ordered-child").unwrap();
        let record = AgentIdentityRecord {
            agent_name: agent_name.clone(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };

        let provisioned_invocation_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let agent_dir = project_dir.join(".exo/agents/ordered-child");
        let invocation = read_invocation_conservatively(&agent_dir)
            .await
            .expect("ordered provisioning writes a readable invocation");
        assert_eq!(invocation.runtime, AgentType::Codex);
        assert_eq!(invocation.trigger, InvocationTrigger::Spawn);
        assert_eq!(invocation.mode, InvocationMode::Interactive);
        assert_eq!(invocation.generation, 1);
        assert_eq!(
            invocation.runtime_agent_id.as_deref(),
            Some("ordered-child")
        );
        assert_eq!(invocation.slice_id.as_deref(), Some("ordered-child"));
        assert_eq!(invocation.branch.as_deref(), Some("main.ordered-child"));
        assert_eq!(
            invocation.worktree.as_deref(),
            Some(record.working_dir.to_string_lossy().as_ref())
        );
        let routing = RoutingInfo::read_from_dir(&agent_dir).await.unwrap();
        assert_eq!(routing.window_id.as_ref(), Some(&expected_window));
        assert!(routing.has_delivery_target());
        let invocation_id = invocation.invocation_id.clone();
        assert_eq!(provisioned_invocation_id, invocation_id);
        let reused_invocation_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        assert_eq!(reused_invocation_id, invocation_id);
        let reused = read_invocation_conservatively(&agent_dir)
            .await
            .expect("live invocation remains readable");
        assert_eq!(reused.invocation_id, invocation_id);
        assert_eq!(reused.generation, 1);
        assert!(record.working_dir.join(".git").exists());

        let mut no_route_services = crate::services::Services::test();
        no_route_services.project_dir = project_dir.clone();
        no_route_services.git_wt = Arc::new(
            crate::services::git_worktree::GitWorktreeService::new(project_dir.clone()),
        );
        no_route_services.agent_resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let error = AgentControlService::new(Arc::new(no_route_services))
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect_err("provisioning without an existing delivery route must fail closed");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        let after_missing_route = read_invocation_conservatively(&agent_dir)
            .await
            .expect("missing route must not erase existing provenance");
        assert_eq!(after_missing_route.invocation_id, invocation_id);

        let invocation_path = agent_dir.join("invocation.json");
        let original_invocation = std::fs::read(&invocation_path).unwrap();
        let mut conflicting_invocation: serde_json::Value =
            serde_json::from_slice(&original_invocation).unwrap();
        conflicting_invocation["branch"] = serde_json::json!("different.branch");
        let conflicting_bytes = serde_json::to_vec_pretty(&conflicting_invocation).unwrap();
        std::fs::write(&invocation_path, &conflicting_bytes).unwrap();
        let error = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect_err("conflicting live invocation provenance must not be replaced");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_ownership_conflict"
        );
        assert_eq!(std::fs::read(&invocation_path).unwrap(), conflicting_bytes);
        std::fs::write(&invocation_path, original_invocation).unwrap();

        let mut restarted = crate::services::Services::test();
        restarted.project_dir = project_dir.clone();
        restarted.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        restarted.agent_resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let restarted_invocation_id = AgentControlService::new(Arc::new(restarted))
            .with_ordered_sub_tl_routing_for_test(expected_routing.clone())
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        assert_eq!(restarted_invocation_id, invocation_id);

        let mut rerouted_services = crate::services::Services::test();
        rerouted_services.project_dir = project_dir.clone();
        rerouted_services.git_wt = Arc::new(
            crate::services::git_worktree::GitWorktreeService::new(project_dir.clone()),
        );
        rerouted_services.agent_resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let conflicting_route =
            RoutingInfo::window(super::super::tmux_ipc::WindowId::parse("@99").unwrap());
        let error = AgentControlService::new(Arc::new(rerouted_services))
            .with_ordered_sub_tl_routing_for_test(conflicting_route)
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect_err("a live invocation must not be rebound to a new route");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert_eq!(
            read_invocation(&agent_dir)
                .await
                .unwrap()
                .unwrap()
                .invocation_id,
            invocation_id
        );
        assert!(
            RoutingInfo::read_from_dir(&agent_dir)
                .await
                .unwrap()
                .same_delivery_target(&expected_routing),
            "a rejected route conflict must retain the live route"
        );

        let conflict = AgentIdentityRecord {
            birth_branch: BirthBranch::try_from_str("other.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("other").unwrap(),
            ..record
        };
        let identity_path = project_dir.join(".exo/agents/ordered-child/identity.json");
        let identity_before = std::fs::read_to_string(&identity_path).unwrap();
        let error = service
            .provision_ordered_sub_tl(conflict)
            .await
            .expect_err("a different owner must not be adopted");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_ownership_conflict"
        );
        assert_eq!(
            std::fs::read_to_string(identity_path).unwrap(),
            identity_before
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_provisioning_refuses_a_malformed_controller_target_without_a_successor()
    {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        let record = ordered_test_record(&project_dir, "ordered-malformed");
        let agent_dir = project_dir.join(".exo/agents/ordered-malformed");
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let invocation_before = std::fs::read(agent_dir.join("invocation.json")).unwrap();
        std::fs::write(
            project_dir.join(super::ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH),
            b"{not-json",
        )
        .unwrap();

        // Routing reads the same target first, so this exercises the end-to-end
        // refusal; the direct epoch tests above cover the epoch read itself.
        let error = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .expect_err("a malformed controller target must not create a successor");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .expect("the refusal carries a provisioning failure")
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            invocation_before,
            "the prior invocation must remain byte-for-byte untouched"
        );
        let invocation = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(invocation.invocation_id, first_id);
        assert!(invocation.is_live());
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-malformed", &first_id),
            1,
            "no successor invocation is registered"
        );
        let lifecycle =
            std::fs::read_to_string(project_dir.join(".exo/events/ordered-malformed.jsonl"))
                .unwrap();
        assert!(
            !lifecycle.contains("\"trigger\":\"controller_restart\""),
            "a refused target must not plan a controller restart: {lifecycle}"
        );
    }

    #[tokio::test]
    async fn ordered_sub_tl_restarts_dormant_controller_without_publication() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let routing = RoutingInfo::window(super::super::tmux_ipc::WindowId::parse("@71").unwrap());
        let service = AgentControlService::new(Arc::new(services))
            .with_ordered_sub_tl_routing_for_test(routing.clone());
        let agent_name = AgentName::try_from_str("ordered-child").unwrap();
        let record = AgentIdentityRecord {
            agent_name: agent_name.clone(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };

        let first_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let agent_dir = project_dir.join(".exo/agents/ordered-child");
        let first = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("first controller invocation is durable");
        assert_eq!(first.invocation_id, first_id);
        assert_eq!(first.pr_number, None);
        assert_eq!(first.head_sha, None);
        assert!(record.working_dir.join(".git").exists());

        finish_invocation(&agent_dir, &first_id, InvocationStatus::Killed, Some(137))
            .await
            .unwrap();
        let dormant = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("terminal controller invocation remains durable");
        assert_eq!(dormant.status, InvocationStatus::Killed);
        assert!(dormant.ended_at.is_some());
        assert_eq!(dormant.pr_number, None);
        assert_eq!(dormant.head_sha, None);

        let mut restarted_services = crate::services::Services::test();
        restarted_services.project_dir = project_dir.clone();
        restarted_services.git_wt = Arc::new(
            crate::services::git_worktree::GitWorktreeService::new(project_dir.clone()),
        );
        restarted_services.agent_resolver =
            Arc::new(AgentResolver::load(project_dir.clone()).await);
        let current_routing =
            RoutingInfo::window(super::super::tmux_ipc::WindowId::parse("@72").unwrap());
        let restarted_service = AgentControlService::new(Arc::new(restarted_services))
            .with_ordered_sub_tl_routing_for_test(current_routing.clone());
        let resumed_id = restarted_service
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect("dormant no-PR controller must use controller restart semantics");
        let resumed = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("replacement controller invocation is durable");
        assert_ne!(resumed_id, first_id);
        assert_eq!(resumed.invocation_id, resumed_id);
        assert_eq!(
            serde_json::to_value(resumed.trigger).unwrap(),
            serde_json::json!("controller_restart")
        );
        assert_eq!(resumed.generation, dormant.generation + 1);
        assert_eq!(resumed.recovery_round, dormant.recovery_round + 1);
        assert_eq!(
            resumed.authorization_source,
            Some(invocation::RecoveryAuthorization::Controller)
        );
        assert_eq!(resumed.pr_number, None);
        assert_eq!(resumed.head_sha, None);
        assert_eq!(
            resumed.prior_invocation_id.as_deref(),
            Some(first_id.as_str())
        );
        assert_eq!(resumed.routing, current_routing);
        assert_ne!(resumed.routing, dormant.routing);
        let persisted_identity: AgentIdentityRecord = serde_json::from_slice(
            &std::fs::read(project_dir.join(".exo/agents/ordered-child/identity.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted_identity, record);
        assert!(record.working_dir.join(".git").exists());

        let (retry_a, retry_b) = tokio::join!(
            restarted_service.provision_ordered_sub_tl(record.clone()),
            restarted_service.provision_ordered_sub_tl(record.clone())
        );
        assert_eq!(retry_a.unwrap(), resumed_id);
        assert_eq!(retry_b.unwrap(), resumed_id);
        let repeated = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("concurrent retry retains one live invocation");
        assert_eq!(repeated.invocation_id, resumed_id);
        assert_eq!(repeated.generation, resumed.generation);
        let lifecycle =
            std::fs::read_to_string(project_dir.join(".exo/events/ordered-child.jsonl")).unwrap();
        assert!(lifecycle.contains(&format!("\"invocation_id\":\"{first_id}\"")));
        assert!(lifecycle.contains(&format!("\"invocation_id\":\"{resumed_id}\"")));
        assert_eq!(
            lifecycle
                .lines()
                .filter(|line| line.contains("\"trigger\":\"controller_restart\""))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ordered_sub_tl_separate_services_preserve_winner_routing() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-child").unwrap(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };
        let first_service = ordered_service(&project_dir, "@81").await;
        let agent_dir = project_dir.join(".exo/agents/ordered-child");
        let first_id = first_service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        finish_invocation(&agent_dir, &first_id, InvocationStatus::Killed, Some(137))
            .await
            .unwrap();

        let pause = Arc::new(super::super::InvocationRegistrationPause {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        let mut stale_service = ordered_service(&project_dir, "@83").await;
        stale_service.before_invocation_registration_pause = Some(pause.clone());
        let stale_record = record.clone();
        let stale_task =
            tokio::spawn(async move { stale_service.provision_ordered_sub_tl(stale_record).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), pause.reached.notified())
            .await
            .expect("stale service reached invocation registration with its old snapshot");

        let winning_service = ordered_service(&project_dir, "@82").await;
        let winning_id = winning_service
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect("the first restart registers one replacement invocation");
        let winning = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("winning invocation is durable");
        assert_eq!(winning.invocation_id, winning_id);
        assert_eq!(winning.generation, 2);
        assert!(winning.is_live());

        pause.release.add_permits(1);
        let stale_result = stale_task
            .await
            .expect("stale service task completes")
            .expect_err("stale lineage cannot replace the winner");
        let stale_reason = format!("{stale_result:#}");
        assert!(
            stale_reason.contains("recovery invocation generation mismatch"),
            "{stale_reason}"
        );

        let persisted = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("winner remains the current invocation");
        let routing = RoutingInfo::read_from_dir(&agent_dir).await.unwrap();
        assert_eq!(persisted.invocation_id, winning_id);
        assert_eq!(
            persisted.routing.window_id.as_ref().unwrap().as_str(),
            "@82"
        );
        assert_eq!(routing.window_id.as_ref().unwrap().as_str(), "@82");
        assert_eq!(routing.owner_agent_id.as_deref(), Some("ordered-child"));
        assert_eq!(
            routing.owner_invocation_id.as_deref(),
            Some(winning_id.as_str())
        );
        assert_eq!(routing.owner_generation, Some(winning.generation));
        let history =
            std::fs::read_to_string(project_dir.join(".exo/events/ordered-child.jsonl")).unwrap();
        assert_eq!(
            history
                .lines()
                .filter(|line| line.contains("\"trigger\":\"controller_restart\""))
                .count(),
            1
        );
    }

    async fn ordered_service(
        project_dir: &Path,
        window_id: &str,
    ) -> AgentControlService<crate::services::Services> {
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.to_path_buf(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir.to_path_buf()).await);
        AgentControlService::new(Arc::new(services)).with_ordered_sub_tl_routing_for_test(
            RoutingInfo::window(super::super::tmux_ipc::WindowId::parse(window_id).unwrap()),
        )
    }

    struct OrderedTestTmux {
        socket: String,
        session: String,
        _server: TmuxTestServer,
    }

    impl OrderedTestTmux {
        fn new() -> Self {
            Self::new_in(&std::env::temp_dir())
        }

        fn new_in(parent: &Path) -> Self {
            let server = TmuxTestServer::new_in(parent);
            let socket = server.socket().to_owned();
            let session = format!("exo-ordered-recovery-{}", uuid::Uuid::new_v4());
            let status = Self::command(&socket)
                .args([
                    "new-session",
                    "-d",
                    "-s",
                    &session,
                    "-n",
                    "root",
                    "sh",
                    "-c",
                    "sleep 300",
                ])
                .status()
                .expect("start isolated tmux server");
            assert!(status.success(), "isolated tmux session starts");
            Self {
                socket,
                session,
                _server: server,
            }
        }

        fn command(socket: &str) -> std::process::Command {
            let mut command = std::process::Command::new("tmux");
            command.args(["-S", socket]);
            command.env_remove("TMUX").env_remove("TMUX_PANE");
            command
        }

        fn new_target(&self, name: &str) -> super::super::tmux_ipc::WindowId {
            let output = Self::command(&self.socket)
                .args([
                    "new-window",
                    "-d",
                    "-t",
                    &self.session,
                    "-n",
                    name,
                    "-P",
                    "-F",
                    "#{window_id}",
                    "sh",
                    "-c",
                    "sleep 300",
                ])
                .output()
                .expect("create isolated target window");
            assert!(output.status.success(), "isolated target window starts");
            super::super::tmux_ipc::WindowId::parse(String::from_utf8_lossy(&output.stdout).trim())
                .expect("tmux returns a valid window ID")
        }

        fn window_id_for_session(&self) -> super::super::tmux_ipc::WindowId {
            let output = Self::command(&self.socket)
                .args(["list-windows", "-t", &self.session, "-F", "#{window_id}"])
                .output()
                .expect("list isolated session windows");
            assert!(output.status.success(), "isolated session lists windows");
            super::super::tmux_ipc::WindowId::parse(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .expect("isolated session has a window"),
            )
            .expect("tmux returns a valid window ID")
        }

        fn pane_index(&self, pane_id: &super::super::tmux_ipc::PaneId) -> String {
            let output = Self::command(&self.socket)
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    pane_id.as_str(),
                    "#{pane_index}",
                ])
                .output()
                .expect("read isolated pane index");
            assert!(output.status.success(), "tmux reports the pane index");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        fn kill_target(&self, target: &super::super::tmux_ipc::WindowId) {
            let status = Self::command(&self.socket)
                .args(["kill-window", "-t", target.as_str()])
                .status()
                .expect("kill isolated target window");
            assert!(status.success(), "isolated target window exits");
        }

        fn kill_server(&self) {
            let _ = Self::command(&self.socket).arg("kill-server").status();
            // `kill-server` can return before the socket file is unlinked. A
            // fresh server cannot bind over a stale file, so wait for the
            // server-owned cleanup before the replacement session starts.
            let socket = std::path::Path::new(&self.socket);
            for _ in 0..200 {
                if !socket.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if socket.exists() {
                let _ = std::fs::remove_file(socket);
            }
        }

        fn rename_window(&self, window: &super::super::tmux_ipc::WindowId, name: &str) {
            let status = Self::command(&self.socket)
                .args(["rename-window", "-t", window.as_str(), name])
                .status()
                .expect("rename isolated tmux window");
            assert!(status.success(), "isolated window rename succeeds");
        }

        fn split_pane(
            &self,
            window: &super::super::tmux_ipc::WindowId,
        ) -> super::super::tmux_ipc::PaneId {
            let output = Self::command(&self.socket)
                .args([
                    "split-window",
                    "-d",
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "-t",
                    window.as_str(),
                    "sh",
                    "-c",
                    "sleep 300",
                ])
                .output()
                .expect("split isolated controller pane");
            assert!(output.status.success(), "controller pane starts");
            super::super::tmux_ipc::PaneId::parse(String::from_utf8_lossy(&output.stdout).trim())
                .expect("tmux returns a valid controller pane ID")
        }

        fn select_pane(&self, pane: &super::super::tmux_ipc::PaneId) {
            let status = Self::command(&self.socket)
                .args(["select-pane", "-t", pane.as_str()])
                .status()
                .expect("select isolated worker pane");
            assert!(status.success(), "worker pane becomes selected");
        }

        fn kill_pane(&self, pane: &super::super::tmux_ipc::PaneId) {
            let status = Self::command(&self.socket)
                .args(["kill-pane", "-t", pane.as_str()])
                .status()
                .expect("remove isolated controller pane");
            assert!(status.success(), "controller pane is removed");
        }

        fn set_partial_window_owner(&self, window: &super::super::tmux_ipc::WindowId, agent: &str) {
            let status = Self::command(&self.socket)
                .args([
                    "set-option",
                    "-w",
                    "-t",
                    &format!("{}:{}", self.session, window.as_str()),
                    "@exomonad_owner_agent",
                    agent,
                ])
                .status()
                .expect("set partial window ownership");
            assert!(status.success(), "partial window ownership is recorded");
        }

        fn clear_window_ownership(&self, window: &super::super::tmux_ipc::WindowId) {
            for option in [
                "@exomonad_owner_agent",
                "@exomonad_owner_invocation",
                "@exomonad_owner_generation",
            ] {
                let status = Self::command(&self.socket)
                    .args([
                        "set-option",
                        "-w",
                        "-u",
                        "-t",
                        &format!("{}:{}", self.session, window.as_str()),
                        option,
                    ])
                    .status()
                    .expect("clear window ownership");
                assert!(status.success(), "window ownership is cleared");
            }
        }

        fn restart_session_with_tl(&self) -> super::super::tmux_ipc::WindowId {
            let output = Self::command(&self.socket)
                .args([
                    "new-session",
                    "-d",
                    "-s",
                    &self.session,
                    "-n",
                    "TL",
                    "-P",
                    "-F",
                    "#{window_id}",
                    "sh",
                    "-c",
                    "sleep 300",
                ])
                .output()
                .expect("restart isolated tmux session");
            assert!(output.status.success(), "replacement session starts");
            super::super::tmux_ipc::WindowId::parse(String::from_utf8_lossy(&output.stdout).trim())
                .expect("replacement session returns a TL window ID")
        }
    }

    #[test]
    fn ordered_tmux_fixture_starts_under_a_long_temp_directory() {
        // A tmux `-S` target is a Unix domain socket path, limited to 108
        // bytes including the terminating NUL. Build the long directory
        // explicitly instead of mutating process-global TMPDIR: concurrent
        // tests create their own temp directories under TMPDIR, and deleting
        // this fixture's parent would remove them while they are still alive.
        let base = tempfile::tempdir().unwrap();
        let base_length = base.path().as_os_str().len();
        let nested = base
            .path()
            .join("x".repeat(60usize.saturating_sub(base_length + 1).max(1)));
        std::fs::create_dir(&nested).unwrap();

        let tmux = OrderedTestTmux::new_in(&nested);
        assert!(tmux.window_id_for_session().as_str().starts_with('@'));
    }

    async fn ordered_service_with_tmux(
        project_dir: &Path,
        session: &str,
        routing: RoutingInfo,
    ) -> AgentControlService<crate::services::Services> {
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.to_path_buf(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir.to_path_buf()).await);
        AgentControlService::new(Arc::new(services))
            .with_tmux_session(session.to_string())
            .with_ordered_sub_tl_routing_for_test(routing)
    }

    async fn ordered_service_using_tmux_route(
        project_dir: &Path,
        session: &str,
        controller_window: &super::super::tmux_ipc::WindowId,
    ) -> AgentControlService<crate::services::Services> {
        if !project_dir
            .join(super::ROOT_CONTROLLER_OWNERSHIP_RELATIVE_PATH)
            .exists()
        {
            persist_test_controller_ownership(project_dir, session, controller_window).await;
        }
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.to_path_buf(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir.to_path_buf()).await);
        AgentControlService::new(Arc::new(services)).with_tmux_session(session.to_string())
    }

    async fn persist_test_controller_ownership(
        project_dir: &Path,
        session: &str,
        controller_window: &super::super::tmux_ipc::WindowId,
    ) {
        let root = project_dir.join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).expect("create test root checkpoint directory");
        std::fs::write(root.join("run.json"), r#"{"run_id":"root"}"#)
            .expect("write test root run identity");
        std::fs::write(
            project_dir.join(".exo/tl-loop/root.controller-epoch"),
            "test-epoch\n",
        )
        .expect("write test controller epoch");
        let tmux = super::super::tmux_ipc::TmuxIpc::new(session);
        let pane = tmux
            .pane_snapshots()
            .await
            .expect("list test-session panes")
            .into_iter()
            .find(|pane| {
                pane.session_name == session && pane.window_id == *controller_window && !pane.dead
            })
            .expect("test session has a live controller pane");
        let owner = super::capture_controller_ownership(
            &tmux,
            "test-epoch",
            "root",
            pane.window_id,
            pane.pane_id,
        )
        .await
        .expect("capture exact test controller target");
        super::persist_controller_ownership(project_dir, &owner)
            .await
            .expect("persist test controller ownership");
    }

    async fn persist_test_controller_ownership_for_pane(
        project_dir: &Path,
        session: &str,
        controller_window: &super::super::tmux_ipc::WindowId,
        controller_pane: &super::super::tmux_ipc::PaneId,
    ) {
        let root = project_dir.join(".exo/tl-loop/root");
        std::fs::create_dir_all(&root).expect("create test root checkpoint directory");
        std::fs::write(root.join("run.json"), r#"{"run_id":"root"}"#)
            .expect("write test root run identity");
        std::fs::write(
            project_dir.join(".exo/tl-loop/root.controller-epoch"),
            "test-epoch\n",
        )
        .expect("write test controller epoch");
        let tmux = super::super::tmux_ipc::TmuxIpc::new(session);
        let owner = super::capture_controller_ownership(
            &tmux,
            "test-epoch",
            "root",
            controller_window.clone(),
            controller_pane.clone(),
        )
        .await
        .expect("capture exact test controller target");
        super::persist_controller_ownership(project_dir, &owner)
            .await
            .expect("persist exact test controller target");
    }

    fn write_test_startup_fence(project_dir: &Path, pending: &super::ControllerPaneOwnership) {
        let path = project_dir.join(super::CONTROLLER_STARTUP_INTENT_RELATIVE_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).expect("create startup fence directory");
        let target = super::ControllerPaneTarget {
            schema_version: pending.schema_version,
            controller_epoch: pending.controller_epoch.clone(),
            tmux_session: pending.tmux_session.clone(),
            window_id: pending.window_id.clone(),
            pane_id: pending.pane_id.clone(),
            pane_pid: pending.pane_pid,
            pane_start_ticks: pending.pane_start_ticks,
            tmux_server_pid: pending.tmux_server_pid,
            tmux_server_start_ticks: pending.tmux_server_start_ticks,
        };
        let intent = serde_json::json!({
            "schema_version": 1,
            "controller_epoch": pending.controller_epoch,
            "previous_controller_epoch": serde_json::Value::Null,
            "tmux_session": pending.tmux_session,
            "tmux_server_pid": pending.tmux_server_pid,
            "tmux_server_start_ticks": pending.tmux_server_start_ticks,
            "continue_mode": true,
            "root_run_id": pending.run_id,
            "target": target,
            "phase": "target_created",
        });
        std::fs::write(path, serde_json::to_vec_pretty(&intent).unwrap())
            .expect("write test controller startup fence");
    }

    fn invocation_start_count(project_dir: &Path, agent_id: &str, invocation_id: &str) -> usize {
        crate::services::EventLog::open(project_dir.join(".exo/events"))
            .unwrap()
            .ledger()
            .read_events()
            .unwrap()
            .into_iter()
            .filter(|entry| {
                entry.event.event_type == "agent.invocation.started"
                    && entry.event.agent_id.as_deref() == Some(agent_id)
                    && entry.event.invocation_id.as_deref() == Some(invocation_id)
            })
            .count()
    }

    async fn wait_for_invocation_retirement(agent_dir: &Path, invocation_id: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                let current = read_invocation(agent_dir)
                    .await
                    .unwrap()
                    .expect("invocation checkpoint remains present");
                if current.invocation_id == invocation_id
                    && !current.is_live()
                    && !super::super::invocation_monitor_registered(agent_dir, invocation_id)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the installed exit monitor retires the invocation");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_recovers_invocation_save_interruption_and_restarts_after_exit() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-child").unwrap(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };
        let agent_dir = project_dir.join(".exo/agents/ordered-child");
        let first_service = ordered_service(&project_dir, "@91").await;
        let first_id = first_service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        finish_invocation_and_tombstone(
            &agent_dir,
            &RoutingInfo::window(super::super::tmux_ipc::WindowId::parse("@91").unwrap()),
            InvocationStatus::Killed,
            Some(137),
        )
        .await
        .unwrap();
        assert!(agent_dir.join("exited_at").exists());

        let tmux = OrderedTestTmux::new();
        let first_target = tmux.new_target("controller-recovery");
        let first_routing = RoutingInfo::window(first_target.clone());
        invocation::fail_after_next_invocation_save(&agent_dir);
        let interrupted =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect_err("fault point stops immediately after invocation.json is saved");
        assert!(format!("{interrupted:#}").contains("injected interruption"));

        let saved = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("the injected failure retained invocation.json");
        assert_eq!(saved.generation, 2);
        assert_eq!(saved.trigger, InvocationTrigger::ControllerRestart);
        assert_eq!(
            saved.prior_invocation_id.as_deref(),
            Some(first_id.as_str())
        );
        assert_eq!(saved.routing.window_id, Some(first_target.clone()));
        assert!(saved.is_live());
        let unowned_route = RoutingInfo::read_from_dir(&agent_dir).await.unwrap();
        assert!(unowned_route.same_delivery_target(&first_routing));
        assert!(unowned_route.owner_agent_id.is_none());
        assert!(unowned_route.owner_invocation_id.is_none());
        assert!(unowned_route.owner_generation.is_none());
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &saved.invocation_id),
            0
        );
        assert_eq!(
            super::super::tmux_ipc::TmuxIpc::new(&tmux.session)
                .routing_owner_state(&first_routing)
                .await
                .unwrap(),
            super::super::tmux_ipc::RoutingOwnerState::Unowned
        );
        assert!(!super::super::invocation_monitor_registered(
            &agent_dir,
            &saved.invocation_id
        ));

        let invocation_bytes = std::fs::read(agent_dir.join("invocation.json")).unwrap();
        let retry_id =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect("a fresh service reconciles the exact interrupted invocation");
        assert_eq!(retry_id, saved.invocation_id);
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            invocation_bytes,
            "reconciliation keeps the saved invocation ID and generation"
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &retry_id),
            1
        );
        assert!(!agent_dir.join("exited_at").exists());
        assert!(!agent_dir.join("exit_code").exists());
        assert!(super::super::invocation_monitor_registered(
            &agent_dir, &retry_id
        ));
        let repaired_route = RoutingInfo::read_from_dir(&agent_dir).await.unwrap();
        assert!(repaired_route.same_delivery_target(&first_routing));
        assert_eq!(
            repaired_route.owner_agent_id.as_deref(),
            Some("ordered-child")
        );
        assert_eq!(
            repaired_route.owner_invocation_id.as_deref(),
            Some(retry_id.as_str())
        );
        assert_eq!(repaired_route.owner_generation, Some(saved.generation));
        assert_eq!(
            super::super::tmux_ipc::TmuxIpc::new(&tmux.session)
                .routing_owner_state(&first_routing)
                .await
                .unwrap(),
            super::super::tmux_ipc::RoutingOwnerState::Owned(
                super::super::tmux_ipc::TmuxOwnership {
                    agent_id: "ordered-child".to_string(),
                    invocation_id: retry_id.clone(),
                    generation: saved.generation,
                }
            )
        );

        let repeated_id =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect("repeat provisioning adopts the same fully reconciled lifecycle");
        assert_eq!(repeated_id, retry_id);
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &retry_id),
            1
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            invocation_bytes
        );
        assert!(super::super::invocation_monitor_registered(
            &agent_dir, &retry_id
        ));

        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        let route_before_foreign_owner = std::fs::read(agent_dir.join("routing.json")).unwrap();
        tmux_ipc
            .set_routing_owner(&first_routing, "foreign-owner", "foreign-invocation", 99)
            .await
            .unwrap();
        let foreign_error =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect_err("a live foreign tmux owner cannot be adopted");
        assert!(
            format!("{foreign_error:#}").contains("tmux target ownership conflicts"),
            "{foreign_error:#}"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("routing.json")).unwrap(),
            route_before_foreign_owner,
            "foreign tmux ownership is rejected before local recovery mutation"
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &retry_id),
            1
        );
        tmux_ipc
            .set_routing_owner(&first_routing, "ordered-child", &retry_id, saved.generation)
            .await
            .unwrap();

        let changed_target =
            RoutingInfo::window(super::super::tmux_ipc::WindowId::parse("@9999").unwrap());
        let before_changed_rejection = std::fs::read(agent_dir.join("routing.json")).unwrap();
        let changed_error = ordered_service_with_tmux(&project_dir, &tmux.session, changed_target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect_err("a changed delivery target cannot be adopted");
        assert!(format!("{changed_error:#}").contains("different delivery target"));
        assert_eq!(
            std::fs::read(agent_dir.join("routing.json")).unwrap(),
            before_changed_rejection,
            "changed target refusal performs no route mutation"
        );

        let mut partial_route = first_routing.clone();
        partial_route.owner_invocation_id = Some("foreign-invocation".to_string());
        partial_route.write_to_dir(&agent_dir).await.unwrap();
        let partial_bytes = std::fs::read(agent_dir.join("routing.json")).unwrap();
        let partial_error =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect_err("partial route ownership is not repaired");
        assert!(format!("{partial_error:#}").contains("routing ownership conflicts"));
        assert_eq!(
            std::fs::read(agent_dir.join("routing.json")).unwrap(),
            partial_bytes,
            "partial ownership refusal performs no route mutation"
        );
        repaired_route.write_to_dir(&agent_dir).await.unwrap();

        tmux.kill_target(&first_target);
        wait_for_invocation_retirement(&agent_dir, &retry_id).await;
        assert!(!super::super::invocation_monitor_registered(
            &agent_dir, &retry_id
        ));
        let retired = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(retired.status, InvocationStatus::Killed);
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &retry_id),
            1
        );

        let next_target = tmux.new_target("controller-restart-after-exit");
        let next_routing = RoutingInfo::window(next_target.clone());
        let next_id = ordered_service_with_tmux(&project_dir, &tmux.session, next_routing.clone())
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect("retired target permits the next validated controller restart");
        let next = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(next.invocation_id, next_id);
        assert_ne!(next_id, retry_id);
        assert_eq!(next.generation, 3);
        assert_eq!(next.prior_invocation_id.as_deref(), Some(retry_id.as_str()));
        assert!(super::super::invocation_monitor_registered(
            &agent_dir, &next_id
        ));

        let repeated_next = ordered_service_with_tmux(&project_dir, &tmux.session, next_routing)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .unwrap();
        assert_eq!(repeated_next, next_id);
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &next_id),
            1
        );
        tmux.kill_target(&next_target);
        wait_for_invocation_retirement(&agent_dir, &next_id).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_live_reuse_preserves_current_exit_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-child").unwrap(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };
        let agent_dir = project_dir.join(".exo/agents/ordered-child");
        let tmux = OrderedTestTmux::new();
        let first_target = tmux.new_target("exit-marker-race");
        let first_routing = RoutingInfo::window(first_target.clone());
        let first_id =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .unwrap();

        let monitor_pause = Arc::new(super::super::InvocationRegistrationPause {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        super::super::pause_monitor_before_exit_marker_read(
            &agent_dir,
            &first_id,
            monitor_pause.clone(),
        );
        std::fs::write(agent_dir.join("exit_code"), "23").unwrap();
        tmux.kill_target(&first_target);
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            monitor_pause.reached.notified(),
        )
        .await
        .expect("monitor pauses after observing exit and before reading exit_code");

        let reused_id =
            ordered_service_with_tmux(&project_dir, &tmux.session, first_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect("a live checkpoint is still reused while its exit monitor is paused");
        assert_eq!(reused_id, first_id);
        let marker_survived_reuse = std::fs::read_to_string(agent_dir.join("exit_code")).ok();
        monitor_pause.release.add_permits(1);
        wait_for_invocation_retirement(&agent_dir, &first_id).await;
        let exited = read_invocation(&agent_dir).await.unwrap().unwrap();
        let exit_evidence_preserved = exited.status == InvocationStatus::Failed
            && exited.exit_code == Some(23)
            && marker_survived_reuse.as_deref() == Some("23")
            && agent_dir.join("exited_at").exists();

        let second_target = tmux.new_target("tombstone-race");
        let second_routing = RoutingInfo::window(second_target.clone());
        let second_id =
            ordered_service_with_tmux(&project_dir, &tmux.session, second_routing.clone())
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .unwrap();
        let marker_pause = Arc::new(super::super::InvocationRegistrationPause {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        let mut paused_service =
            ordered_service_with_tmux(&project_dir, &tmux.session, second_routing.clone()).await;
        paused_service.before_live_marker_reconciliation_pause = Some(marker_pause.clone());
        let retry_record = record.clone();
        let retry =
            tokio::spawn(
                async move { paused_service.provision_ordered_sub_tl(retry_record).await },
            );
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            marker_pause.reached.notified(),
        )
        .await
        .expect("live reuse pauses after revalidation and before marker reconciliation");
        std::fs::write(agent_dir.join("exit_code"), "17").unwrap();
        finish_invocation_and_tombstone(
            &agent_dir,
            &second_routing,
            InvocationStatus::Failed,
            Some(17),
        )
        .await
        .unwrap();
        assert!(agent_dir.join("exited_at").exists());
        marker_pause.release.add_permits(1);
        let retry_error = retry
            .await
            .unwrap()
            .expect_err("a concurrent terminal checkpoint is not returned as live");
        assert!(format!("{retry_error:#}").contains("did not leave a live invocation"));

        let terminal = read_invocation(&agent_dir).await.unwrap().unwrap();
        let tombstone_evidence_preserved = terminal.invocation_id == second_id
            && terminal.status == InvocationStatus::Failed
            && terminal.exit_code == Some(17)
            && agent_dir.join("exited_at").exists()
            && std::fs::read_to_string(agent_dir.join("exit_code"))
                .ok()
                .as_deref()
                == Some("17");
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &second_id),
            1
        );

        tmux.kill_target(&second_target);
        wait_for_invocation_retirement(&agent_dir, &second_id).await;
        assert!(
            exit_evidence_preserved && tombstone_evidence_preserved,
            "exit marker evidence preserved={exit_evidence_preserved}; terminal tombstone evidence preserved={tombstone_evidence_preserved}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_replaces_running_invocation_after_its_real_tmux_target_disappears() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-child").unwrap(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };
        let tmux = OrderedTestTmux::new();
        let old_target = tmux.new_target("TL");
        let old_routing = RoutingInfo::window(old_target.clone());
        let agent_dir = project_dir.join(".exo/agents/ordered-child");
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &old_target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect("initial controller is provisioned on the real TL window");

        let monitor_pause = Arc::new(super::super::InvocationRegistrationPause {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        super::super::pause_monitor_before_exit_marker_read(
            &agent_dir,
            &first_id,
            monitor_pause.clone(),
        );
        tmux.kill_target(&old_target);
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            monitor_pause.reached.notified(),
        )
        .await
        .expect("the old delivery target disappears while its durable invocation remains live");
        let interrupted = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("the old invocation remains persisted");
        assert!(interrupted.is_live());
        assert_eq!(interrupted.invocation_id, first_id);
        assert_eq!(interrupted.routing.window_id, old_routing.window_id);

        let new_target = tmux.new_target("TL");
        assert_ne!(new_target, old_target);
        persist_test_controller_ownership(&project_dir, &tmux.session, &new_target).await;
        let service_a =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &new_target).await;
        let service_b =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &new_target).await;
        let (retry_a, retry_b) = tokio::join!(
            service_a.provision_ordered_sub_tl(record.clone()),
            service_b.provision_ordered_sub_tl(record.clone()),
        );
        monitor_pause.release.add_permits(1);
        let successor_id = retry_a
            .as_ref()
            .ok()
            .or_else(|| retry_b.as_ref().ok())
            .cloned()
            .expect("one of two concurrent retries registers the controller restart");
        if let (Ok(first), Ok(second)) = (&retry_a, &retry_b) {
            assert_eq!(
                first, second,
                "both services adopt the single winning restart"
            );
        }
        for result in [&retry_a, &retry_b] {
            if let Err(error) = result {
                assert!(
                    matches!(
                        error.downcast_ref::<super::OrderedSubTLProvisionFailure>(),
                        Some(super::OrderedSubTLProvisionFailure {
                            kind: super::OrderedSubTLProvisionFailureKind::LifecycleBlocked
                                | super::OrderedSubTLProvisionFailureKind::OwnershipConflict,
                            ..
                        })
                    ),
                    "concurrent stale evidence is held with a typed lifecycle outcome: {error:#}"
                );
            }
        }
        let successor = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("the replacement controller invocation is durable");
        assert_ne!(successor_id, first_id);
        assert_eq!(successor.invocation_id, successor_id);
        assert_eq!(successor.status, InvocationStatus::Running);
        assert_eq!(successor.generation, interrupted.generation + 1);
        assert_eq!(successor.trigger, InvocationTrigger::ControllerRestart);
        assert_eq!(
            successor.prior_invocation_id.as_deref(),
            Some(first_id.as_str())
        );
        assert_eq!(successor.routing.window_id.as_ref(), Some(&new_target));
        assert_eq!(successor.runtime_agent_id.as_deref(), Some("ordered-child"));
        assert_eq!(successor.slice_id.as_deref(), Some("ordered-child"));
        assert_eq!(successor.branch.as_deref(), Some("main.ordered-child"));
        assert_eq!(
            successor.worktree.as_deref(),
            Some(record.working_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &first_id),
            1
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &successor_id),
            1
        );
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &new_target)
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .unwrap(),
            successor_id,
            "a retry after a concurrent stale-state refusal converges on the winner"
        );
        let lifecycle = crate::services::EventLog::open(project_dir.join(".exo/events"))
            .unwrap()
            .ledger()
            .read_events()
            .unwrap();
        assert_eq!(
            lifecycle
                .iter()
                .filter(|event| {
                    event.event.event_type == "agent.invocation.finished"
                        && event.event.agent_id.as_deref() == Some("ordered-child")
                        && event.event.invocation_id.as_deref() == Some(first_id.as_str())
                })
                .count(),
            1,
            "the predecessor outcome remains in the lifecycle ledger"
        );

        tmux.kill_server();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while super::super::invocation_monitor_registered(&agent_dir, &successor_id) {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the monitor stops after bounded unavailable-server observations");
        assert!(
            read_invocation(&agent_dir)
                .await
                .unwrap()
                .unwrap()
                .is_live(),
            "server loss is not fabricated into a terminal process outcome"
        );
        let recreated_target = tmux.restart_session_with_tl();
        assert_ne!(
            successor.routing.window_id.as_ref(),
            Some(&recreated_target),
            "fresh server target identity differs from the lost target"
        );
        persist_test_controller_ownership(&project_dir, &tmux.session, &recreated_target).await;
        let recovered_again =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &recreated_target)
                .await
                .provision_ordered_sub_tl(record.clone())
                .await;
        let recovered_again = recovered_again
            .expect("a fully lost session permits one evidence-backed controller restart");
        let final_invocation = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("the second replacement remains registered");
        assert_eq!(final_invocation.invocation_id, recovered_again);
        assert_eq!(final_invocation.generation, successor.generation + 1);
        assert_eq!(
            final_invocation.trigger,
            InvocationTrigger::ControllerRestart
        );
        assert_eq!(
            final_invocation.prior_invocation_id.as_deref(),
            Some(successor_id.as_str())
        );
        assert_eq!(
            final_invocation.routing.window_id.as_ref(),
            Some(&recreated_target)
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-child", &recovered_again),
            1
        );
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &recreated_target)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap(),
            recovered_again,
            "continuation after recovery reuses the new live controller"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_reuses_a_parent_owned_shared_tl_target() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let root_dir = project_dir.join(".exo/agents/root");
        std::fs::create_dir_all(&root_dir).unwrap();
        let root_identity = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("root").unwrap(),
            slug: Slug::try_from_str("root").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.clone(),
            display_name: "root".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("root".to_string()),
        };
        std::fs::write(
            root_dir.join("identity.json"),
            serde_json::to_vec_pretty(&root_identity).unwrap(),
        )
        .unwrap();

        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        let panes = super::super::tmux_ipc::TmuxIpc::new(&tmux.session)
            .pane_snapshots()
            .await
            .unwrap();
        let worker = panes
            .iter()
            .find(|pane| pane.window_id == target)
            .unwrap()
            .pane_id
            .clone();
        let controller = tmux.split_pane(&target);
        tmux.rename_window(&target, "renamed-controller");
        tmux.select_pane(&worker);
        assert_eq!(tmux.pane_index(&worker), "0");
        assert_eq!(tmux.pane_index(&controller), "1");
        persist_test_controller_ownership_for_pane(
            &project_dir,
            &tmux.session,
            &target,
            &controller,
        )
        .await;
        let routing = RoutingInfo::window(target.clone());
        let root_invocation = invocation::start_invocation_with_provenance(
            &root_dir,
            AgentType::Codex,
            InvocationTrigger::Spawn,
            routing.clone(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        tmux_ipc
            .set_routing_owner(
                &routing,
                "root",
                &root_invocation.invocation_id,
                root_invocation.generation,
            )
            .await
            .unwrap();

        let child = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-child").unwrap(),
            slug: Slug::try_from_str("ordered-child").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-child").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-child"),
            display_name: "🤖 ordered-child".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-child".to_string()),
        };
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(child.clone())
            .await
            .expect("the child can share the exact parent controller pane");
        let repeated_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(child.clone())
            .await
            .expect("the parent-owned window remains a valid shared delivery target");
        assert_eq!(first_id, repeated_id);
        let child_invocation = read_invocation(&project_dir.join(".exo/agents/ordered-child"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child_invocation.routing.window_id, Some(target.clone()));
        assert_eq!(child_invocation.routing.pane_id, Some(controller.clone()));
        assert!(tmux_ipc.pane_exists(&worker).await.unwrap());
        let selected = OrderedTestTmux::command(&tmux.socket)
            .args(["display-message", "-p", "-t", target.as_str(), "#{pane_id}"])
            .output()
            .expect("read selected pane after child provisioning");
        assert_eq!(
            String::from_utf8_lossy(&selected.stdout).trim(),
            worker.as_str()
        );
        let owner = tmux_ipc.routing_owner_state(&routing).await.unwrap();
        assert!(
            matches!(owner, super::super::tmux_ipc::RoutingOwnerState::Owned(ref owner)
            if owner.agent_id == "root"
                && owner.invocation_id == root_invocation.invocation_id
                && owner.generation == root_invocation.generation)
        );

        let mut conflicting_parent = root_identity.clone();
        conflicting_parent.birth_branch = BirthBranch::try_from_str("main.other-parent").unwrap();
        std::fs::write(
            root_dir.join("identity.json"),
            serde_json::to_vec_pretty(&conflicting_parent).unwrap(),
        )
        .unwrap();
        let error = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(child.clone())
            .await
            .expect_err("a shared pane owned by an unrelated parent must remain blocked");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_ownership_conflict"
        );

        std::fs::write(
            root_dir.join("identity.json"),
            serde_json::to_vec_pretty(&root_identity).unwrap(),
        )
        .unwrap();
        let before_pane_loss = read_invocation(&project_dir.join(".exo/agents/ordered-child"))
            .await
            .unwrap()
            .unwrap();
        tmux.kill_pane(&controller);
        assert!(tmux_ipc.pane_exists(&worker).await.unwrap());
        let unavailable = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(child)
            .await
            .expect_err("a surviving worker pane cannot substitute for the controller pane");
        assert!(format!("{unavailable:#}").contains("exact root controller pane is stopped"));
        let after_pane_loss = read_invocation(&project_dir.join(".exo/agents/ordered-child"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after_pane_loss.invocation_id,
            before_pane_loss.invocation_id
        );
        assert!(
            !super::super::tmux_ipc::routing_target_alive(&after_pane_loss.routing, &tmux_ipc)
                .await
                .unwrap(),
            "the stored controller route is not live when only the worker pane remains"
        );
        assert_eq!(
            invocation_start_count(
                &project_dir,
                "ordered-child",
                &before_pane_loss.invocation_id
            ),
            1,
            "controller pane loss cannot create a replacement invocation"
        );
        assert!(tmux_ipc.pane_exists(&worker).await.unwrap());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_holds_when_a_new_server_reuses_the_old_window_id() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let tmux = OrderedTestTmux::new();
        let old_target = tmux.window_id_for_session();
        tmux.rename_window(&old_target, "TL");
        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-reuse").unwrap(),
            slug: Slug::try_from_str("ordered-reuse").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-reuse").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-reuse"),
            display_name: "🤖 ordered-reuse".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-reuse".to_string()),
        };
        let agent_dir = project_dir.join(".exo/agents/ordered-reuse");
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &old_target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let invocation_before = std::fs::read(agent_dir.join("invocation.json")).unwrap();
        let routing_before = std::fs::read(agent_dir.join("routing.json")).unwrap();

        tmux.kill_server();
        let reused_target = tmux.restart_session_with_tl();
        assert_eq!(reused_target, old_target);
        let error = ordered_service_using_tmux_route(&project_dir, &tmux.session, &old_target)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .expect_err("a same-ID pane from a replacement server is not the old target proof");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert!(
            format!("{error:#}").contains("exact root controller pane could not be validated"),
            "unexpected lifecycle diagnostic: {error:#}"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            invocation_before
        );
        assert_eq!(
            std::fs::read(agent_dir.join("routing.json")).unwrap(),
            routing_before
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-reuse", &first_id),
            1
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_reconciles_running_child_after_fresh_server_reuses_target_ids() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-fresh-server").unwrap(),
            slug: Slug::try_from_str("ordered-fresh-server").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-fresh-server").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-fresh-server"),
            display_name: "🤖 ordered-fresh-server".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-fresh-server".to_string()),
        };
        let agent_dir = project_dir.join(".exo/agents/ordered-fresh-server");
        let tmux = OrderedTestTmux::new();
        let old_target = tmux.window_id_for_session();
        tmux.rename_window(&old_target, "TL");
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &old_target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect("the initial controller runs on the old tmux server");
        let old_ownership = super::read_controller_ownership(&project_dir)
            .await
            .expect("the completed startup committed the old controller target");
        let interrupted = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("the old child invocation remains durable");
        assert_eq!(interrupted.invocation_id, first_id);
        assert!(interrupted.is_live());
        let routing_before = RoutingInfo::read_from_dir(&agent_dir).await.unwrap();

        // The whole tmux server is lost, including the pane that owned the
        // controller and its shared child binding.
        tmux.kill_server();
        let reused_target = tmux.restart_session_with_tl();
        assert_eq!(
            reused_target, old_target,
            "a fresh tmux server recycles the numeric window ID"
        );

        // Init captures the exact new gated startup target and advances the
        // controller epoch before child repair.
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        let new_pane = tmux_ipc
            .pane_snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|pane| pane.window_id == reused_target)
            .expect("the fresh TL window has a pane")
            .pane_id;
        let new_epoch = "controller-fresh-server-restart";
        std::fs::write(
            project_dir.join(".exo/tl-loop/root.controller-epoch"),
            format!("{new_epoch}\n"),
        )
        .unwrap();
        let pending = super::capture_controller_ownership(
            &tmux_ipc,
            new_epoch,
            "root",
            reused_target.clone(),
            new_pane.clone(),
        )
        .await
        .expect("init captures the new pending startup target");
        write_test_startup_fence(&project_dir, &pending);
        super::persist_pending_controller_ownership(&project_dir, &pending)
            .await
            .unwrap();
        assert_eq!(
            pending.window_id, old_ownership.window_id,
            "numeric IDs are equal across the two lifetimes"
        );
        assert_ne!(
            pending.tmux_server_pid, old_ownership.tmux_server_pid,
            "the saved tmux server identity distinguishes the lifetimes"
        );
        assert_ne!(
            (pending.pane_pid, pending.pane_start_ticks),
            (old_ownership.pane_pid, old_ownership.pane_start_ticks),
            "the saved pane process identity distinguishes the lifetimes"
        );

        let successor_id =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &reused_target)
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .expect("the proven old controller lifetime is reconciled into one restart");

        let successor = read_invocation(&agent_dir)
            .await
            .unwrap()
            .expect("the successor invocation is durable");
        assert_ne!(successor_id, first_id);
        assert_eq!(successor.invocation_id, successor_id);
        assert_eq!(successor.status, InvocationStatus::Running);
        assert!(successor.is_live());
        assert_eq!(successor.generation, interrupted.generation + 1);
        assert_eq!(successor.trigger, InvocationTrigger::ControllerRestart);
        assert_eq!(
            successor.controller_epoch.as_deref(),
            Some(new_epoch),
            "the successor records the startup epoch that created it"
        );
        assert_eq!(
            successor.prior_invocation_id.as_deref(),
            Some(first_id.as_str()),
            "the parent dispatch binding records the reconciled predecessor"
        );
        assert_eq!(successor.routing.window_id.as_ref(), Some(&reused_target));
        assert_eq!(successor.routing.pane_id.as_ref(), Some(&new_pane));
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-fresh-server", &first_id),
            1,
            "the interrupted predecessor is started exactly once"
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-fresh-server", &successor_id),
            1,
            "exactly one successor is registered"
        );
        let finished = crate::services::EventLog::open(project_dir.join(".exo/events"))
            .unwrap()
            .ledger()
            .read_events()
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event.event_type == "agent.invocation.finished"
                    && event.event.agent_id.as_deref() == Some("ordered-fresh-server")
                    && event.event.invocation_id.as_deref() == Some(first_id.as_str())
            })
            .count();
        assert_eq!(finished, 1, "the old lifetime keeps terminal evidence");
        let routing_after = RoutingInfo::read_from_dir(&agent_dir).await.unwrap();
        assert!(
            routing_after.same_delivery_target(&routing_before),
            "historical routing target evidence is preserved"
        );
        assert_eq!(
            interrupted.routing.window_id, routing_after.window_id,
            "the predecessor invocation keeps its historical route"
        );

        // Crash before the successor's tmux ownership tags were persisted: the
        // same startup epoch still identifies it as current, so a retry reuses
        // it instead of reconciling a second successor.
        tmux.clear_window_ownership(&reused_target);
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &reused_target)
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .unwrap(),
            successor_id,
            "a retry inside the same startup epoch reuses the successor"
        );
        let retried = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(retried.generation, successor.generation);
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-fresh-server", &successor_id),
            1
        );

        // Startup release and commit use the same production handoff records.
        super::persist_controller_ownership(&project_dir, &pending)
            .await
            .unwrap();
        super::clear_pending_controller_ownership(&project_dir, new_epoch)
            .await
            .unwrap();
        assert!(!project_dir
            .join(super::ROOT_CONTROLLER_PENDING_OWNERSHIP_RELATIVE_PATH)
            .exists());
        assert_eq!(
            super::read_controller_ownership(&project_dir)
                .await
                .unwrap()
                .controller_epoch,
            new_epoch
        );

        // A repeated continuation converges on the single current controller.
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &reused_target)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap(),
            successor_id,
            "repeat provisioning reuses the successor without a duplicate"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_holds_on_partial_target_ownership_during_startup_reconciliation() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-partial").unwrap(),
            slug: Slug::try_from_str("ordered-partial").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-partial").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-partial"),
            display_name: "🤖 ordered-partial".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-partial".to_string()),
        };
        let agent_dir = project_dir.join(".exo/agents/ordered-partial");
        let tmux = OrderedTestTmux::new();
        let old_target = tmux.window_id_for_session();
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &old_target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let before = std::fs::read(agent_dir.join("invocation.json")).unwrap();

        tmux.kill_server();
        let reused_target = tmux.restart_session_with_tl();
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        let new_pane = tmux_ipc
            .pane_snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|pane| pane.window_id == reused_target)
            .unwrap()
            .pane_id;
        std::fs::write(
            project_dir.join(".exo/tl-loop/root.controller-epoch"),
            "controller-partial-restart\n",
        )
        .unwrap();
        let pending = super::capture_controller_ownership(
            &tmux_ipc,
            "controller-partial-restart",
            "root",
            reused_target.clone(),
            new_pane,
        )
        .await
        .unwrap();
        write_test_startup_fence(&project_dir, &pending);
        super::persist_pending_controller_ownership(&project_dir, &pending)
            .await
            .unwrap();
        tmux.set_partial_window_owner(&reused_target, "foreign-agent");

        let error = ordered_service_using_tmux_route(&project_dir, &tmux.session, &reused_target)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .expect_err("partial ownership cannot authorize replacement");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert!(
            format!("{error:#}").contains("incomplete ownership evidence"),
            "unexpected diagnostic: {error:#}"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            before
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-partial", &first_id),
            1
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_holds_when_target_inspection_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-unavailable").unwrap(),
            slug: Slug::try_from_str("ordered-unavailable").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-unavailable").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-unavailable"),
            display_name: "🤖 ordered-unavailable".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-unavailable".to_string()),
        };
        let agent_dir = project_dir.join(".exo/agents/ordered-unavailable");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        let first_id = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let before = std::fs::read(agent_dir.join("invocation.json")).unwrap();

        tmux.kill_server();
        let error = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .expect_err("unavailable tmux inspection cannot authorize replacement");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            before
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-unavailable", &first_id),
            1
        );
    }

    fn init_ordered_test_repo(project_dir: &Path) {
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(project_dir)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.invalid"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"]);
        run_git(&["commit", "-q", "-m", "seed"]);
    }

    fn ordered_test_record(project_dir: &Path, name: &str) -> AgentIdentityRecord {
        AgentIdentityRecord {
            agent_name: AgentName::try_from_str(name).unwrap(),
            slug: Slug::try_from_str(name).unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str(&format!("main.{name}")).unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees").join(name),
            display_name: format!("🤖 {name}"),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some(name.to_string()),
        }
    }

    async fn provision_initial_ordered_controller(
        project_dir: &Path,
        tmux: &OrderedTestTmux,
        record: AgentIdentityRecord,
    ) -> String {
        let target = tmux.window_id_for_session();
        ordered_service_using_tmux_route(project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .expect("the initial ordered controller starts on its original server")
    }

    async fn restart_ordered_server_with_pending_startup(
        project_dir: &Path,
        tmux: &OrderedTestTmux,
        epoch: &str,
    ) -> super::ControllerPaneOwnership {
        let reused_target = tmux.restart_session_with_tl();
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        let new_pane = tmux_ipc
            .pane_snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|pane| pane.window_id == reused_target)
            .expect("the fresh TL window has a pane")
            .pane_id;
        std::fs::write(
            project_dir.join(".exo/tl-loop/root.controller-epoch"),
            format!("{epoch}\n"),
        )
        .unwrap();
        let pending =
            super::capture_controller_ownership(&tmux_ipc, epoch, "root", reused_target, new_pane)
                .await
                .expect("init captures the exact new gated startup target");
        write_test_startup_fence(project_dir, &pending);
        super::persist_pending_controller_ownership(project_dir, &pending)
            .await
            .unwrap();
        pending
    }

    async fn assert_single_current_generation(
        project_dir: &Path,
        agent: &str,
        successor_id: &str,
        predecessor_id: &str,
        expected_generation: u64,
    ) {
        let agent_dir = project_dir.join(".exo/agents").join(agent);
        let current = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(current.invocation_id, successor_id);
        assert_eq!(current.generation, expected_generation);
        assert_eq!(current.status, InvocationStatus::Running);
        assert!(current.is_live());
        assert_eq!(
            current.prior_invocation_id.as_deref(),
            Some(predecessor_id),
            "the parent dispatch binding records the interrupted predecessor"
        );
        assert_eq!(
            invocation_start_count(project_dir, agent, successor_id),
            1,
            "exactly one successor is registered"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_reuses_same_server_live_owner_without_terminalizing() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-same-server");
        let agent_dir = project_dir.join(".exo/agents/ordered-same-server");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");

        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(first.invocation_id, first_id);
        assert!(first.is_live());

        // Ownership tags can be cleared by a same-server window reload while
        // the exact committed controller process is still alive. That must be
        // treated as the current owner, not as a recycled target.
        tmux.clear_window_ownership(&target);
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap(),
            first_id,
            "the genuinely live same-server owner is reused"
        );
        let reused = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(reused.generation, first.generation);
        assert_eq!(reused.invocation_id, first_id);
        assert_eq!(reused.status, InvocationStatus::Running);
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-same-server", &first_id),
            1,
            "reuse does not register a duplicate start"
        );
        assert_eq!(
            crate::services::EventLog::open(project_dir.join(".exo/events"))
                .unwrap()
                .ledger()
                .read_events()
                .unwrap()
                .into_iter()
                .filter(|event| {
                    event.event.event_type == "agent.invocation.finished"
                        && event.event.agent_id.as_deref() == Some("ordered-same-server")
                })
                .count(),
            0,
            "reuse never terminalizes the live owner"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_holds_on_live_owner_that_is_not_the_pending_startup_target() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-foreign-owner");
        let agent_dir = project_dir.join(".exo/agents/ordered-foreign-owner");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();
        let before = std::fs::read(agent_dir.join("invocation.json")).unwrap();

        // The historical controller is still live, but the ownership tags are
        // missing and the startup transaction points at a different live pane.
        // Numeric target equality must not authorize adoption.
        tmux.clear_window_ownership(&target);
        let foreign_pane = tmux.split_pane(&target);
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        std::fs::write(
            project_dir.join(".exo/tl-loop/root.controller-epoch"),
            "controller-foreign-owner-restart\n",
        )
        .unwrap();
        let pending = super::capture_controller_ownership(
            &tmux_ipc,
            "controller-foreign-owner-restart",
            "root",
            target.clone(),
            foreign_pane.clone(),
        )
        .await
        .unwrap();
        write_test_startup_fence(&project_dir, &pending);
        super::persist_pending_controller_ownership(&project_dir, &pending)
            .await
            .unwrap();

        let error = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target)
            .await
            .provision_ordered_sub_tl(record)
            .await
            .expect_err("a live non-current owner is held");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert!(
            {
                let diagnostic = format!("{error:#}");
                diagnostic.contains("may still own the delivery target")
                    || diagnostic.contains("bound to a different delivery target")
            },
            "unexpected diagnostic: {error:#}"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            before,
            "the held invocation checkpoint is not rewritten"
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-foreign-owner", &first_id),
            1
        );
        assert!(
            tmux_ipc.pane_exists(&foreign_pane).await.unwrap(),
            "the unrelated live pane is never killed"
        );
        assert!(
            tmux_ipc
                .pane_snapshot(
                    &tmux.session,
                    &target,
                    &first.routing.pane_id.clone().unwrap()
                )
                .await
                .unwrap()
                .is_some(),
            "the historical live controller pane is never replaced"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_converges_when_crash_precedes_child_repair_after_pending_persist() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-crash-before-repair");
        let agent_dir = project_dir.join(".exo/agents/ordered-crash-before-repair");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-crash-before-repair",
        )
        .await;

        // Crash boundary: the pending target exists, but no child repair ran.
        // Re-running production provisioning must reconcile exactly once.
        let successor_id =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap();
        assert_ne!(successor_id, first_id);
        assert_single_current_generation(
            &project_dir,
            "ordered-crash-before-repair",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_converges_when_crash_precedes_successor_creation() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-crash-before-successor");
        let agent_dir = project_dir.join(".exo/agents/ordered-crash-before-successor");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-crash-before-successor",
        )
        .await;
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);

        // Crash boundary: the superseded predecessor was terminalized, then the
        // process died before creating its successor.
        invocation::finish_invocation_after_superseded_target(
            &agent_dir,
            &first,
            &tmux_ipc,
            &project_dir,
            "the tmux server lifetime that owned the prior controller ended",
            "controller_target_superseded_on_reprovision",
        )
        .await
        .unwrap();
        assert!(!read_invocation(&agent_dir)
            .await
            .unwrap()
            .unwrap()
            .is_live());

        let successor_id =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap();
        assert_single_current_generation(
            &project_dir,
            "ordered-crash-before-successor",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn superseded_terminalization_converges_after_the_monitor_retires_the_predecessor() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-monitor-retires-predecessor");
        let agent_dir = project_dir.join(".exo/agents/ordered-monitor-retires-predecessor");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        provision_initial_ordered_controller(&project_dir, &tmux, record).await;
        let predecessor = read_invocation(&agent_dir).await.unwrap().unwrap();
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);

        // The invocation monitor owns the same retirement boundary: when the
        // controller target disappears it retires this exact generation.
        invocation::finish_invocation_and_tombstone_for_invocation(
            &agent_dir,
            &predecessor.routing,
            &predecessor.invocation_id,
            InvocationStatus::Killed,
            None,
            invocation::InvocationExitContext {
                reason: Some("tmux_target_exited_without_exit_marker".to_string()),
                classification: Some("missing_exit_marker".to_string()),
                stderr_tail: None,
            },
        )
        .await
        .unwrap();

        // A reprovision that observed the crash boundary before the monitor's
        // write must adopt the durable terminal generation instead of failing
        // closed against its now-stale observation.
        let finished = invocation::finish_invocation_after_superseded_target(
            &agent_dir,
            &predecessor,
            &tmux_ipc,
            &project_dir,
            "the tmux server lifetime that owned the prior controller ended",
            "controller_target_superseded_on_reprovision",
        )
        .await
        .unwrap();
        assert_eq!(finished.invocation_id, predecessor.invocation_id);
        assert_eq!(finished.generation, predecessor.generation);
        assert!(!finished.is_live());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_converges_when_crash_precedes_parent_binding_and_release() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-crash-before-release");
        let agent_dir = project_dir.join(".exo/agents/ordered-crash-before-release");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-crash-before-release",
        )
        .await;
        let successor_id =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .unwrap();
        assert_single_current_generation(
            &project_dir,
            "ordered-crash-before-release",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;
        assert!(
            super::controller_lifecycle::pending_controller_ownership_path(&project_dir).exists(),
            "the crash leaves the pending startup target durable"
        );
        let committed = super::read_controller_ownership(&project_dir)
            .await
            .unwrap();
        assert_eq!(
            committed.controller_epoch, "test-epoch",
            "the old committed target is not advanced before startup release"
        );

        // Crash boundary: the successor exists, but the parent binding and
        // startup release never completed. Re-running provisioning must reuse
        // the same generation instead of creating a duplicate successor.
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap(),
            successor_id
        );
        assert_single_current_generation(
            &project_dir,
            "ordered-crash-before-release",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_converges_when_crash_precedes_pending_commit() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-crash-before-commit");
        let agent_dir = project_dir.join(".exo/agents/ordered-crash-before-commit");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-crash-before-commit",
        )
        .await;
        let successor_id =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record.clone())
                .await
                .unwrap();

        // Crash boundary: the startup release marker was written, but the
        // pending target was never committed. Re-running provisioning and then
        // committing must converge on the same successor exactly once.
        let release_dir = project_dir.join(".exo/tl-loop/root/controller-startup");
        std::fs::create_dir_all(&release_dir).unwrap();
        std::fs::write(
            release_dir.join(format!("{}.release", pending.controller_epoch)),
            b"released\n",
        )
        .unwrap();
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap(),
            successor_id
        );
        super::persist_controller_ownership(&project_dir, &pending)
            .await
            .unwrap();
        super::clear_pending_controller_ownership(&project_dir, &pending.controller_epoch)
            .await
            .unwrap();
        assert!(
            !super::controller_lifecycle::pending_controller_ownership_path(&project_dir).exists()
        );
        assert_eq!(
            super::read_controller_ownership(&project_dir)
                .await
                .unwrap()
                .controller_epoch,
            pending.controller_epoch
        );
        assert_single_current_generation(
            &project_dir,
            "ordered-crash-before-commit",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn ordered_sub_tl_reconciles_siblings_sharing_the_tl_target() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let first_record = ordered_test_record(&project_dir, "ordered-shared-a");
        let second_record = ordered_test_record(&project_dir, "ordered-shared-b");
        let first_dir = project_dir.join(".exo/agents/ordered-shared-a");
        let second_dir = project_dir.join(".exo/agents/ordered-shared-b");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, first_record.clone()).await;
        let first = read_invocation(&first_dir).await.unwrap().unwrap();
        // The second sibling must be accepted even though the first sibling
        // currently holds the single window/pane ownership tag.
        let second_id =
            provision_initial_ordered_controller(&project_dir, &tmux, second_record.clone()).await;
        let second = read_invocation(&second_dir).await.unwrap().unwrap();
        assert_ne!(first_id, second_id);

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-shared-siblings-restart",
        )
        .await;

        // An independent worker lives in the fresh TL window on another pane
        // and must survive the shared-controller reconciliation.
        let worker_pane = tmux.split_pane(&pending.window_id);
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);

        let first_successor =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(first_record)
                .await
                .unwrap();
        assert_single_current_generation(
            &project_dir,
            "ordered-shared-a",
            &first_successor,
            &first_id,
            first.generation + 1,
        )
        .await;
        let second_successor =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(second_record)
                .await
                .unwrap();
        assert_single_current_generation(
            &project_dir,
            "ordered-shared-b",
            &second_successor,
            &second_id,
            second.generation + 1,
        )
        .await;
        assert_ne!(first_successor, second_successor);
        assert!(
            tmux_ipc.pane_exists(&worker_pane).await.unwrap(),
            "the independent worker pane is preserved across shared reconciliation"
        );
        // Repeating either sibling must not create yet another generation.
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(ordered_test_record(&project_dir, "ordered-shared-a"))
                .await
                .unwrap(),
            first_successor
        );
        assert_eq!(
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(ordered_test_record(&project_dir, "ordered-shared-b"))
                .await
                .unwrap(),
            second_successor
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn concurrent_ordered_sub_tl_provisioning_creates_exactly_one_successor() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-concurrent");
        let agent_dir = project_dir.join(".exo/agents/ordered-concurrent");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-concurrent-restart",
        )
        .await;
        let service =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id).await;
        let (left, right) = tokio::join!(
            service.provision_ordered_sub_tl(record.clone()),
            service.provision_ordered_sub_tl(record)
        );
        let left = left.expect("the first concurrent provisioning converges");
        let right = right.expect("the second concurrent provisioning converges");
        assert_eq!(left, right, "concurrent provisioning yields one successor");
        assert_single_current_generation(
            &project_dir,
            "ordered-concurrent",
            &left,
            &first_id,
            first.generation + 1,
        )
        .await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provisioning_racing_workspace_shutdown_keeps_one_coherent_controller() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-shutdown-race");
        let agent_dir = project_dir.join(".exo/agents/ordered-shutdown-race");
        std::fs::create_dir_all(project_dir.join(".exo/agents/root")).unwrap();
        std::fs::write(project_dir.join(".exo/agents/root/.birth_branch"), "main\n").unwrap();
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-shutdown-race",
        )
        .await;
        let unrelated = tmux.new_target("unrelated-worker");
        let service =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id).await;
        let successor_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        assert_single_current_generation(
            &project_dir,
            "ordered-shutdown-race",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;

        let (shutdown, provisioned) = tokio::join!(
            service.shutdown_workspace_control_plane(),
            service.provision_ordered_sub_tl(record)
        );
        assert_eq!(shutdown.unwrap().status, "complete");
        if let Ok(provisioned_id) = provisioned {
            assert_eq!(
                provisioned_id, successor_id,
                "a racing provision reuses the one successor"
            );
        }
        let current = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(current.invocation_id, successor_id);
        assert_eq!(current.generation, first.generation + 1);
        assert!(
            !current.is_live(),
            "the workspace shutdown persists an accurate interruption"
        );
        assert_eq!(
            current.exit_classification.as_deref(),
            Some("workspace_control_plane_shutdown")
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-shutdown-race", &successor_id),
            1,
            "the race never registers a duplicate successor"
        );
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        assert!(
            tmux_ipc.window_exists(&unrelated).await.unwrap(),
            "an unrelated window on the same server survives the race"
        );
        assert_eq!(
            service
                .shutdown_workspace_control_plane()
                .await
                .unwrap()
                .status,
            "already_complete"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn repeated_ordered_provisioning_and_shutdown_have_no_duplicate_effects() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-repeat");
        let agent_dir = project_dir.join(".exo/agents/ordered-repeat");
        std::fs::create_dir_all(project_dir.join(".exo/agents/root")).unwrap();
        std::fs::write(project_dir.join(".exo/agents/root/.birth_branch"), "main\n").unwrap();
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let unrelated = tmux.new_target("unrelated-window");
        let service = ordered_service_using_tmux_route(&project_dir, &tmux.session, &target).await;

        let first = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let second = service.provision_ordered_sub_tl(record).await.unwrap();
        assert_eq!(first, second, "repeat provisioning reuses one invocation");
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-repeat", &first),
            1
        );

        let shutdown = service.shutdown_workspace_control_plane().await.unwrap();
        assert_eq!(shutdown.status, "complete");
        assert_eq!(
            service
                .shutdown_workspace_control_plane()
                .await
                .unwrap()
                .status,
            "already_complete",
            "repeat shutdown is idempotent"
        );
        let tmux_ipc = super::super::tmux_ipc::TmuxIpc::new(&tmux.session);
        assert!(
            tmux_ipc.window_exists(&unrelated).await.unwrap(),
            "repeat init/shutdown never destroys an unrelated window"
        );
        assert_eq!(
            invocation_start_count(&project_dir, "ordered-repeat", &first),
            1
        );
        assert_eq!(
            read_invocation(&agent_dir)
                .await
                .unwrap()
                .unwrap()
                .invocation_id,
            first
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn late_monitor_event_from_superseded_predecessor_does_not_finish_successor() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        init_ordered_test_repo(&project_dir);
        let record = ordered_test_record(&project_dir, "ordered-late-monitor");
        let agent_dir = project_dir.join(".exo/agents/ordered-late-monitor");
        let tmux = OrderedTestTmux::new();
        let target = tmux.window_id_for_session();
        tmux.rename_window(&target, "TL");
        let first_id =
            provision_initial_ordered_controller(&project_dir, &tmux, record.clone()).await;
        let first = read_invocation(&agent_dir).await.unwrap().unwrap();

        tmux.kill_server();
        let pending = restart_ordered_server_with_pending_startup(
            &project_dir,
            &tmux,
            "controller-late-monitor-restart",
        )
        .await;
        let successor_id =
            ordered_service_using_tmux_route(&project_dir, &tmux.session, &pending.window_id)
                .await
                .provision_ordered_sub_tl(record)
                .await
                .unwrap();
        assert_single_current_generation(
            &project_dir,
            "ordered-late-monitor",
            &successor_id,
            &first_id,
            first.generation + 1,
        )
        .await;

        // The superseded monitor still holds the old routing snapshot and
        // reports an exit for the recycled numeric target. The invocation ID
        // fence must keep the successor Running.
        let result = invocation::finish_invocation_and_tombstone_for_invocation(
            &agent_dir,
            &first.routing,
            &first_id,
            InvocationStatus::Killed,
            None,
            invocation::InvocationExitContext {
                reason: Some("tmux_target_exited_without_exit_marker".to_string()),
                classification: Some("missing_exit_marker".to_string()),
                stderr_tail: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(result, invocation::InvocationFinishResult::IgnoredStale);
        let current = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(current.invocation_id, successor_id);
        assert!(current.is_live());
        assert_eq!(current.status, InvocationStatus::Running);
    }

    #[tokio::test]
    async fn ordered_sub_tl_published_resume_requires_exact_registry_evidence() {
        use crate::services::pr_registry::{
            publish_verified_head, read_published_heads, PublicationProvenance, PublishedHead,
        };

        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);

        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let route = RoutingInfo::window(super::super::tmux_ipc::WindowId::parse("@73").unwrap());
        let service = AgentControlService::new(Arc::new(services))
            .with_ordered_sub_tl_routing_for_test(route);
        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-published").unwrap(),
            slug: Slug::try_from_str("ordered-published").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-published").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-published"),
            display_name: "🤖 ordered-published".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-published".to_string()),
        };
        let first_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let agent_dir = project_dir.join(".exo/agents/ordered-published");
        finish_invocation(&agent_dir, &first_id, InvocationStatus::Killed, Some(137))
            .await
            .unwrap();
        let publication = PublishedHead {
            pr_number: 46,
            head_branch: "main.ordered-published".to_string(),
            base_branch: "main".to_string(),
            head_sha: "exact-head".to_string(),
            author_agent: Some("ordered-published".to_string()),
            author_role: Some("tl".to_string()),
            provenance: PublicationProvenance::LedgerOwned,
            slice_id: Some("ordered-published".to_string()),
            invocation_id: Some(first_id.clone()),
            invocation_trigger: Some("spawn".to_string()),
            invocation_runtime: Some("codex".to_string()),
            invocation_succession: Vec::new(),
        };
        publish_verified_head(&project_dir, publication)
            .await
            .unwrap();

        let error = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .expect_err("a published controller cannot restart without PR coordinates");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_publication_resume_required"
        );
        assert_eq!(
            read_invocation(&agent_dir)
                .await
                .unwrap()
                .unwrap()
                .invocation_id,
            first_id
        );

        let error = service
            .provision_ordered_sub_tl_with_publication(
                record.clone(),
                Some(46),
                Some("wrong-head".to_string()),
            )
            .await
            .expect_err("a changed published head must not be adopted");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_publication_resume_required"
        );
        assert_eq!(
            read_invocation(&agent_dir)
                .await
                .unwrap()
                .unwrap()
                .invocation_id,
            first_id
        );

        let resumed_id = service
            .provision_ordered_sub_tl_with_publication(
                record,
                Some(46),
                Some("exact-head".to_string()),
            )
            .await
            .expect("exact publication coordinates continue through ResumePr");
        let resumed = read_invocation(&agent_dir).await.unwrap().unwrap();
        assert_eq!(resumed.trigger, invocation::InvocationTrigger::ResumePr);
        assert_eq!(resumed.pr_number, Some(46));
        assert_eq!(resumed.head_sha.as_deref(), Some("exact-head"));
        assert_eq!(
            resumed.prior_invocation_id.as_deref(),
            Some(first_id.as_str())
        );
        assert_eq!(resumed.invocation_id, resumed_id);
        let publications = read_published_heads(&project_dir).await.unwrap();
        assert_eq!(publications.len(), 1);
        assert!(invocation_succession_reaches_current(
            &publications[0],
            &resumed_id
        ));
    }

    #[tokio::test]
    async fn ordered_sub_tl_rejects_unresolved_invocation_without_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp.path().to_path_buf();
        let run_git = |args: &[&str], directory: &std::path::Path| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(directory)
                .status()
                .unwrap();
            assert!(status.success(), "git command failed: {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"], &project_dir);
        run_git(
            &["config", "user.email", "test@example.invalid"],
            &project_dir,
        );
        run_git(&["config", "user.name", "Test"], &project_dir);
        std::fs::write(project_dir.join("seed"), "seed\n").unwrap();
        run_git(&["add", "seed"], &project_dir);
        run_git(&["commit", "-q", "-m", "seed"], &project_dir);
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.clone(),
        ));
        services.agent_resolver = Arc::new(AgentResolver::load(project_dir.clone()).await);
        let service = AgentControlService::new(Arc::new(services))
            .with_ordered_sub_tl_routing_for_test(RoutingInfo::window(
                super::super::tmux_ipc::WindowId::parse("@74").unwrap(),
            ));
        let record = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("ordered-uncertain").unwrap(),
            slug: Slug::try_from_str("ordered-uncertain").unwrap(),
            agent_type: AgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.ordered-uncertain").unwrap(),
            parent_branch: BirthBranch::try_from_str("main").unwrap(),
            working_dir: project_dir.join(".exo/worktrees/ordered-uncertain"),
            display_name: "🤖 ordered-uncertain".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: Some("ordered-uncertain".to_string()),
        };
        let first_id = service
            .provision_ordered_sub_tl(record.clone())
            .await
            .unwrap();
        let agent_dir = project_dir.join(".exo/agents/ordered-uncertain");
        let mut current = read_invocation(&agent_dir).await.unwrap().unwrap();
        current.ended_at = Some(current.started_at + 1);
        std::fs::write(
            agent_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&current).unwrap(),
        )
        .unwrap();
        let before = std::fs::read(agent_dir.join("invocation.json")).unwrap();

        let error = service
            .provision_ordered_sub_tl(record)
            .await
            .expect_err("running status with an end time is an unresolved lifecycle state");
        assert_eq!(
            error
                .downcast_ref::<super::OrderedSubTLProvisionFailure>()
                .unwrap()
                .code(),
            "ordered_sub_tl_lifecycle_blocked"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("invocation.json")).unwrap(),
            before
        );
        assert_eq!(
            read_invocation(&agent_dir)
                .await
                .unwrap()
                .unwrap()
                .invocation_id,
            first_id
        );
    }

    #[test]
    fn reviewer_spawn_defaults_do_not_inherit_worker_settings() {
        let service = AgentControlService::new(test_services(PathBuf::from(".")))
            .with_spawn_agent_model(Some("opencode-go/deepseek-v4-pro".to_string()))
            .with_spawn_agent_effort(Some("low".to_string()))
            .with_reviewer_effort(Some("high".to_string()));

        assert_eq!(
            service.default_model_for_spawn(AgentType::Codex, Some("reviewer")),
            None
        );
        assert_eq!(
            service.default_model_for_spawn(AgentType::OpenCode, Some("reviewer")),
            None
        );
        assert_eq!(
            service.default_model_for_spawn(AgentType::Codex, Some("dev")),
            Some("opencode-go/deepseek-v4-pro")
        );
        assert_eq!(
            service.default_effort_for_spawn(Some("reviewer")),
            Some("high")
        );
        assert_eq!(service.default_effort_for_spawn(Some("dev")), Some("low"));
    }

    #[test]
    fn leaf_launch_command_threads_spawn_leaf_options_model() {
        let service = AgentControlService::new(test_services(PathBuf::from(".")))
            .with_spawn_agent_model(Some("config-default".to_string()));
        let env = HashMap::new();

        let overridden = SpawnLeafOptions {
            task: "implement it".to_string(),
            branch_name: "leaf-a".to_string(),
            role: None,
            agent_type: AgentType::OpenCode,
            model: Some("override-model".to_string()),
            claude_flags: ClaudeSpawnFlags::default(),
            standalone_repo: false,
            allowed_dirs: Vec::new(),
            start_point: None,
            base_branch: None,
            expected_agent_name: None,
            invocation_pr_number: None,
            recovery_lineage: None,
            effort: None,
            role_route: None,
        };
        let command = service.leaf_launch_command(
            AgentType::OpenCode,
            "dev",
            &overridden,
            None,
            &env,
            Path::new("/tmp/worktree"),
        );
        assert!(
            command.contains("--model override-model"),
            "override model missing from launch command: {command}"
        );

        let defaulted = SpawnLeafOptions {
            model: None,
            ..overridden
        };
        let default_command = service.leaf_launch_command(
            AgentType::OpenCode,
            "dev",
            &defaulted,
            None,
            &env,
            Path::new("/tmp/worktree"),
        );
        assert!(
            default_command.contains("--model config-default"),
            "static default model missing from launch command: {default_command}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_codex_reviewer_config_uses_reviewer_instructions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let codex_home = project_dir.join("codex-home");
        std::env::set_var("CODEX_HOME", &codex_home);
        let services = test_services(project_dir.clone());
        let service = AgentControlService::new(services);
        let agent_dir = project_dir.join("reviewer-agent");

        service
            .write_codex_config_files(
                &agent_dir,
                &crate::domain::Role::reviewer(),
                &AgentName::try_from_str("reviewer-agent")
                    .expect("literal validated string is non-empty"),
                Some("gpt-5.2"),
                &HashMap::new(),
            )
            .await
            .unwrap();

        let config = tokio::fs::read_to_string(agent_dir.join(".codex/config.toml"))
            .await
            .unwrap();
        let parsed: toml::Value = toml::from_str(&config).expect("valid Codex config TOML");
        let instructions = parsed["developer_instructions"]
            .as_str()
            .expect("developer instructions are rendered");

        assert!(instructions.contains("# ExoMonad Reviewer Agent Protocol"));
        assert!(instructions.contains("approve_pr"));
        assert!(instructions.contains("request_changes"));
        assert!(instructions.contains("no network access"));
        assert!(instructions.contains("watcher reads Forgejo reviews"));
        assert!(instructions.contains("Call `check_inbox`"));
        assert!(!instructions.contains("notify_parent"));
        let lower = instructions.to_lowercase();
        assert!(!lower.contains("curl -") && !lower.contains("curl http"));
        assert!(!instructions.contains("# ExoMonad Dev Agent Protocol"));
        assert_eq!(parsed["model"].as_str(), Some("gpt-5.2"));
        assert!(codex_home.join("config.toml").exists());
        assert!(!agent_dir.join(".codex/hooks.json").exists());
        std::env::remove_var("CODEX_HOME");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_codex_reviewer_config_preserves_luna_xhigh() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let codex_home = project_dir.join("codex-home");
        std::env::set_var("CODEX_HOME", &codex_home);
        let services = test_services(project_dir.clone());
        let service = AgentControlService::new(services)
            .with_reviewer_model(Some("gpt-5.6-luna".to_string()))
            .with_reviewer_effort(Some("xhigh".to_string()));
        let agent_dir = project_dir.join("reviewer-luna-agent");

        service
            .write_agent_mcp_config(
                &project_dir,
                &agent_dir,
                AgentType::Codex,
                &crate::domain::Role::reviewer(),
            )
            .await
            .unwrap();

        let config = tokio::fs::read_to_string(agent_dir.join(".codex/config.toml"))
            .await
            .unwrap();
        let parsed: toml::Value = toml::from_str(&config).expect("valid Codex config TOML");
        assert_eq!(parsed["model"].as_str(), Some("gpt-5.6-luna"));
        assert_eq!(parsed["model_reasoning_effort"].as_str(), Some("xhigh"));
        std::env::remove_var("CODEX_HOME");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn test_codex_worker_config_uses_worker_instructions() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let codex_home = project_dir.join("codex-home");
        std::env::set_var("CODEX_HOME", &codex_home);
        let services = test_services(project_dir.clone());
        let service = AgentControlService::new(services);
        let agent_dir = project_dir.join("worker-agent");

        service
            .write_codex_config_files(
                &agent_dir,
                &crate::domain::Role::worker(),
                &AgentName::try_from_str("worker-agent")
                    .expect("literal validated string is non-empty"),
                None,
                &HashMap::new(),
            )
            .await
            .unwrap();

        let config = tokio::fs::read_to_string(agent_dir.join(".codex/config.toml"))
            .await
            .unwrap();
        let parsed: toml::Value = toml::from_str(&config).expect("valid Codex config TOML");
        let instructions = parsed["developer_instructions"]
            .as_str()
            .expect("developer instructions are rendered");

        assert!(instructions.contains("# ExoMonad Worker Agent Protocol"));
        assert!(instructions.contains("chainlink_session_work"));
        assert!(instructions.contains("chainlink_session_end"));
        assert!(instructions.contains("Call `check_inbox`"));
        assert!(!instructions.contains("chainlink_issue_close"));
        assert!(!instructions.contains("chainlink_agent_init"));
        assert!(!instructions.contains("# ExoMonad Dev Agent Protocol"));
        assert!(codex_home.join("config.toml").exists());
        assert!(!agent_dir.join(".codex/hooks.json").exists());
        std::env::remove_var("CODEX_HOME");
    }

    /// Asserts the trust state one Codex config write must leave behind: the
    /// project trust entry plus one `[hooks.state]` entry per rendered hook.
    fn assert_codex_trust_matches_config(codex_home: &Path, agent_dir: &Path) {
        let user_config_path = codex_home.join("config.toml");
        let raw = std::fs::read_to_string(&user_config_path).unwrap();
        let user: toml::Value = toml::from_str(&raw).expect("valid Codex user config TOML");
        let project = agent_dir.display().to_string();
        assert_eq!(
            user["projects"][&project]["trust_level"].as_str(),
            Some("trusted"),
            "one config write must leave matching Codex project trust for {project}"
        );
        let config_path = agent_dir.join(".codex/config.toml");
        let key_source = config_path.display().to_string();
        for event in ["pre_tool_use", "post_tool_use", "stop"] {
            let key = format!("{key_source}:{event}:0:0");
            let hash = user["hooks"]["state"][&key]["trusted_hash"]
                .as_str()
                .unwrap_or_else(|| panic!("hook trust for {event} was seeded under {key}"));
            assert!(hash.starts_with("sha256:"), "{key} recorded {hash}");
        }
    }

    /// Every Codex agent shape leaves, workers, and reviewers are spawned as
    /// must leave identical trust state for the same rendered config.
    #[tokio::test]
    #[serial_test::serial]
    async fn every_spawned_codex_role_leaves_matching_trust_state() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let codex_home = project_dir.join("codex-home");
        std::env::set_var("CODEX_HOME", &codex_home);
        let service = AgentControlService::new(test_services(project_dir.clone()));
        let extra = HashMap::new();

        for role in ["dev", "worker", "reviewer"] {
            let agent_dir = project_dir.join(format!("issue-1-{role}-codex"));
            let role = crate::domain::Role::from(role);
            service
                .write_codex_config_files(
                    &agent_dir,
                    &role,
                    &AgentName::try_from_str(&format!("issue-1-{role}-codex"))
                        .expect("generated agent name is non-empty"),
                    None,
                    &extra,
                )
                .await
                .unwrap();

            assert!(
                agent_dir.join(".codex/config.toml").exists(),
                "role {role} wrote no Codex config"
            );
            assert_codex_trust_matches_config(&codex_home, &agent_dir);
        }
        std::env::remove_var("CODEX_HOME");
    }

    /// A dormant `resume_pr` owner is not disposed: its trust must survive a
    /// lifecycle call that only writes the config again.
    #[tokio::test]
    #[serial_test::serial]
    async fn reprovisioning_a_dormant_owner_keeps_its_trust() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let codex_home = project_dir.join("codex-home");
        std::env::set_var("CODEX_HOME", &codex_home);
        let service = AgentControlService::new(test_services(project_dir.clone()));
        let agent_dir = project_dir.join("issue-1-leaf-codex");
        let agent_name =
            AgentName::try_from_str("issue-1-leaf-codex").expect("literal is non-empty");
        let role = crate::domain::Role::dev();
        let extra = HashMap::new();

        service
            .write_codex_config_files(&agent_dir, &role, &agent_name, None, &extra)
            .await
            .unwrap();
        let after_first = std::fs::read_to_string(codex_home.join("config.toml")).unwrap();

        // Same owner, re-provisioned (spawn path re-entry). Removal is never
        // triggered by this, and the trust the owner resumed on stays intact.
        service
            .write_codex_config_files(&agent_dir, &role, &agent_name, None, &extra)
            .await
            .unwrap();

        assert_eq!(
            after_first,
            std::fs::read_to_string(codex_home.join("config.toml")).unwrap(),
            "re-provisioning a dormant owner must not disturb its trust state"
        );
        assert_codex_trust_matches_config(&codex_home, &agent_dir);
        std::env::remove_var("CODEX_HOME");
    }

    #[tokio::test]
    async fn test_create_socket_symlink() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().to_path_buf();
        let exo_dir = project_dir.join(".exo");
        tokio::fs::create_dir_all(&exo_dir).await.unwrap();
        tokio::fs::write(exo_dir.join("server.sock"), "placeholder")
            .await
            .unwrap();

        let services = test_services(project_dir.clone());
        let service = AgentControlService::new(services);

        let worktree = temp_dir.path().join("child-wt");
        tokio::fs::create_dir_all(&worktree).await.unwrap();

        service.create_socket_symlink(&worktree).await;

        let link = worktree.join(".exo/server.sock");
        assert!(link.exists(), "Symlink should exist");
        let target = tokio::fs::read_link(&link).await.unwrap();
        assert!(
            target.is_absolute(),
            "socket symlink target should be absolute"
        );
        assert_eq!(target, project_dir.join(".exo/server.sock"));
        assert!(
            worktree.join(".exo/tmp").is_dir(),
            "file-indirect injection dir should exist"
        );
    }

    #[test]
    fn test_common_spawn_env_core_vars() {
        let services = test_services(PathBuf::from("."));
        let service = AgentControlService::new(services).with_birth_branch(
            BirthBranch::try_from_str("main.tl-auth")
                .expect("literal validated string is non-empty"),
        );

        let agent = AgentName::try_from_str("fix-oauth-codex")
            .expect("literal validated string is non-empty");
        let session_id = BranchName::try_from_str("main.tl-auth.fix-oauth-codex")
            .expect("literal validated string is non-empty");
        let role = crate::domain::Role::dev();

        let env = service.common_spawn_env(&agent, &session_id, &role);

        assert_eq!(env.get("EXOMONAD_AGENT_ID").unwrap(), "fix-oauth-codex");
        assert_eq!(
            env.get("EXOMONAD_SESSION_ID").unwrap(),
            "main.tl-auth.fix-oauth-codex"
        );
        assert_eq!(env.get("EXOMONAD_ROLE").unwrap(), "dev");
        assert_eq!(
            env.get("EXOMONAD_PARENT_AGENT").unwrap(),
            "main.tl-auth",
            "Parent agent should be the service's own birth branch"
        );
    }

    #[test]
    fn test_common_spawn_env_names_the_invocation_owned_usage_source() {
        let project_dir = PathBuf::from("/tmp/exo-test-project");
        let services = test_services(project_dir);
        let service = AgentControlService::new(services).with_birth_branch(
            BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
        );
        let agent = AgentName::try_from_str("fix-oauth-claude")
            .expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("main.fix-oauth-claude").expect("validated branch");
        let env = service.common_spawn_env(&agent, &session_id, &crate::domain::Role::dev());

        assert_eq!(
            env.get("EXOMONAD_INVOCATION_USAGE_FILE")
                .map(String::as_str),
            Some("/tmp/exo-test-project/.exo/agents/fix-oauth-claude/usage.json")
        );
    }

    #[test]
    fn test_common_spawn_env_tmux_session() {
        let services = test_services(PathBuf::from("."));
        let service = AgentControlService::new(services)
            .with_birth_branch(
                BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
            )
            .with_tmux_session("exo-test-session".to_string());

        let agent =
            AgentName::try_from_str("worker-1").expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("main").expect("literal validated string is non-empty");
        let role = crate::domain::Role::worker();

        let env = service.common_spawn_env(&agent, &session_id, &role);

        assert_eq!(
            env.get("EXOMONAD_TMUX_SESSION").unwrap(),
            "exo-test-session"
        );
    }

    #[test]
    fn test_common_spawn_env_no_tmux_session() {
        let services = test_services(PathBuf::from("."));
        let service = AgentControlService::new(services).with_birth_branch(
            BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
        );

        let agent =
            AgentName::try_from_str("worker-1").expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("main").expect("literal validated string is non-empty");
        let role = crate::domain::Role::worker();

        let env = service.common_spawn_env(&agent, &session_id, &role);

        assert!(
            !env.contains_key("EXOMONAD_TMUX_SESSION"),
            "No tmux session should be set when not configured"
        );
    }

    #[test]
    fn test_common_spawn_env_chainlink_db_directory_form() {
        let project_dir = PathBuf::from("/tmp/exo-test-project");
        let services = test_services(project_dir.clone());
        let service = AgentControlService::new(services).with_birth_branch(
            BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
        );

        let agent =
            AgentName::try_from_str("leaf-1").expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("main.leaf-1").expect("literal validated string is non-empty");
        let role = crate::domain::Role::dev();

        let env = service.common_spawn_env(&agent, &session_id, &role);

        let chainlink_db = env
            .get("CHAINLINK_DB")
            .expect("CHAINLINK_DB must be set so spawned agents resolve the canonical issues DB");

        assert_eq!(
            chainlink_db,
            &project_dir.join(".chainlink").display().to_string(),
            "CHAINLINK_DB must point at the project-root .chainlink directory"
        );
        assert!(
            !chainlink_db.ends_with("/issues.db"),
            "CHAINLINK_DB must use the directory form, not the file form — both are valid for the \
             chainlink CLI but the directory is the canonical resource and the project's single \
             source of truth across all spawn sites (init.rs uses the same form)"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_common_spawn_env_uses_reviewer_token_for_reviewer_role() {
        let services = test_services(PathBuf::from("."));
        let service = AgentControlService::new(services).with_birth_branch(
            BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
        );
        let agent = AgentName::try_from_str("review-pr-7-codex")
            .expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("review-pr-7").expect("literal validated string is non-empty");

        std::env::set_var("FORGEJO_TOKEN", "author-token");
        std::env::set_var("GH_TOKEN", "author-token");
        std::env::set_var("FORGEJO_REVIEWER_TOKEN", "reviewer-token");
        let env = service.common_spawn_env(&agent, &session_id, &crate::domain::Role::reviewer());
        std::env::remove_var("FORGEJO_TOKEN");
        std::env::remove_var("GH_TOKEN");
        std::env::remove_var("FORGEJO_REVIEWER_TOKEN");

        assert_eq!(
            env.get("FORGEJO_TOKEN").map(String::as_str),
            Some("reviewer-token")
        );
        assert_eq!(
            env.get("GH_TOKEN").map(String::as_str),
            Some("reviewer-token")
        );
        assert_eq!(
            env.get("FORGEJO_REVIEWER_TOKEN").map(String::as_str),
            Some("reviewer-token")
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_common_spawn_env_uses_config_forgejo_values_for_reviewer_role() {
        let services = test_services(PathBuf::from("."));
        let service = AgentControlService::new(services)
            .with_birth_branch(
                BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
            )
            .with_forgejo_spawn_env(
                ForgejoSpawnEnv::new(
                    Some("http://forgejo.local:3000".to_string()),
                    Some("config-author-token".to_string()),
                    Some("config-reviewer-token".to_string()),
                )
                .with_repo("config-owner", "config-repo"),
            );
        let agent = AgentName::try_from_str("review-pr-7-codex")
            .expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("review-pr-7").expect("literal validated string is non-empty");

        std::env::set_var("FORGEJO_URL", "http://stale.local:3000");
        std::env::set_var("FORGEJO_TOKEN", "stale-author-token");
        std::env::set_var("GH_TOKEN", "stale-author-token");
        std::env::set_var("FORGEJO_REVIEWER_TOKEN", "stale-reviewer-token");
        let env = service.common_spawn_env(&agent, &session_id, &crate::domain::Role::reviewer());
        std::env::remove_var("FORGEJO_URL");
        std::env::remove_var("FORGEJO_TOKEN");
        std::env::remove_var("GH_TOKEN");
        std::env::remove_var("FORGEJO_REVIEWER_TOKEN");

        assert_eq!(
            env.get("FORGEJO_URL").map(String::as_str),
            Some("http://forgejo.local:3000")
        );
        assert_eq!(
            env.get("FORGEJO_HOST").map(String::as_str),
            Some("forgejo.local:3000")
        );
        assert_eq!(
            env.get("GH_HOST").map(String::as_str),
            Some("forgejo.local:3000")
        );
        assert_eq!(
            env.get("FORGEJO_REVIEWER_TOKEN").map(String::as_str),
            Some("config-reviewer-token")
        );
        assert_eq!(
            env.get("FORGEJO_TOKEN").map(String::as_str),
            Some("config-reviewer-token"),
            "reviewer role must use the reviewer token for Forgejo API writes"
        );
        assert_eq!(
            env.get("GH_TOKEN").map(String::as_str),
            Some("config-reviewer-token")
        );
        assert_eq!(
            env.get("FORGEJO_OWNER").map(String::as_str),
            Some("config-owner")
        );
        assert_eq!(
            env.get("FORGEJO_REPO").map(String::as_str),
            Some("config-repo")
        );
        assert_eq!(env.get("REPO").map(String::as_str), Some("config-repo"));
    }

    #[test]
    #[serial_test::serial]
    fn test_common_spawn_env_codex_home_propagated() {
        // Sibling to the CHAINLINK_DB test — confirms CODEX_HOME flows through the
        // shell-prefix env path so spawned codex agents see the seeded
        // [hooks.state] entries instead of falling back to ~/.codex.
        // #[serial] required because this test mutates CODEX_HOME, which other env-mutating
        // tests in this module also touch (test_codex_*_config_uses_*_instructions).
        let project_dir = PathBuf::from("/tmp/exo-test-project");
        let services = test_services(project_dir.clone());
        let service = AgentControlService::new(services).with_birth_branch(
            BirthBranch::try_from_str("main").expect("literal validated string is non-empty"),
        );

        let agent =
            AgentName::try_from_str("leaf-1").expect("literal validated string is non-empty");
        let session_id =
            BranchName::try_from_str("main.leaf-1").expect("literal validated string is non-empty");
        let role = crate::domain::Role::dev();

        std::env::set_var("CODEX_HOME", "/tmp/exo-test-codex-home");
        let env_set = service.common_spawn_env(&agent, &session_id, &role);
        std::env::remove_var("CODEX_HOME");
        let env_unset = service.common_spawn_env(&agent, &session_id, &role);

        assert_eq!(
            env_set.get("CODEX_HOME").map(String::as_str),
            Some("/tmp/exo-test-codex-home"),
            "CODEX_HOME must be propagated into the spawn env so spawned codex panes \
             see the same hook-trust DB the Codex lifecycle seeded \
             (chainlink #259)"
        );
        assert!(
            !env_unset.contains_key("CODEX_HOME"),
            "CODEX_HOME must NOT be present in the spawn env when unset in the parent \
             process — propagation is opt-in, not synthetic"
        );
    }

    // =========================================================================
    // build_agent_command — OpenCode tests
    // =========================================================================

    fn empty_env() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn test_build_agent_command_covers_all_coding_runtimes() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        for agent_type in [
            AgentType::Claude,
            AgentType::Codex,
            AgentType::Shoal,
            AgentType::OpenCode,
        ] {
            let command = ACS::build_agent_command(
                agent_type,
                Some(prompt),
                None,
                &empty_env(),
                Path::new("/tmp/test"),
                None,
                false,
                None,
            );

            assert!(
                command.starts_with(agent_type.command()),
                "{agent_type:?} command must start with its configured harness: {command}"
            );
            assert!(
                command.contains("$(cat '/tmp/test-prompt.txt')"),
                "{agent_type:?} command must receive the assignment prompt: {command}"
            );
            assert!(
                !command.contains(" -p "),
                "{agent_type:?} must keep its interactive stdin path for live guidance: {command}"
            );
        }

        let opencode = ACS::build_agent_command(
            AgentType::OpenCode,
            Some(prompt),
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            None,
        );
        assert!(opencode.contains("opencode run"));
        assert!(!opencode.contains("--interactive"));
    }

    #[test]
    fn test_one_shot_claude_uses_print_flag_and_companions_do_not() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let one_shot = ACS::build_agent_command_with_effort(
            AgentType::Claude,
            Some(prompt),
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            Some("sonnet"),
            Some("high"),
            super::InvocationMode::OneShot,
        );
        assert!(one_shot.starts_with("claude -p --dangerously-skip-permissions"));

        let companion = ACS::build_agent_command_with_effort(
            AgentType::Claude,
            Some(prompt),
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            Some("sonnet"),
            Some("high"),
            super::InvocationMode::Interactive,
        );
        assert!(!companion.contains(" -p "));
    }

    #[test]
    fn test_one_shot_claude_with_a_usage_file_writes_the_json_envelope_there() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let mut env = HashMap::new();
        env.insert(
            "EXOMONAD_INVOCATION_USAGE_FILE".to_string(),
            "/tmp/exo-usage.json".to_string(),
        );
        let command = ACS::build_agent_command_with_effort(
            AgentType::Claude,
            Some(prompt),
            None,
            &env,
            Path::new("/tmp/test"),
            None,
            false,
            Some("sonnet"),
            None,
            super::InvocationMode::OneShot,
        );

        assert!(command.contains("--output-format json"));
        assert!(command.contains("rm -f '/tmp/exo-usage.json';"));
        assert!(
            command.contains("| tee '/tmp/exo-usage.json'"),
            "the envelope must be captured in the invocation's own file while staying visible in the pane: {command}"
        );
        assert!(
            !command.contains("> '/tmp/exo-usage.json'"),
            "stdout must not be redirected away from the pane: {command}"
        );
    }

    #[test]
    fn test_one_shot_claude_usage_capture_keeps_the_agent_exit_status() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let mut env = HashMap::new();
        env.insert(
            "EXOMONAD_INVOCATION_USAGE_FILE".to_string(),
            "/tmp/exo-usage.json".to_string(),
        );
        env.insert(
            "EXOMONAD_INVOCATION_EXIT_FILE".to_string(),
            "/tmp/exo-exit".to_string(),
        );
        let command = ACS::build_agent_command_with_effort(
            AgentType::Claude,
            Some(prompt),
            None,
            &env,
            Path::new("/tmp/test"),
            None,
            false,
            Some("sonnet"),
            None,
            super::InvocationMode::OneShot,
        );

        let exit_capture = command
            .find("status=$?")
            .expect("the agent's exit status must be captured");
        let interposed_tee = command
            .find("| tee '/tmp/exo-usage.json'")
            .expect("the envelope must be teed into the usage file");
        assert!(
            exit_capture < interposed_tee,
            "the agent status must be captured inside the tee pipeline, before tee replaces it: {command}"
        );
        assert!(
            command.starts_with("rm -f '/tmp/exo-usage.json'; {"),
            "the stale source must be retired before the tee pipeline starts, not inside it where rm and tee race: {command}"
        );
        assert!(
            command.contains("status=$(cat '/tmp/exo-exit' 2>/dev/null)"),
            "the recorded agent status must be restored after the tee pipeline: {command}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_one_shot_claude_usage_capture_executes_with_visible_output_and_exit_status() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("tempdir");
        let prompt_path = root.path().join("prompt.txt");
        std::fs::write(&prompt_path, "do the work").expect("prompt file");
        let usage_path = root.path().join("usage.json");
        let exit_path = root.path().join("exit_code");
        let bin_dir = root.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let stub_path = bin_dir.join("claude");
        std::fs::write(
            &stub_path,
            "#!/bin/sh\nprintf '{\"type\":\"result\",\"result\":\"done\"}\\n'\nexit 7\n",
        )
        .expect("stub");
        std::fs::set_permissions(&stub_path, std::fs::Permissions::from_mode(0o755))
            .expect("stub executable");

        let mut env = HashMap::new();
        env.insert(
            "EXOMONAD_INVOCATION_USAGE_FILE".to_string(),
            usage_path.display().to_string(),
        );
        env.insert(
            "EXOMONAD_INVOCATION_EXIT_FILE".to_string(),
            exit_path.display().to_string(),
        );
        env.insert(
            "PATH".to_string(),
            format!(
                "{}:{}",
                bin_dir.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        let command = ACS::build_agent_command_with_effort(
            AgentType::Claude,
            Some(prompt_path.as_path()),
            None,
            &env,
            root.path(),
            None,
            false,
            None,
            None,
            super::InvocationMode::OneShot,
        );

        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&command)
            .current_dir(root.path())
            .output()
            .expect("run composed command");

        let envelope = "{\"type\":\"result\",\"result\":\"done\"}\n";
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            envelope,
            "the pane must still receive the envelope: {command}"
        );
        assert_eq!(
            std::fs::read_to_string(&usage_path).expect("usage file"),
            envelope,
            "the invocation-owned file must still receive the envelope"
        );
        assert_eq!(
            std::fs::read_to_string(&exit_path)
                .expect("exit marker")
                .trim(),
            "7",
            "the exit marker must carry the agent's status, not tee's"
        );
        assert_eq!(
            output.status.code(),
            Some(7),
            "the composed command must report the agent's status: {command}"
        );
    }

    #[test]
    fn test_interactive_claude_and_other_harnesses_do_not_request_the_usage_envelope() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let mut env = HashMap::new();
        env.insert(
            "EXOMONAD_INVOCATION_USAGE_FILE".to_string(),
            "/tmp/exo-usage.json".to_string(),
        );

        for (agent_type, mode) in [
            (AgentType::Claude, super::InvocationMode::Interactive),
            (AgentType::Codex, super::InvocationMode::OneShot),
            (AgentType::OpenCode, super::InvocationMode::OneShot),
        ] {
            let command = ACS::build_agent_command_with_effort(
                agent_type,
                Some(prompt),
                None,
                &env,
                Path::new("/tmp/test"),
                None,
                false,
                None,
                None,
                mode,
            );
            assert!(
                !command.contains("--output-format json"),
                "{agent_type:?} has no established usage envelope: {command}"
            );
            assert!(
                !command.contains("> '/tmp/exo-usage.json'")
                    && !command.contains("| tee '/tmp/exo-usage.json'"),
                "{agent_type:?} must not claim a usage source: {command}"
            );
            assert!(
                command.contains("rm -f '/tmp/exo-usage.json';"),
                "{agent_type:?} must retire a stale source at launch: {command}"
            );
        }
    }

    #[test]
    fn test_one_shot_does_not_change_codex_or_opencode_commands() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        for agent_type in [AgentType::Codex, AgentType::OpenCode] {
            let interactive = ACS::build_agent_command_with_effort(
                agent_type,
                Some(prompt),
                None,
                &empty_env(),
                Path::new("/tmp/test"),
                None,
                false,
                None,
                None,
                super::InvocationMode::Interactive,
            );
            let one_shot = ACS::build_agent_command_with_effort(
                agent_type,
                Some(prompt),
                None,
                &empty_env(),
                Path::new("/tmp/test"),
                None,
                false,
                None,
                None,
                super::InvocationMode::OneShot,
            );
            assert_eq!(
                interactive, one_shot,
                "{agent_type:?} launch must be unchanged"
            );
        }
    }

    #[test]
    fn test_build_agent_command_opencode_no_prompt() {
        let cmd = ACS::build_agent_command(
            AgentType::OpenCode,
            None,
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            None,
        );
        assert_eq!(cmd, "opencode");
    }

    #[test]
    fn test_build_agent_command_records_exit_status_when_requested() {
        let mut env = HashMap::new();
        env.insert(
            "EXOMONAD_INVOCATION_EXIT_FILE".to_string(),
            "/tmp/exomonad-exit-code".to_string(),
        );
        env.insert(
            "EXOMONAD_INVOCATION_STDERR_FILE".to_string(),
            "/tmp/exomonad-stderr-tail".to_string(),
        );
        let command = ACS::build_agent_command(
            AgentType::Codex,
            None,
            None,
            &env,
            Path::new("/tmp/test"),
            None,
            false,
            None,
        );

        assert!(command.contains("status=$?"));
        assert!(command.contains("/tmp/exomonad-exit-code"));
        assert!(command.ends_with("exit \"$status\"; } 2> '/tmp/exomonad-stderr-tail'"));
    }

    #[test]
    fn test_build_agent_command_opencode_with_prompt_no_model() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let cmd = ACS::build_agent_command(
            AgentType::OpenCode,
            Some(prompt),
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            None,
        );
        assert_eq!(
            cmd,
            "opencode run --standalone \"$(cat '/tmp/test-prompt.txt')\""
        );
    }

    #[test]
    fn test_build_agent_command_opencode_with_prompt_and_model() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let cmd = ACS::build_agent_command(
            AgentType::OpenCode,
            Some(prompt),
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            Some("anthropic/claude-sonnet-4-5"),
        );
        assert_eq!(
            cmd,
            "opencode run --standalone --model anthropic/claude-sonnet-4-5 \"$(cat '/tmp/test-prompt.txt')\""
        );
    }

    #[test]
    fn test_build_agent_command_opencode_fork_session_with_model() {
        let prompt = Path::new("/tmp/test-prompt.txt");
        let cmd = ACS::build_agent_command(
            AgentType::OpenCode,
            Some(prompt),
            Some("main.feature-a-opencode"),
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            Some("anthropic/claude-haiku-4-5"),
        );
        assert_eq!(
            cmd,
            "opencode run --standalone --session 'main.feature-a-opencode' --fork --model anthropic/claude-haiku-4-5 \"$(cat '/tmp/test-prompt.txt')\""
        );
    }

    #[test]
    fn test_build_agent_command_opencode_model_shell_escaping() {
        let cmd = ACS::build_agent_command(
            AgentType::OpenCode,
            None,
            None,
            &empty_env(),
            Path::new("/tmp/test"),
            None,
            false,
            Some("anthropic/claude's-model"),
        );
        // Single quote in model name must be shell-escaped
        assert_eq!(cmd, "opencode --model 'anthropic/claude'\\''s-model'");
    }

    #[test]
    fn test_build_codex_command_fresh_with_prompt_and_model() {
        let cmd = ACS::build_codex_command(
            Path::new("/tmp/worktree"),
            Some(Path::new("/tmp/test-prompt.txt")),
            Some("gpt-5.2"),
            None,
        );

        assert_eq!(
            cmd,
            "codex --dangerously-bypass-approvals-and-sandbox --cd '/tmp/worktree' --model gpt-5.2 \"$(cat '/tmp/test-prompt.txt')\""
        );
    }

    #[test]
    fn test_build_codex_command_fork_with_model() {
        let cmd = ACS::build_codex_command(
            Path::new("/tmp/worktree"),
            Some(Path::new("/tmp/test-prompt.txt")),
            Some("gpt-5.2"),
            Some("session-123"),
        );

        assert_eq!(
            cmd,
            "codex fork 'session-123' --dangerously-bypass-approvals-and-sandbox --cd '/tmp/worktree' --model gpt-5.2"
        );
    }

    #[test]
    fn test_build_agent_command_claude_includes_effort() {
        let cmd = ACS::build_agent_command_with_effort(
            AgentType::Claude,
            Some(Path::new("/tmp/test-prompt.txt")),
            None,
            &empty_env(),
            Path::new("/tmp/worktree"),
            None,
            false,
            Some("sonnet"),
            Some("high"),
            super::InvocationMode::Interactive,
        );

        assert!(cmd.contains("--model sonnet --effort high"));
    }

    #[test]
    fn test_build_agent_command_opencode_includes_variant() {
        let cmd = ACS::build_agent_command_with_effort(
            AgentType::OpenCode,
            Some(Path::new("/tmp/test-prompt.txt")),
            None,
            &empty_env(),
            Path::new("/tmp/worktree"),
            None,
            false,
            Some("opencode-go/deepseek-v4-pro"),
            Some("high"),
            super::InvocationMode::Interactive,
        );

        assert!(cmd.contains("--model 'opencode-go/deepseek-v4-pro#high'"));
        assert!(!cmd.contains("--variant"));
    }

    #[test]
    fn test_build_codex_command_includes_effort() {
        let cmd = ACS::build_codex_command_with_effort(
            Path::new("/tmp/worktree"),
            Some(Path::new("/tmp/test-prompt.txt")),
            Some("gpt-5.2"),
            Some("xhigh"),
            None,
        );

        assert!(cmd.contains("--model gpt-5.2 -c model_reasoning_effort=\"xhigh\""));
    }

    #[test]
    fn test_opencode_effort_profile_is_role_specific() {
        let settings = ACS::generate_opencode_tl_settings_with_effort(
            "test-worker",
            "worker",
            &HashMap::new(),
            Some("high"),
        );

        assert_eq!(
            settings["agent"]["exomonad-worker"]["reasoningEffort"],
            "high"
        );
        assert!(settings["instructions"][0]
            .as_str()
            .is_some_and(|instructions| instructions.contains("# ExoMonad Worker Agent Protocol")));
    }

    #[test]
    fn test_build_agent_command_codex_includes_env_prefix() {
        let mut env = HashMap::new();
        env.insert(
            "EXOMONAD_AGENT_ID".to_string(),
            "worker-1-codex".to_string(),
        );

        let cmd = ACS::build_agent_command(
            AgentType::Codex,
            Some(Path::new("/tmp/test-prompt.txt")),
            None,
            &env,
            Path::new("/tmp/worktree"),
            None,
            false,
            None,
        );

        assert_eq!(
            cmd,
            "EXOMONAD_AGENT_ID=worker-1-codex codex --dangerously-bypass-approvals-and-sandbox --cd '/tmp/worktree' \"$(cat '/tmp/test-prompt.txt')\""
        );
    }
}
