//! Agent effect handler for the `agent.*` namespace.
//!
//! Uses proto-generated types from `exomonad_proto::effects::agent`.

use crate::domain::{
    AgentName, AgentPermissions, BirthBranch, BranchName, CIStatus, ClaudeSessionUuid, RoutingInfo,
    Slug, TeamName,
};
use crate::effects::{
    dispatch_agent_effect, AgentEffects, EffectError, EffectHandler, EffectResult, ResultExt,
    ResultExtPreserve,
};

use super::dispatch_authorization::{
    dispatch_authorization_resolution_id, read_current_recovery_gate, resolve_dispatch_declaration,
    DispatchAuthorizationResolution, DispatchDeclaration, DispatchGateAnswer,
    DispatchNoEffectProof, DispatchPrelaunchRefusal, DispatchResolutionRecord,
    ExpectedDispatchAuthorization,
};
use super::non_empty;
use crate::services::agent_control::{
    finish_invocation_and_tombstone, read_invocation, slugify, AgentControlService, AgentIdentity,
    AgentIdentityRecord, AgentInfo, AgentType as ServiceAgentType, ClaudeSpawnFlags,
    ConfiguredRuntimeRoute, InvocationFinishResult, InvocationRecord, InvocationStatus,
    RecoveryAuthorization, RecoveryInvocationLineage, RoleRouteProvenance, SpawnLeafOptions,
    SpawnOptions, SpawnSubtreeOptions, SpawnWorkerOptions, Topology, DIRTY_TL_SPAWN_PREFLIGHT_CODE,
};
use crate::services::configured_tl_preflight_runtime_paths;
use crate::services::continuation::composer::{prefix_task, resume_pr_prefix};
use crate::services::forgejo::{
    normalize_review_verdict, ForgejoPullRequest, ForgejoPullRequestReview,
};
use crate::services::pr_registry::{
    publication_history_for_slice, read_published_heads,
    resolve_live_pr_for_slice_with_abandonments, verify_current_publication_ownership,
    AbandonedAttempt, LivePrResolution, PrEntry, PrState, PublishedHead,
};
#[cfg(test)]
use crate::services::pr_registry::{
    InvocationSuccession, PrRegistry, PublicationProvenance, SuccessionReason,
};
use crate::services::supervisor_registry::SupervisorInfo;
use crate::{GithubOwner, GithubRepo, IssueNumber, PRNumber};
use async_trait::async_trait;
use chrono::Utc;
use exomonad_proto::effects::agent::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::{fs, process::Command};
use tracing::{error, info, warn};

use crate::services::{
    capture_memory, CleanupBranchActionStatus, CleanupReceipt, CleanupReceiptEntry,
    CleanupReceiptStatus, CleanupRequest as VerifiedCleanupRequest, HasAgentResolver,
    HasClaudeSessionRegistry, HasCleanupService, HasEventLog, HasForgejoClient,
    HasForgejoReviewerClient, HasGitHubClient, HasGitWorktreeService, HasInboxStore, HasProjectDir,
    HasSessionMemory, HasSupervisorRegistry, HasTeamRegistry, HasWatcherRuntimeState,
    MemoryCapture, MemoryKind,
};

/// Agent effect handler.
///
/// Handles all effects in the `agent.*` namespace by delegating to
/// the generated `dispatch_agent_effect` function.
pub struct AgentHandler<C> {
    service: Arc<AgentControlService<C>>,
    ctx: Arc<C>,
}

struct BlockedResumeAdoption<'a> {
    owner: &'a AgentIdentityRecord,
    owner_dir: &'a Path,
    request: &'a SpawnLeafSubtreeRequest,
    invocation: &'a InvocationRecord,
    route: &'a ConfiguredRuntimeRoute,
    role_route: Option<&'a RoleRouteProvenance>,
    intent_id: &'a str,
    context: &'a crate::effects::EffectContext,
}

struct RoleRouteValidation<'a> {
    expected_scope: &'a str,
    allowed_roles: &'a [&'a str],
    requested_type: AgentType,
    requested_model: Option<&'a str>,
    requested_role: Option<&'a str>,
    host_intent_id: Option<&'a str>,
    caller: &'a AgentName,
    /// Durable owner evidence used only by a blocked-leaf resume to release a
    /// reauthorized declaration over a proven no-effect predecessor.
    dispatch_supersession: Option<&'a DispatchNoEffectProof<'a>>,
}

impl<
        C: HasTeamRegistry
            + HasAgentResolver
            + HasGitHubClient
            + HasProjectDir
            + HasGitWorktreeService
            + HasInboxStore
            + HasSessionMemory
            + HasSupervisorRegistry
            + HasClaudeSessionRegistry
            + HasEventLog
            + HasForgejoClient
            + HasWatcherRuntimeState
            + 'static,
    > AgentHandler<C>
{
    pub fn new(service: Arc<AgentControlService<C>>, ctx: Arc<C>) -> Self {
        Self { service, ctx }
    }

    async fn accepted_role_route(
        &self,
        request: Option<&RoleRoute>,
        validation: RoleRouteValidation<'_>,
    ) -> EffectResult<Option<RoleRouteProvenance>> {
        let RoleRouteValidation {
            expected_scope,
            allowed_roles,
            requested_type,
            requested_model,
            requested_role,
            host_intent_id,
            caller,
            dispatch_supersession,
        } = validation;
        let Some(route) = request else {
            if host_intent_id.is_some_and(|intent| !intent.trim().is_empty())
                && self
                    .service
                    .role_route_configuration_fingerprint()
                    .is_some()
            {
                return Err(EffectError::invalid_input(
                    "controller dispatch requires its accepted role route",
                ));
            }
            return Ok(None);
        };
        let route_agent_type =
            convert_agent_type(AgentType::try_from(route.agent_type).map_err(|_| {
                EffectError::invalid_input("role route has an unknown agent type")
            })?)?;
        let route_model = non_empty(route.model.clone());
        let route_effort = non_empty(route.effort.clone());
        if route.role.trim().is_empty()
            || !allowed_roles.contains(&route.role.as_str())
            || route.scope_id != expected_scope
            || route.dispatch_intent_id.trim().is_empty()
            || route.configuration_fingerprint.trim().is_empty()
            || route.route_fingerprint.trim().is_empty()
            || route.harness != route_harness_label(route_agent_type, route_model.as_deref())
        {
            return Err(EffectError::invalid_input(
                "role route is incomplete or conflicts with the declared scope",
            ));
        }
        if requested_type != AgentType::Unspecified
            && convert_agent_type(requested_type)? != route_agent_type
        {
            return Err(EffectError::invalid_input(
                "top-level agent_type conflicts with the accepted role route",
            ));
        }
        if requested_model.is_some_and(|model| Some(model) != route_model.as_deref()) {
            return Err(EffectError::invalid_input(
                "top-level model conflicts with the accepted role route",
            ));
        }
        if requested_role.is_some_and(|role| role != route.role) {
            return Err(EffectError::invalid_input(
                "top-level role conflicts with the accepted role route",
            ));
        }
        if host_intent_id.is_some_and(|intent| intent != route.dispatch_intent_id) {
            return Err(EffectError::invalid_input(
                "role route dispatch intent does not match the launch intent",
            ));
        }
        // The host-derived intent is authoritative whenever the caller provides
        // one. Resolving the declaration and recording its launch history under
        // the request-supplied id would let a populated foreign intent select a
        // declaration that does not belong to this logical resume.
        let dispatch_intent_id = host_intent_id.unwrap_or(route.dispatch_intent_id.as_str());
        if self
            .service
            .role_route_configuration_fingerprint()
            .is_none_or(|accepted| accepted != route.configuration_fingerprint)
        {
            return Err(EffectError::invalid_input(
                "role route configuration is stale or was not accepted by this server",
            ));
        }
        self.validate_role_route_dispatch_event(
            route,
            dispatch_intent_id,
            caller,
            dispatch_supersession,
        )
        .await?;
        Ok(Some(RoleRouteProvenance {
            role: route.role.clone(),
            harness: route.harness.clone(),
            agent_type: route_agent_type,
            model: route_model,
            effort: route_effort,
            configuration_fingerprint: route.configuration_fingerprint.clone(),
            policy_fingerprint: non_empty(route.policy_fingerprint.clone()),
            manifest_digest: non_empty(route.manifest_digest.clone()),
            route_fingerprint: route.route_fingerprint.clone(),
            dispatch_intent_id: dispatch_intent_id.to_string(),
            scope_id: route.scope_id.clone(),
        }))
    }

    async fn validate_role_route_dispatch_event(
        &self,
        route: &RoleRoute,
        dispatch_intent_id: &str,
        caller: &AgentName,
        supersession: Option<&DispatchNoEffectProof<'_>>,
    ) -> EffectResult<()> {
        let log = self.ctx.event_log().ok_or_else(|| {
            EffectError::invalid_input("role route requires durable dispatch history")
        })?;
        let records = log.ledger().read_events().effect_err("agent")?;
        let route_type = AgentType::try_from(route.agent_type)
            .map_err(|_| EffectError::invalid_input("role route has an unknown agent type"))?;
        let route_model = (!route.model.is_empty()).then_some(route.model.as_str());
        let route_effort = (!route.effort.is_empty()).then_some(route.effort.as_str());
        let route_policy =
            (!route.policy_fingerprint.is_empty()).then_some(route.policy_fingerprint.as_str());
        let route_manifest =
            (!route.manifest_digest.is_empty()).then_some(route.manifest_digest.as_str());
        let declarations = records
            .iter()
            .filter(|record| {
                record.event.event_type == "tl.dispatch_intended"
                    && record.event.data["intent_id"].as_str() == Some(dispatch_intent_id)
            })
            .map(|record| DispatchDeclaration {
                run_seq: record.event.run_seq,
                agent_id: record.event.agent_id.as_deref(),
                data: &record.event.data,
            })
            .collect::<Vec<_>>();
        let launch_rows = records
            .iter()
            .filter(|record| {
                record.event.event_type == "agent.spawned"
                    && record.event.data["intent_id"].as_str() == Some(dispatch_intent_id)
            })
            .map(|record| DispatchDeclaration {
                run_seq: record.event.run_seq,
                agent_id: record.event.agent_id.as_deref(),
                data: &record.event.data,
            })
            .collect::<Vec<_>>();
        // The standalone server records every tool call, including a refused
        // blocked-leaf resume. Those rows carry the exact request arguments and
        // error envelope, so they are the durable proof that a superseded
        // declaration was refused before launch.
        let refusals = records
            .iter()
            .filter(|record| {
                record.event.event_type == "tool.called"
                    && record.event.data["tool_name"].as_str() == Some("resume_blocked_leaf")
            })
            .map(|record| DispatchPrelaunchRefusal {
                run_seq: record.event.run_seq,
                caller: record.event.agent_id.as_deref(),
                data: &record.event.data,
            })
            .collect::<Vec<_>>();
        // A caller-supplied `human_approved` flag is not durable approval. The
        // controller records every operator gate decision in this ledger, so
        // the host verifies the current per-slice recovery gate from these rows.
        let gate_answers = records
            .iter()
            .filter(|record| record.event.event_type == "tl.gate_answered")
            .map(|record| DispatchGateAnswer {
                run_seq: record.event.run_seq,
                data: &record.event.data,
            })
            .collect::<Vec<_>>();
        // A successful launch consumes the recovery gate. A repeat or
        // response-loss adoption then reuses the exact durable resolution the
        // host wrote when it accepted this declaration set.
        let resolutions = records
            .iter()
            .filter(|record| record.event.event_type == "tl.dispatch_authorization_resolved")
            .map(|record| DispatchResolutionRecord {
                run_seq: record.event.run_seq,
                data: &record.event.data,
            })
            .collect::<Vec<_>>();
        // The checkpoint is authoritative for the *current* recovery gate. It
        // is persisted before the best-effort `tl.gate_answered` emission, so a
        // ledger-only read can accept a stale approval after a later rejection
        // or reopen. A missing/unreadable checkpoint stays `None`; the resolver
        // then fails closed if any historical declaration actually needs release.
        let current_gate = if supersession.is_some() {
            read_current_recovery_gate(self.ctx.project_dir(), route.scope_id.as_str())?
        } else {
            None
        };
        let expected = ExpectedDispatchAuthorization {
            intent_id: dispatch_intent_id,
            caller: caller.as_str(),
            scope_id: route.scope_id.as_str(),
            role: route.role.as_str(),
            harness: route.harness.as_str(),
            agent_type: proto_agent_type_label(route_type),
            model: route_model,
            effort: route_effort,
            configuration_fingerprint: route.configuration_fingerprint.as_str(),
            policy_fingerprint: route_policy,
            manifest_digest: route_manifest,
            route_fingerprint: route.route_fingerprint.as_str(),
        };
        let resolution = resolve_dispatch_declaration(
            &declarations,
            &launch_rows,
            &refusals,
            &gate_answers,
            current_gate.as_ref(),
            &resolutions,
            expected,
            supersession,
        )?;
        if !resolution.superseded_run_seqs.is_empty() {
            record_dispatch_authorization_resolution(
                log,
                caller,
                dispatch_intent_id,
                route,
                &resolution,
            )?;
            // The compiled interruption acceptance stops the real server after
            // the supersession decision is durable but before the request can
            // launch anything.
            crate::e2e_interrupt::interrupt_at("authorization_persisted", dispatch_intent_id);
        }
        Ok(())
    }

    /// Auto-register a spawned child in the SupervisorRegistry.
    /// Resolves the caller's team from TeamRegistry, then maps the child key
    /// to the caller as supervisor.
    async fn register_child_supervisor(
        &self,
        child_key: &str,
        ctx: &crate::effects::EffectContext,
    ) {
        let sup_reg = self.ctx.supervisor_registry();
        let team_reg = self.ctx.team_registry();
        let agent_key = ctx.agent_name.to_string();
        let team_name = if let Some(info) = team_reg.get(&agent_key).await {
            TeamName::try_from_str(info.team_name.as_str())
                .expect("validated string input is non-empty")
        } else if let Some(info) = team_reg.get(ctx.birth_branch.as_ref()).await {
            TeamName::try_from_str(info.team_name.as_str())
                .expect("validated string input is non-empty")
        } else {
            let fallback =
                TeamName::try_from_str(format!("exo-{}", ctx.birth_branch.as_ref()).as_str())
                    .expect("validated string input is non-empty");
            info!(
                agent = %agent_key,
                child = %child_key,
                team = %fallback,
                "No team found for agent — registering supervisor with synthetic team"
            );
            fallback
        };

        sup_reg
            .register(
                &[child_key.to_string()],
                SupervisorInfo {
                    supervisor: ctx.agent_name.clone(),
                    team: team_name,
                },
            )
            .await;
    }

    /// Register a spawned child as a synthetic member in the TL's actual team.
    ///
    /// Resolves the team from TeamRegistry (same pattern as `register_child_supervisor`)
    /// so the child is registered in the user-created team (e.g., "gh-issues"), not
    /// a hardcoded "exo-{branch}" team that CC doesn't recognize.
    async fn register_synthetic_member(
        &self,
        member_name: &AgentName,
        agent_type: &str,
        ctx: &crate::effects::EffectContext,
    ) {
        let team_reg = self.ctx.team_registry();
        let agent_key = ctx.agent_name.to_string();
        let team_name = if let Some(info) = team_reg.get(&agent_key).await {
            TeamName::try_from_str(info.team_name.as_str())
                .expect("validated string input is non-empty")
        } else if let Some(info) = team_reg.get(ctx.birth_branch.as_ref()).await {
            TeamName::try_from_str(info.team_name.as_str())
                .expect("validated string input is non-empty")
        } else {
            warn!(
                member = %member_name,
                "No team found — skipping synthetic member registration"
            );
            return;
        };
        if let Err(e) = crate::services::synthetic_members::register_synthetic_member(
            &team_name,
            member_name,
            agent_type,
        ) {
            warn!(
                member = %member_name,
                team = %team_name,
                error = %e,
                "Failed to register synthetic team member (non-fatal)"
            );
        }
    }

    async fn register_claude_team_child(
        &self,
        member_name: &AgentName,
        member_type: &str,
        supervisor_key: &str,
        ctx: &crate::effects::EffectContext,
    ) {
        self.register_synthetic_member(member_name, member_type, ctx)
            .await;

        let team_reg = self.ctx.team_registry();
        let agent_key = ctx.agent_name.to_string();
        let parent_team = match team_reg.get(&agent_key).await {
            Some(info) => Some(info),
            None => team_reg.get(ctx.birth_branch.as_ref()).await,
        };
        if let Some(parent_team) = parent_team {
            let team_info = claude_teams_bridge::TeamInfo {
                team_name: parent_team.team_name.clone(),
                inbox_name: member_name.to_string(),
            };
            let child_birth_branch = format!("{}.{}", ctx.birth_branch, member_name);
            team_reg
                .register(member_name.as_ref(), team_info.clone())
                .await;
            team_reg.register(supervisor_key, team_info.clone()).await;
            team_reg.register(&child_birth_branch, team_info).await;
        }

        self.register_child_supervisor(supervisor_key, ctx).await;
    }

    /// Propagate the parent's team registration to a spawned sub-TL's identity keys.
    ///
    /// Sub-TLs don't call TeamCreate — they're part of the parent's team. But when
    /// a sub-TL spawns workers, `register_synthetic_member` looks up the sub-TL's
    /// keys in TeamRegistry and finds nothing. This method bridges that gap by
    /// registering the sub-TL's keys (agent_name, birth_branch) pointing to the
    /// parent's team.
    async fn propagate_team_to_child(
        &self,
        child_branch: &str,
        child_agent_type: crate::services::agent_control::AgentType,
        ctx: &crate::effects::EffectContext,
    ) {
        let team_reg = self.ctx.team_registry();
        let agent_key = ctx.agent_name.to_string();
        let parent_team = if let Some(info) = team_reg.get(&agent_key).await {
            info
        } else if let Some(info) = team_reg.get(ctx.birth_branch.as_ref()).await {
            info
        } else {
            warn!(
                child = %child_branch,
                "No team found for parent — skipping team propagation to sub-TL"
            );
            return;
        };

        // Derive the sub-TL's identity keys from the branch name.
        let child_identity = crate::services::agent_control::AgentIdentity::new(
            crate::services::agent_control::slugify(child_branch),
            child_agent_type,
        );
        let child_agent_name = child_identity.internal_name();
        let child_birth_branch = format!("{}.{}", ctx.birth_branch, child_agent_name);

        info!(
            child_agent = %child_agent_name,
            child_branch = %child_birth_branch,
            team = %parent_team.team_name,
            "Propagating parent team to sub-TL"
        );

        let team_info = claude_teams_bridge::TeamInfo {
            team_name: parent_team.team_name.clone(),
            inbox_name: parent_team.inbox_name.clone(),
        };

        team_reg
            .register(child_agent_name.as_str(), team_info.clone())
            .await;

        let slug = child_identity.slug();
        if slug != child_agent_name.as_str() {
            team_reg.register(slug, team_info).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enforce_harness_switch_policy(
        &self,
        ctx: &crate::effects::EffectContext,
        operation: &str,
        configured: ServiceAgentType,
        requested: AgentType,
        effective: ServiceAgentType,
        model: Option<String>,
        effort: Option<String>,
    ) -> EffectResult<()> {
        match harness_switch_decision(
            configured,
            requested,
            effective,
            harness_switch_approval_enabled(),
        ) {
            Ok(Some(policy_source)) => {
                if let Some(log) = self.ctx.event_log() {
                    let _ = log.append(
                        "agent.harness_switch",
                        ctx.agent_name.as_ref(),
                        &serde_json::json!({
                            "operation": operation,
                            "from_harness": configured.suffix(),
                            "to_harness": effective.suffix(),
                            "reason": "explicit agent_type override",
                            "approver": policy_source,
                            "policy_source": policy_source,
                            "model": model,
                            "effort": effort,
                        }),
                    );
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(message) => {
                if let Some(log) = self.ctx.event_log() {
                    let _ = log.append(
                        "agent.stuck",
                        ctx.agent_name.as_ref(),
                        &serde_json::json!({
                            "operation": operation,
                            "kind": "harness_switch_disallowed",
                            "configured_harness": configured.suffix(),
                            "requested_harness": effective.suffix(),
                            "guidance_required": true,
                            "model": model,
                            "effort": effort,
                            "policy": "configured_worker_harness",
                            "head_sha": null,
                            "head_sha_finding": "not_available_without_verified_pr_context",
                        }),
                    );
                }
                capture_memory(
                    ctx,
                    self.ctx.as_ref(),
                    harness_switch_stuck_capture(
                        operation,
                        configured,
                        effective,
                        model.as_deref(),
                        effort.as_deref(),
                    ),
                );
                Err(EffectError::invalid_input(message))
            }
        }
    }

    async fn ensure_tl_spawn_preflight(
        &self,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<()> {
        let mut failures = Vec::new();
        let mut dirty_source = false;
        let mut inspection_failed = false;

        match spawn_dirty_worktree_entries(&ctx.working_dir).await {
            Ok(report) => {
                if !report.excluded.is_empty() {
                    warn!(
                        branch = %ctx.birth_branch,
                        excluded = ?report.excluded,
                        exclusions = ?report.exclusions,
                        "tracked ExoMonad runtime state is ignored by TL preflight; keep the runtime paths out of source control and track the JSON mirror where applicable"
                    );
                }
                if !report.blocking.is_empty() {
                    dirty_source = true;
                    failures.push(dirty_worktree_message(&report.blocking));
                    failures.push(format!(
                        "TL preflight runtime exclusions (built-in plus configured): {}",
                        report.exclusions.join(", ")
                    ));
                }
            }
            Err(message) => {
                inspection_failed = true;
                failures.push(format!("worktree check failed: {message}"));
            }
        }

        if failures.is_empty() {
            info!(
                branch = %ctx.birth_branch,
                working_dir = %ctx.working_dir.display(),
                "TL preflight passed before spawning"
            );
            return Ok(());
        }

        if tl_preflight_acknowledged() {
            warn!(
                branch = %ctx.birth_branch,
                failures = ?failures,
                "TL preflight failed but user acknowledgment override is set"
            );
            return Ok(());
        }

        let message = format!(
            "TL preflight failed; spawning is blocked until the worktree is clean or the user acknowledges with EXOMONAD_TL_PREFLIGHT_ACK=1.\n{}",
            failures.join("\n")
        );
        if dirty_source && !inspection_failed {
            Err(EffectError::custom(DIRTY_TL_SPAWN_PREFLIGHT_CODE, message))
        } else {
            Err(EffectError::invalid_input(message))
        }
    }

    async fn ensure_tl_spawn_preflight_for_child(
        &self,
        ctx: &crate::effects::EffectContext,
        child_agent: &str,
        intent_id: &str,
    ) -> EffectResult<()> {
        if let Err(error) = self.ensure_tl_spawn_preflight(ctx).await {
            append_spawn_failed(
                &self.ctx,
                ctx.agent_name.as_ref(),
                child_agent,
                intent_id,
                &error,
            );
            return Err(error);
        }
        Ok(())
    }
}

#[async_trait]
impl<
        C: HasTeamRegistry
            + HasAgentResolver
            + HasGitHubClient
            + HasProjectDir
            + HasGitWorktreeService
            + HasInboxStore
            + HasSessionMemory
            + HasSupervisorRegistry
            + HasClaudeSessionRegistry
            + HasEventLog
            + HasForgejoClient
            + HasForgejoReviewerClient
            + HasCleanupService
            + HasWatcherRuntimeState
            + 'static,
    > EffectHandler for AgentHandler<C>
{
    fn namespace(&self) -> &str {
        "agent"
    }

    async fn handle(
        &self,
        effect_type: &str,
        payload: &[u8],
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<Vec<u8>> {
        dispatch_agent_effect(self, effect_type, payload, ctx).await
    }
}

/// Bounded, non-empty-line summary of a repair task for the memory ledger.
/// Never captures the full task text — only its first non-empty line, capped.
fn concise_task_summary(task: &str) -> String {
    task.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(160)
        .collect()
}

/// Build the bounded `spawned_child` memory capture for a successful spawn.
/// `branch` is empty for shared-directory workers, which have no branch.
fn spawned_child_capture(
    agent_id: &str,
    agent_type_suffix: &str,
    branch: &str,
    spawn_type: &str,
    model: Option<&str>,
    effort: Option<&str>,
    topology: &str,
) -> MemoryCapture {
    let summary = if branch.is_empty() {
        format!("Spawned {spawn_type} {agent_id} ({agent_type_suffix})")
    } else {
        format!("Spawned {spawn_type} {agent_id} on branch {branch}")
    };
    MemoryCapture {
        issue_id: None,
        kind: MemoryKind::SpawnedChild,
        importance: 60,
        summary,
        detail: None,
        metadata: Some(serde_json::json!({
            "agent_id": agent_id,
            "agent_type": agent_type_suffix,
            "branch": branch,
            "spawn_type": spawn_type,
            "model": model,
            "effort": effort,
            "topology": topology,
        })),
    }
}

/// Build the bounded `fix_direction` memory capture for a successful `resume_pr`.
#[allow(clippy::too_many_arguments)]
fn resume_fix_direction_capture(
    pr_number: u64,
    head_sha: &str,
    owner: &str,
    branch: &str,
    task: &str,
    model: Option<&str>,
    effort: Option<&str>,
    topology: &str,
) -> MemoryCapture {
    MemoryCapture {
        issue_id: None,
        kind: MemoryKind::FixDirection,
        importance: 80,
        summary: format!(
            "Resumed PR #{pr_number} (owner {owner}): {}",
            concise_task_summary(task)
        ),
        detail: None,
        metadata: Some(serde_json::json!({
            "pr_number": pr_number,
            "head_sha": head_sha,
            "owner": owner,
            "branch": branch,
            "model": model,
            "effort": effort,
            "topology": topology,
        })),
    }
}

async fn dirty_worktree_entries(project_dir: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(project_dir)
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .output()
        .await
        .map_err(|error| format!("failed to run git status --porcelain=v1 -z: {error}"))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }

    Ok(parse_git_status_paths(&output.stdout))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SpawnPreflightReport {
    blocking: Vec<String>,
    excluded: Vec<String>,
    exclusions: Vec<String>,
}

fn runtime_path_is_excluded(path: &str, exclusions: &[String]) -> bool {
    let normalized = path.strip_prefix("./").unwrap_or(path);
    exclusions.iter().any(|rule| {
        let prefix = rule.trim_end_matches('/');
        normalized == prefix || normalized.starts_with(rule)
    })
}

fn classify_spawn_preflight_entries(
    entries: Vec<String>,
    exclusions: Vec<String>,
) -> SpawnPreflightReport {
    let mut report = SpawnPreflightReport {
        exclusions,
        ..SpawnPreflightReport::default()
    };
    for entry in entries {
        if runtime_path_is_excluded(&entry, &report.exclusions) {
            report.excluded.push(entry);
        } else {
            report.blocking.push(entry);
        }
    }
    report
}

fn parse_git_status_paths(stdout: &[u8]) -> Vec<String> {
    let records: Vec<&[u8]> = stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .collect();
    let mut paths = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        if record.len() >= 4 {
            let status = &record[..2];
            paths.push(String::from_utf8_lossy(&record[3..]).into_owned());
            if status.iter().any(|byte| matches!(byte, b'R' | b'C')) {
                if let Some(previous_path) = records.get(index + 1) {
                    paths.push(String::from_utf8_lossy(previous_path).into_owned());
                    index += 1;
                }
            }
        }
        index += 1;
    }
    paths
}

async fn spawn_dirty_worktree_entries(project_dir: &Path) -> Result<SpawnPreflightReport, String> {
    let entries = dirty_worktree_entries(project_dir).await?;
    Ok(classify_spawn_preflight_entries(
        entries,
        configured_tl_preflight_runtime_paths()?,
    ))
}

fn dirty_worktree_message(entries: &[String]) -> String {
    let listed = entries
        .iter()
        .take(10)
        .map(|entry| format!("  - {entry}"))
        .collect::<Vec<_>>()
        .join("\n");
    let suffix = if entries.len() > 10 {
        format!("\n  - ... and {} more", entries.len() - 10)
    } else {
        String::new()
    };
    format!("worktree check failed: uncommitted or untracked files are present\n{listed}{suffix}")
}

fn cleanup_receipt_response(receipt: &CleanupReceipt) -> DisposeOrphanResponse {
    let mut response = empty_cleanup_response(receipt.dry_run);
    response.operator_reason = receipt.operator_reason.clone().unwrap_or_default();
    response.preserved_unique_commits = receipt.preserve_unique_commits;
    for entry in &receipt.entries {
        response.pr_number = response.pr_number.max(
            entry
                .pull_request
                .as_ref()
                .map(|request| request.number)
                .unwrap_or_default(),
        );
        if response.pr_state.is_empty() {
            response.pr_state = entry
                .pull_request
                .as_ref()
                .map(|request| request.state.clone())
                .unwrap_or_default();
        }
        if entry
            .actions
            .iter()
            .any(|action| action == "discard_dirty_changes")
        {
            if let Some(evidence) = &entry.dirty_evidence {
                response
                    .discarded_porcelain
                    .extend(evidence.porcelain.iter().cloned());
                response
                    .discarded_tracked_paths
                    .extend(evidence.tracked_paths.iter().cloned());
                response
                    .discarded_untracked_paths
                    .extend(evidence.untracked_paths.iter().cloned());
                response.discarded_changes_truncated |= evidence.truncated;
            }
        }
        append_cleanup_entry(&mut response, entry, receipt.dry_run);
    }
    let (remote_name, remote_ref, remote_head_sha, remote_outcome) =
        cleanup_remote_details(receipt);
    response.verified_remote_name = remote_name;
    response.verified_remote_ref = remote_ref;
    response.verified_remote_head_sha = remote_head_sha;
    response.remote_deletion_outcome = remote_outcome;
    response.verified = response.errors.is_empty();
    response.message = format!(
        "Verified cleanup complete: cleaned={}, skipped={}, dry_run={}",
        response.cleaned_agents.len(),
        response.skipped_agents.len(),
        receipt.dry_run
    );
    response
}

fn empty_cleanup_response(dry_run: bool) -> DisposeOrphanResponse {
    DisposeOrphanResponse {
        removed_worktree: false,
        removed_agent_dir: false,
        message: String::new(),
        pr_state: String::new(),
        pr_number: 0,
        verified: true,
        dry_run,
        cleaned_agents: Vec::new(),
        skipped_agents: Vec::new(),
        errors: Vec::new(),
        discarded_porcelain: Vec::new(),
        discarded_tracked_paths: Vec::new(),
        discarded_untracked_paths: Vec::new(),
        discarded_changes_truncated: false,
        operator_reason: String::new(),
        preserved_unique_commits: false,
        verified_remote_name: String::new(),
        verified_remote_ref: String::new(),
        verified_remote_head_sha: String::new(),
        remote_deletion_outcome: String::new(),
    }
}

fn cleanup_remote_details(receipt: &CleanupReceipt) -> (String, String, String, String) {
    let mut details = None;
    for entry in &receipt.entries {
        let Some(branch) = entry.branch.as_ref() else {
            continue;
        };
        let Some(remote_name) = branch
            .remote_name
            .as_deref()
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let remote_ref = branch
            .remote_branch
            .as_deref()
            .or(branch.branch.as_deref())
            .filter(|value| !value.is_empty())
            .map(|value| format!("refs/heads/{value}"))
            .unwrap_or_default();
        let remote_head_sha = branch.remote_head_sha.clone().unwrap_or_default();
        let outcome = cleanup_remote_outcome(&branch.remote.status).to_string();
        if let Some((_, _, _, previous_outcome)) = &mut details {
            if previous_outcome != &outcome {
                *previous_outcome = "mixed".to_string();
            }
        } else {
            details = Some((
                remote_name.to_string(),
                remote_ref,
                remote_head_sha,
                outcome,
            ));
        }
    }
    details.unwrap_or_else(|| {
        (
            String::new(),
            String::new(),
            String::new(),
            "unknown".to_string(),
        )
    })
}

fn cleanup_remote_outcome(status: &CleanupBranchActionStatus) -> &'static str {
    match status {
        CleanupBranchActionStatus::NotRequested => "not_requested",
        CleanupBranchActionStatus::WouldDelete => "would_delete",
        CleanupBranchActionStatus::DeletePending => "delete_pending",
        CleanupBranchActionStatus::Deleted => "deleted",
        CleanupBranchActionStatus::AlreadyAbsent => "already_absent",
        CleanupBranchActionStatus::Skipped => "skipped",
        CleanupBranchActionStatus::Refused => "refused",
    }
}

fn append_cleanup_entry(
    response: &mut DisposeOrphanResponse,
    entry: &CleanupReceiptEntry,
    dry_run: bool,
) {
    let name = if entry.agent_name.is_empty() {
        entry.candidate_id.clone()
    } else {
        entry.agent_name.clone()
    };
    match &entry.status {
        CleanupReceiptStatus::Cleaned => {
            response.cleaned_agents.push(name);
            response.removed_worktree |= !dry_run
                && entry
                    .actions
                    .iter()
                    .any(|action| action == "remove_worktree");
            response.removed_agent_dir |= !dry_run
                && entry
                    .actions
                    .iter()
                    .any(|action| action == "remove_agent_directory");
        }
        CleanupReceiptStatus::WouldClean => {
            response.cleaned_agents.push(name);
        }
        _ => {
            response.skipped_agents.push(name);
            response.errors.push(
                entry
                    .reason
                    .clone()
                    .unwrap_or_else(|| "cleanup entry was not cleaned".to_string()),
            );
        }
    }
}

fn tl_preflight_acknowledged() -> bool {
    std::env::var("EXOMONAD_TL_PREFLIGHT_ACK")
        .map(|value| matches!(value.as_str(), "1" | "true" | "yes" | "ack"))
        .unwrap_or(false)
}

fn claude_spawn_flags(
    permission_mode: String,
    allowed_tools: Vec<String>,
    disallowed_tools: Vec<String>,
) -> ClaudeSpawnFlags {
    use crate::domain::PermissionMode;
    let mode = if permission_mode.is_empty() {
        None
    } else {
        Some(
            serde_json::from_value::<PermissionMode>(serde_json::Value::String(permission_mode))
                .unwrap_or_default(),
        )
    };
    ClaudeSpawnFlags {
        permission_mode: mode,
        allowed_tools,
        disallowed_tools,
    }
}

// The retired harness keeps its historical protobuf number so old payloads can
// fail closed with the actionable deprecation message.
const RETIRED_AGENT_TYPE_VALUE: i32 = 2;

fn convert_agent_type(t: AgentType) -> EffectResult<ServiceAgentType> {
    if t as i32 == RETIRED_AGENT_TYPE_VALUE {
        return Err(EffectError::invalid_input(
            crate::services::agent_control::AGENT_TYPE_DEPRECATION_MESSAGE,
        ));
    }
    match t {
        AgentType::Claude => Ok(ServiceAgentType::Claude),
        AgentType::Shoal => Ok(ServiceAgentType::Shoal),
        AgentType::Opencode => Ok(ServiceAgentType::OpenCode),
        AgentType::Codex => Ok(ServiceAgentType::Codex),
        AgentType::Unspecified => Err(EffectError::invalid_input(
            "agent_type is required (must be 'claude', 'shoal', 'opencode', or 'codex', got UNSPECIFIED)",
        )),
        _ => Err(EffectError::invalid_input(
            crate::services::agent_control::AGENT_TYPE_DEPRECATION_MESSAGE,
        )),
    }
}

fn convert_agent_type_or_default(
    t: AgentType,
    default_type: ServiceAgentType,
) -> EffectResult<ServiceAgentType> {
    if t as i32 == RETIRED_AGENT_TYPE_VALUE {
        return Err(EffectError::invalid_input(
            crate::services::agent_control::AGENT_TYPE_DEPRECATION_MESSAGE,
        ));
    }
    match t {
        AgentType::Unspecified => Ok(default_type),
        _ => convert_agent_type(t),
    }
}

fn proto_agent_type_label(t: AgentType) -> &'static str {
    if t as i32 == RETIRED_AGENT_TYPE_VALUE {
        return "retired";
    }
    match t {
        AgentType::Claude => "claude",
        AgentType::Shoal => "shoal",
        AgentType::Opencode => "opencode",
        AgentType::Codex => "codex",
        AgentType::Unspecified => "unspecified",
        _ => "retired",
    }
}

const HARNESS_SWITCH_APPROVAL_ENV: &str = "EXOMONAD_ALLOW_HARNESS_SWITCH";

fn harness_switch_approval_enabled() -> bool {
    std::env::var(HARNESS_SWITCH_APPROVAL_ENV)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false)
}

fn harness_switch_decision(
    configured: ServiceAgentType,
    requested: AgentType,
    effective: ServiceAgentType,
    approved: bool,
) -> Result<Option<&'static str>, String> {
    if requested == AgentType::Unspecified || effective == configured {
        return Ok(None);
    }
    if approved {
        return Ok(Some(HARNESS_SWITCH_APPROVAL_ENV));
    }
    Err(format!(
        "[STUCK: harness-switch] configured worker harness '{}' cannot be replaced by '{}' for this {}. Retry with the configured harness or obtain explicit human approval via {}=1; no automatic cross-harness fallback is allowed.",
        configured.suffix(),
        effective.suffix(),
        "coding assignment",
        HARNESS_SWITCH_APPROVAL_ENV,
    ))
}

fn harness_switch_stuck_capture(
    operation: &str,
    configured: ServiceAgentType,
    requested: ServiceAgentType,
    model: Option<&str>,
    effort: Option<&str>,
) -> MemoryCapture {
    MemoryCapture {
        issue_id: None,
        kind: MemoryKind::Blocker,
        importance: 90,
        summary: format!(
            "[STUCK: harness-switch] {operation} kept configured {} instead of switching to {}",
            configured.suffix(),
            requested.suffix()
        ),
        detail: None,
        metadata: Some(serde_json::json!({
            "operation": operation,
            "configured_harness": configured.suffix(),
            "requested_harness": requested.suffix(),
            "guidance_required": true,
            "model": model,
            "effort": effort,
            "policy": "configured_worker_harness",
        })),
    }
}

fn parse_issue_number(issue: &str) -> EffectResult<IssueNumber> {
    let n: u64 = issue
        .parse()
        .map_err(|_| EffectError::invalid_input(format!("Invalid issue number: {}", issue)))?;
    IssueNumber::try_from(n).map_err(|e| EffectError::invalid_input(e.to_string()))
}

fn parse_owner(owner: &str) -> EffectResult<GithubOwner> {
    GithubOwner::try_from(owner.to_string()).map_err(|e| EffectError::invalid_input(e.to_string()))
}

fn parse_repo(repo: &str) -> EffectResult<GithubRepo> {
    GithubRepo::try_from(repo.to_string()).map_err(|e| EffectError::invalid_input(e.to_string()))
}

fn watcher_pr_state_error(pr_number: u64, error: impl Into<String>) -> WatcherPrStateResponse {
    let error = error.into();
    WatcherPrStateResponse {
        success: false,
        error: error.clone(),
        pr_number,
        found: false,
        review_state: "unknown".to_string(),
        ci_status: CIStatus::Unknown.as_str().to_string(),
        head_sha: String::new(),
        head_branch: String::new(),
        base_branch: String::new(),
        base_sha: String::new(),
        patch_digest: String::new(),
        merge_tree_sha: String::new(),
        pr_head_tree_sha: String::new(),
        merge_commit_sha: String::new(),
        merge_commit_tree_sha: String::new(),
        pr_state: String::new(),
        merged: false,
        review_count: 0,
        head_reachable: false,
        evidence_error: error,
        publication_ownership_verified: false,
        publication_ownership_error: String::new(),
        publication: None,
        review_id: 0,
        review_verdict: String::new(),
        review_head_sha: String::new(),
        review_submitted_at: String::new(),
        reviewer_agent_id: String::new(),
        reviewer_identity_error: String::new(),
        review_body: String::new(),
    }
}

fn repository_identity_error(error: impl Into<String>) -> RepositoryIdentityResponse {
    RepositoryIdentityResponse {
        success: false,
        error: error.into(),
        remote_url: String::new(),
    }
}

fn published_head_evidence(publication: Option<&PublishedHead>) -> Option<PublishedHeadEvidence> {
    publication.map(|head| PublishedHeadEvidence {
        invocation_id: head.invocation_id.clone().unwrap_or_default(),
        slice_id: head.slice_id.clone().unwrap_or_default(),
        author_agent: head.author_agent.clone().unwrap_or_default(),
        succession_invocation_ids: head
            .invocation_succession
            .iter()
            .map(|succession| succession.to_invocation_id.clone())
            .collect(),
    })
}

fn review_state_from_forgejo_reviews(
    reviews: &[ForgejoPullRequestReview],
    head_sha: &str,
) -> (String, u32) {
    let review_count = reviews
        .iter()
        .filter(|review| review_matches_exact_head(review, head_sha))
        .count() as u32;
    let state = latest_exact_forgejo_review(reviews, head_sha)
        .and_then(|review| normalized_review_verdict(&review.state))
        .unwrap_or("pending_review");
    (state.to_string(), review_count)
}

fn review_matches_exact_head(review: &ForgejoPullRequestReview, head_sha: &str) -> bool {
    !head_sha.is_empty()
        && !review.dismissed
        && !review.stale
        && review.commit_id.as_deref() == Some(head_sha)
        && normalized_review_verdict(&review.state).is_some()
}

fn latest_exact_forgejo_review<'a>(
    reviews: &'a [ForgejoPullRequestReview],
    head_sha: &str,
) -> Option<&'a ForgejoPullRequestReview> {
    reviews
        .iter()
        .rev()
        .find(|review| review_matches_exact_head(review, head_sha))
}

fn normalized_review_verdict(state: &str) -> Option<&'static str> {
    normalize_review_verdict(state).map(|verdict| verdict.as_str())
}

pub(crate) fn review_author_matches_reviewer_login(
    review_login: Option<&str>,
    reviewer_login: Option<&str>,
) -> bool {
    let Some(review_login) = review_login
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let Some(reviewer_login) = reviewer_login
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    review_login.eq_ignore_ascii_case(reviewer_login)
}

async fn resolve_durable_review_author<C: HasAgentResolver>(
    ctx: &C,
    pr_number: u64,
    head_sha: &str,
    login: Option<&str>,
    reviewer_login: Option<&str>,
    owner_agent: Option<&str>,
) -> Option<String> {
    if !review_author_matches_reviewer_login(login, reviewer_login) {
        return None;
    }
    let resolved = ctx
        .agent_resolver()
        .resolve_reviewer_invocation(pr_number, head_sha)
        .await?;
    if owner_agent == Some(resolved.as_str()) {
        None
    } else {
        Some(resolved)
    }
}

#[async_trait]
impl<
        C: HasTeamRegistry
            + HasAgentResolver
            + HasGitHubClient
            + HasProjectDir
            + HasGitWorktreeService
            + HasInboxStore
            + HasSessionMemory
            + HasSupervisorRegistry
            + HasClaudeSessionRegistry
            + HasEventLog
            + HasForgejoClient
            + HasForgejoReviewerClient
            + HasCleanupService
            + HasWatcherRuntimeState
            + 'static,
    > AgentEffects for AgentHandler<C>
{
    async fn spawn(
        &self,
        req: SpawnRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnResponse> {
        self.ensure_tl_spawn_preflight(ctx).await?;
        let issue_number = parse_issue_number(&req.issue)?;
        let requested_agent_type = req.agent_type();
        let effective_agent_type = convert_agent_type(requested_agent_type)?;
        self.enforce_harness_switch_policy(
            ctx,
            "spawn",
            self.service
                .configured_harness_for_role("tl", effective_agent_type),
            requested_agent_type,
            effective_agent_type,
            self.service
                .effective_model_for(effective_agent_type, "tl", None),
            self.service.effective_effort_for("tl", None),
        )?;
        let options = SpawnOptions {
            owner: parse_owner(&req.owner)?,
            repo: parse_repo(&req.repo)?,
            agent_type: effective_agent_type,
            subrepo: non_empty(req.subrepo).map(PathBuf::from),
            base_branch: non_empty(req.base_branch).map(|s| {
                BirthBranch::try_from_str(s.as_str()).expect("validated string input is non-empty")
            }),
        };

        let result = self
            .service
            .spawn_agent(issue_number, &options, &ctx.birth_branch)
            .await
            .effect_err_preserve("agent")?;

        Ok(SpawnResponse {
            agent: Some(spawn_result_to_proto(&req.issue, &result)),
        })
    }

    async fn spawn_batch(
        &self,
        req: SpawnBatchRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnBatchResponse> {
        self.ensure_tl_spawn_preflight(ctx).await?;
        let requested_agent_type = req.agent_type();
        let agent_type = convert_agent_type(requested_agent_type)?;
        self.enforce_harness_switch_policy(
            ctx,
            "spawn_batch",
            self.service.configured_harness_for_role("tl", agent_type),
            requested_agent_type,
            agent_type,
            self.service.effective_model_for(agent_type, "tl", None),
            self.service.effective_effort_for("tl", None),
        )?;
        let mut agents = Vec::new();
        let mut errors = Vec::new();

        for issue in &req.issues {
            let issue_number = match parse_issue_number(issue) {
                Ok(n) => n,
                Err(e) => {
                    errors.push(format!("Issue {}: {}", issue, e));
                    continue;
                }
            };
            let options = SpawnOptions {
                owner: parse_owner(&req.owner)?,
                repo: parse_repo(&req.repo)?,
                agent_type,
                subrepo: non_empty(req.subrepo.clone()).map(PathBuf::from),
                base_branch: None,
            };

            match self
                .service
                .spawn_agent(issue_number, &options, &ctx.birth_branch)
                .await
            {
                Ok(result) => agents.push(spawn_result_to_proto(issue, &result)),
                Err(e) => errors.push(format!("Issue {}: {}", issue, e)),
            }
        }

        Ok(SpawnBatchResponse { agents, errors })
    }

    async fn spawn_worker(
        &self,
        req: SpawnWorkerRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnWorkerResponse> {
        let requested_agent_type = req.agent_type();
        let requested_model = non_empty(req.model.clone());
        let role_route = self
            .accepted_role_route(
                req.role_route.as_ref(),
                RoleRouteValidation {
                    expected_scope: &req.name,
                    allowed_roles: &["worker"],
                    requested_type: requested_agent_type,
                    requested_model: requested_model.as_deref(),
                    requested_role: None,
                    host_intent_id: Some(req.intent_id.as_str()),
                    caller: &ctx.agent_name,
                    dispatch_supersession: None,
                },
            )
            .await?;
        self.ensure_tl_spawn_preflight_for_child(ctx, &req.name, &req.intent_id)
            .await?;
        let default_type = self.service.default_spawn_agent_type();
        let effective_agent_type = match role_route.as_ref() {
            Some(route) => route.agent_type,
            None => convert_agent_type_or_default(requested_agent_type, default_type)?,
        };
        let (model, effort) = match role_route.as_ref() {
            Some(route) => (route.model.clone(), route.effort.clone()),
            None => (
                self.service.effective_model_for(
                    effective_agent_type,
                    "worker",
                    requested_model.as_deref(),
                ),
                self.service.effective_effort_for("worker", None),
            ),
        };
        self.enforce_harness_switch_policy(
            ctx,
            "spawn_worker",
            self.service
                .configured_harness_for_role("worker", effective_agent_type),
            requested_agent_type,
            effective_agent_type,
            model.clone(),
            effort.clone(),
        )?;
        info!(
            requested_agent_type = proto_agent_type_label(requested_agent_type),
            default_agent_type = default_type.suffix(),
            effective_agent_type = effective_agent_type.suffix(),
            name = %req.name,
            "Resolved spawn_worker agent type"
        );
        let options = SpawnWorkerOptions {
            name: AgentName::try_from_str(req.name.as_str())
                .expect("validated string input is non-empty"),
            prompt: req.prompt.clone(),
            agent_type: effective_agent_type,
            model: model.clone(),
            effort: effort.clone(),
            role_route: role_route.clone(),
            claude_flags: claude_spawn_flags(
                req.permission_mode.clone(),
                req.allowed_tools.clone(),
                req.disallowed_tools.clone(),
            ),
        };

        let result = match self
            .service
            .spawn_worker_with_intent(&options, ctx, Some(req.intent_id.as_str()))
            .await
            .effect_err_preserve("agent")
        {
            Ok(result) => result,
            Err(error) => {
                append_spawn_failed(
                    &self.ctx,
                    ctx.agent_name.as_ref(),
                    &req.name,
                    &req.intent_id,
                    &error,
                );
                return Err(error);
            }
        };
        let agent_info = worker_result_to_proto(&req.name, &result);
        let provenance = self.ctx.agent_resolver().get(&result.agent_name).await;
        let model = provenance
            .as_ref()
            .and_then(|record| record.model.clone())
            .or(model);
        let effort = provenance
            .as_ref()
            .and_then(|record| record.effort.clone())
            .or(effort);
        let topology = provenance
            .as_ref()
            .map(|record| format!("{:?}", record.topology).to_lowercase())
            .unwrap_or_else(|| "unknown".to_string());

        tracing::info!(
            otel.name = "agent.spawned",
            child_agent = %agent_info.id,
            agent_type = %AgentType::try_from(agent_info.agent_type).map(|t| format!("{:?}", t)).unwrap_or_else(|_| "unknown".to_string()),
            branch = %agent_info.branch_name,
            spawn_type = "worker",
            model = ?model,
            effort = ?effort,
            topology = %topology,
            "[event] agent.spawned"
        );
        if let Some(log) = self.ctx.event_log() {
            let mut payload = serde_json::json!({
                "child_agent": agent_info.id,
                "agent_type": format!("{:?}", options.agent_type).to_lowercase(),
                "spawn_type": "worker",
                "branch": agent_info.branch_name,
                "model": model,
                "effort": effort,
                "topology": topology,
            });
            if !req.intent_id.trim().is_empty() {
                payload["intent_id"] = serde_json::json!(req.intent_id);
            }
            if let Some(invocation_id) =
                spawned_invocation_id(self.ctx.project_dir(), result.agent_name.as_str()).await
            {
                payload["invocation_id"] = serde_json::json!(invocation_id);
            }
            let _ = log.append("agent.spawned", ctx.agent_name.as_ref(), &payload);
        }

        if options.agent_type == ServiceAgentType::Claude {
            // Claude Code workers can participate in Claude Teams inboxes.
            let identity = crate::services::agent_control::AgentIdentity::new(
                crate::services::agent_control::slugify(&req.name),
                options.agent_type,
            );
            self.register_claude_team_child(
                &identity.internal_name(),
                options.agent_type.suffix(),
                &req.name,
                ctx,
            )
            .await;
        } else {
            self.register_child_supervisor(agent_info.id.as_str(), ctx)
                .await;
        }

        capture_memory(
            ctx,
            self.ctx.as_ref(),
            spawned_child_capture(
                &agent_info.id,
                options.agent_type.suffix(),
                "",
                "worker",
                model.as_deref(),
                effort.as_deref(),
                &topology,
            ),
        );

        let invocation = read_invocation(
            &self
                .ctx
                .project_dir()
                .join(".exo/agents")
                .join(result.agent_name.as_str()),
        )
        .await
        .effect_err("agent")?;
        let invocation = invocation.ok_or_else(|| {
            EffectError::invalid_input("spawn_worker completed without a durable invocation")
        })?;
        validate_invocation_role_route(&invocation, role_route.as_ref(), "spawn_worker")?;
        let invocation_dir = self
            .ctx
            .project_dir()
            .join(".exo/agents")
            .join(result.agent_name.as_str());
        let ready = self.service.routing_liveness(&invocation_dir).await == Some(true);
        let invocation_handoff = invocation_handoff_to_proto(
            &invocation,
            invocation.branch.as_deref().unwrap_or_default(),
            true,
            ready,
            if ready { "started" } else { "exited_early" },
        );
        let persisted_route = invocation.role_route.as_ref();
        Ok(SpawnWorkerResponse {
            agent: Some(agent_info),
            role_route: persisted_route.map(role_route_provenance_to_proto),
            invocation: Some(invocation_handoff),
        })
    }

    async fn spawn_subtree(
        &self,
        req: SpawnSubtreeRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnSubtreeResponse> {
        self.ensure_tl_spawn_preflight(ctx).await?;
        // Only look up session for --fork-session when explicitly requested.
        // Default (fork_session=false) starts the child fresh — avoids stale/compacted
        // session IDs causing "No conversation found" errors.
        let parent_session_id = if req.fork_session {
            let key = if ctx.agent_name.as_str().is_empty() {
                crate::domain::AgentName::try_from_str("root")
                    .expect("literal validated string is non-empty")
            } else {
                ctx.agent_name.clone()
            };
            let claude_uuid = self.ctx.claude_session_registry().get(key.as_str()).await;
            info!(
                key = %key,
                claude_uuid = ?claude_uuid,
                "Looked up Claude session UUID for spawn_subtree (fork_session=true)"
            );
            if claude_uuid.is_none() {
                warn!(
                    key = %key,
                    "No Claude session UUID registered — child will start without --fork-session context. Ensure SessionStart hook is configured."
                );
            }
            claude_uuid.map(|s| {
                ClaudeSessionUuid::try_from_str(s.as_str())
                    .expect("validated string input is non-empty")
            })
        } else {
            info!("fork_session=false, child starts fresh");
            None
        };

        let default_type = self.service.default_spawn_agent_type();
        let requested_agent_type = req.agent_type();
        let effective_agent_type =
            convert_agent_type_or_default(requested_agent_type, default_type)?;
        let role_name = if req.role.trim().is_empty() {
            "tl"
        } else {
            req.role.as_str()
        };
        let model = self
            .service
            .effective_model_for(effective_agent_type, role_name, None);
        let effort = self.service.effective_effort_for(role_name, None);
        self.enforce_harness_switch_policy(
            ctx,
            "spawn_subtree",
            self.service
                .configured_harness_for_role(role_name, effective_agent_type),
            requested_agent_type,
            effective_agent_type,
            model.clone(),
            effort.clone(),
        )?;
        info!(
            requested_agent_type = proto_agent_type_label(requested_agent_type),
            default_agent_type = default_type.suffix(),
            effective_agent_type = effective_agent_type.suffix(),
            branch_name = %req.branch_name,
            "Resolved spawn_subtree agent type"
        );
        let options = SpawnSubtreeOptions {
            task: req.task.clone(),
            branch_name: req.branch_name.clone(),
            parent_session_id,
            role: non_empty(req.role.clone()).map(crate::domain::Role::new),
            agent_type: effective_agent_type,
            claude_flags: claude_spawn_flags(
                req.permission_mode.clone(),
                req.allowed_tools.clone(),
                req.disallowed_tools.clone(),
            ),
            working_dir: non_empty(req.working_dir).map(PathBuf::from),
            permissions: req.permissions.map(|p| AgentPermissions {
                allow: p.allow,
                deny: p.deny,
                default_mode: None,
            }),
            standalone_repo: req.standalone_repo,
            allowed_dirs: req.allowed_dirs,
            model: None,
            effort: None,
            invocation_pr_number: None,
            invocation_head_sha: None,
        };

        let result = self
            .service
            .spawn_subtree(&options, &ctx.birth_branch)
            .await
            .effect_err_preserve("agent")?;

        let agent_info = subtree_result_to_proto(&req.branch_name, &result)?;
        let provenance = self.ctx.agent_resolver().get(&result.agent_name).await;
        let model = provenance
            .as_ref()
            .and_then(|record| record.model.clone())
            .or(model);
        let effort = provenance
            .as_ref()
            .and_then(|record| record.effort.clone())
            .or(effort);
        let topology = provenance
            .as_ref()
            .map(|record| format!("{:?}", record.topology).to_lowercase())
            .unwrap_or_else(|| "unknown".to_string());

        tracing::info!(
            otel.name = "agent.spawned",
            child_agent = %agent_info.id,
            agent_type = %AgentType::try_from(agent_info.agent_type).map(|t| format!("{:?}", t)).unwrap_or_else(|_| "unknown".to_string()),
            branch = %agent_info.branch_name,
            spawn_type = "subtree",
            model = ?model,
            effort = ?effort,
            topology = %topology,
            "[event] agent.spawned"
        );
        if let Some(log) = self.ctx.event_log() {
            let mut payload = serde_json::json!({
                "child_agent": agent_info.id, "agent_type": format!("{:?}", options.agent_type), "spawn_type": "subtree",
                "branch": agent_info.branch_name,
                "model": model,
                "effort": effort,
                "topology": topology,
            });
            if let Some(invocation_id) =
                spawned_invocation_id(self.ctx.project_dir(), result.agent_name.as_str()).await
            {
                payload["invocation_id"] = serde_json::json!(invocation_id);
            }
            let _ = log.append("agent.spawned", ctx.agent_name.as_ref(), &payload);
        }

        capture_memory(
            ctx,
            self.ctx.as_ref(),
            spawned_child_capture(
                &agent_info.id,
                options.agent_type.suffix(),
                &agent_info.branch_name,
                "subtree",
                model.as_deref(),
                effort.as_deref(),
                &topology,
            ),
        );

        if options.agent_type == ServiceAgentType::Claude {
            let child_identity = crate::services::agent_control::AgentIdentity::new(
                crate::services::agent_control::slugify(&req.branch_name),
                options.agent_type,
            );
            let member_type_suffix = options.agent_type.suffix();
            self.register_claude_team_child(
                &child_identity.internal_name(),
                &format!("{}-subtree", member_type_suffix),
                &req.branch_name,
                ctx,
            )
            .await;

            // Propagate parent's team to sub-TL's identity keys so the sub-TL can
            // register its own Claude Code workers as synthetic members.
            self.propagate_team_to_child(&req.branch_name, options.agent_type, ctx)
                .await;
        } else {
            self.register_child_supervisor(agent_info.id.as_str(), ctx)
                .await;
        }

        Ok(SpawnSubtreeResponse {
            agent: Some(agent_info),
        })
    }

    async fn spawn_reviewer(
        &self,
        req: SpawnReviewerRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnReviewerResponse> {
        if req.pr_number == 0 {
            return Err(EffectError::invalid_input("pr_number is required"));
        }

        let pr = self.resolve_open_forgejo_pr_entry(req.pr_number).await?;
        let requested_head_sha = req.head_sha.trim();
        if requested_head_sha.is_empty() {
            return Err(EffectError::invalid_input("head_sha is required"));
        }
        if req.acceptance_criteria.is_empty()
            || req
                .acceptance_criteria
                .iter()
                .any(|criterion| criterion.trim().is_empty())
        {
            return Err(EffectError::invalid_input(
                "acceptance_criteria must contain only non-empty items",
            ));
        }
        let live_head_sha = pr
            .last_head_sha
            .as_deref()
            .filter(|sha| !sha.trim().is_empty());
        if live_head_sha != Some(requested_head_sha) {
            return Err(EffectError::invalid_input(format!(
                "reviewer head SHA mismatch: requested {requested_head_sha}, live PR head is {}",
                live_head_sha.unwrap_or("unavailable"),
            )));
        }
        let active_reviewer = live_reviewer_for_pr(&self.service, req.pr_number).await;
        if !req.force {
            if let Some(reviewer_name) = active_reviewer.as_ref() {
                return Ok(SpawnReviewerResponse {
                    agent: None,
                    reviewer_name: reviewer_name.clone(),
                    already_active: true,
                });
            }
        }

        clear_reviewer_review_artifacts(self.ctx.project_dir(), req.pr_number)
            .await
            .effect_err("agent")?;
        if req.force {
            cleanup_force_reviewer_resources(&self.service, req.pr_number).await;
        }

        let reviewer_branch = if req.force {
            format!("review-pr-{}-{}", pr.number, Utc::now().timestamp_millis())
        } else {
            format!("review-pr-{}", pr.number)
        };
        let result = self
            .service
            .spawn_reviewer_for_recovery_with_criteria_named(
                &pr,
                &ctx.birth_branch,
                &reviewer_branch,
                &req.acceptance_criteria,
            )
            .await
            .effect_err_preserve("agent")?;
        let agent_info = subtree_result_to_proto(&reviewer_branch, &result)?;
        let reviewer_name = result.agent_name.to_string();

        if result.agent_type == ServiceAgentType::Claude {
            self.register_claude_team_child(
                &result.agent_name,
                &format!("{}-reviewer", result.agent_type.suffix()),
                &reviewer_branch,
                ctx,
            )
            .await;
        } else {
            self.register_child_supervisor(agent_info.id.as_str(), ctx)
                .await;
        }

        Ok(SpawnReviewerResponse {
            agent: Some(agent_info),
            reviewer_name,
            already_active: false,
        })
    }

    async fn cleanup_reviewer_leaf(
        &self,
        req: CleanupReviewerLeafRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CleanupReviewerLeafResponse> {
        if req.pr_number == 0 {
            return Err(EffectError::invalid_input("pr_number is required"));
        }

        let cleaned_reviewers =
            cleanup_force_reviewer_resources(&self.service, req.pr_number).await;
        Ok(cleanup_reviewer_leaf_response(
            req.pr_number,
            cleaned_reviewers,
            clear_reviewer_review_artifacts(self.ctx.project_dir(), req.pr_number).await,
        ))
    }

    async fn restart_review(
        &self,
        req: RestartReviewRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<RestartReviewResponse> {
        if req.pr_number == 0 {
            return Err(EffectError::invalid_input("pr_number is required"));
        }

        let pr = self.resolve_open_forgejo_pr_entry(req.pr_number).await?;
        tracing::info!(
            pr_number = req.pr_number,
            head_branch = %pr.head_branch,
            head_sha = ?pr.last_head_sha,
            "Resetting same-PR review cycle"
        );

        let cleaned_reviewers =
            cleanup_force_reviewer_resources(&self.service, req.pr_number).await;
        let runtime_state_found = self
            .ctx
            .watcher_runtime_state()
            .reset_review_cycle(req.pr_number)
            .await;

        match reset_reviewer_restart_artifacts(self.ctx.project_dir(), req.pr_number).await {
            Ok(reset) => Ok(RestartReviewResponse {
                success: true,
                error: String::new(),
                pr_number: req.pr_number,
                cleaned_reviewers,
                runtime_state_found,
                watcher_state_found: reset.watcher_state_found,
                legacy_review_file_removed: reset.legacy_review_file_removed,
            }),
            Err(error) => Ok(RestartReviewResponse {
                success: false,
                error: error.to_string(),
                pr_number: req.pr_number,
                cleaned_reviewers,
                runtime_state_found,
                watcher_state_found: false,
                legacy_review_file_removed: false,
            }),
        }
    }

    async fn replace_closed_pr(
        &self,
        req: ReplaceClosedPrRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<ReplaceClosedPrResponse> {
        let issue_id = req.chainlink_issue_id;
        let old_pr_number = req.closed_pr_number;
        let old_leaf_name = req.old_leaf_name.trim().to_string();
        let new_leaf_name = req.new_leaf_name.trim().to_string();
        let replacement_task = req.replacement_task.trim().to_string();

        if issue_id == 0 {
            return Ok(replace_closed_pr_error("chainlink_issue_id is required"));
        }
        if old_pr_number == 0 {
            return Ok(replace_closed_pr_error("closed_pr_number is required"));
        }
        if old_leaf_name.is_empty() {
            return Ok(replace_closed_pr_error("old_leaf_name is required"));
        }
        if new_leaf_name.is_empty() {
            return Ok(replace_closed_pr_error("new_leaf_name is required"));
        }
        if replacement_task.is_empty() {
            return Ok(replace_closed_pr_error("replacement_task is required"));
        }
        if !req.human_approved {
            return Ok(replace_closed_pr_error(
                "human_approved must be true before retiring the old PR and leaf",
            ));
        }

        let new_slug = slugify(&new_leaf_name);
        if new_slug != new_leaf_name {
            return Ok(replace_closed_pr_error(
                "new_leaf_name must be a fresh bare slug without a runtime suffix",
            ));
        }
        let old_identity = AgentIdentity::from_internal_name(&old_leaf_name);
        if new_slug == old_identity.slug() {
            return Ok(replace_closed_pr_error(
                "new_leaf_name must differ from the old leaf identity",
            ));
        }

        if let Err(error) = ensure_chainlink_issue_open(self.ctx.project_dir(), issue_id).await {
            return Ok(replace_closed_pr_error(&error));
        }

        let pr = match self.resolve_forgejo_pr(old_pr_number).await {
            Ok(pr) => pr,
            Err(error) => return Ok(replace_closed_pr_error(&error.to_string())),
        };
        if let Err(error) = ensure_replaceable_unmerged_pr(&pr, old_pr_number) {
            return Ok(replace_closed_pr_error(&error.to_string()));
        }

        let metadata = parse_pr_body_metadata(&pr.body);
        if let Some(metadata_issue_id) = metadata.chainlink_issue_id {
            if metadata_issue_id != issue_id {
                return Ok(replace_closed_pr_error(&format!(
                    "PR #{old_pr_number} belongs to Chainlink issue #{metadata_issue_id}, not #{issue_id}"
                )));
            }
        }
        if let Some(author_agent) = metadata.author_agent.as_deref() {
            if !leaf_identity_matches(author_agent, &old_leaf_name) {
                return Ok(replace_closed_pr_error(&format!(
                    "PR #{old_pr_number} author '{author_agent}' does not match old_leaf_name '{old_leaf_name}'"
                )));
            }
        }

        let source_head_sha = match pr.head_sha.clone().filter(|sha| !sha.trim().is_empty()) {
            Some(sha) => sha,
            None => {
                return Ok(replace_closed_pr_error(&format!(
                    "PR #{old_pr_number} has no exact head SHA; refusing replacement"
                )));
            }
        };
        let old_head_branch = pr.head_ref.to_string();
        let original_base_branch = pr.base_ref.to_string();
        if let Err(error) = ensure_git_revision_reachable(
            self.ctx.project_dir(),
            &old_head_branch,
            &source_head_sha,
        )
        .await
        {
            return Ok(replace_closed_pr_error(&error));
        }

        let agent_type = convert_agent_type_or_default(
            req.agent_type(),
            self.service.default_spawn_agent_type(),
        )?;
        let new_identity = AgentIdentity::new(new_slug.clone(), agent_type);
        let new_internal_name = new_identity.internal_name().to_string();
        let new_branch = match BirthBranch::try_from_str(&original_base_branch) {
            Ok(base) => base.child(&new_internal_name).to_string(),
            Err(error) => return Ok(replace_closed_pr_error(&error.to_string())),
        };
        let new_worktree_path = self.service.worktree_base.join(new_internal_name.as_str());
        let record_path = replacement_record_path(self.ctx.project_dir(), old_pr_number);

        if let Some(record) = read_replacement_record(&record_path).await? {
            if !record.matches_request(
                issue_id,
                old_pr_number,
                &old_leaf_name,
                &new_slug,
                &source_head_sha,
                &original_base_branch,
            ) {
                return Ok(replace_closed_pr_error(&format!(
                    "replacement record for PR #{old_pr_number} does not match this request"
                )));
            }
            if record.spawn_status == "spawned" {
                return Ok(record.to_response(true));
            }
        } else if let Some(conflict) = self
            .replacement_identity_conflict(&new_slug, &new_branch, &new_worktree_path)
            .await?
        {
            return Ok(replace_closed_pr_error(&conflict));
        }

        let mut record = ReplacementRecord::new(
            issue_id,
            old_pr_number,
            &pr.state,
            pr.merged,
            &old_head_branch,
            &source_head_sha,
            &original_base_branch,
            &old_leaf_name,
            &new_slug,
            &new_branch,
            &new_worktree_path,
        );
        write_replacement_record(&record_path, &record).await?;

        let cleaned_reviewers =
            cleanup_force_reviewer_resources(&self.service, old_pr_number).await;
        let mut retired_resources = cleaned_reviewers
            .iter()
            .map(|name| format!("reviewer:{name}"))
            .collect::<Vec<_>>();
        if let Err(error) =
            clear_reviewer_review_artifacts(self.ctx.project_dir(), old_pr_number).await
        {
            record.spawn_status = "cleanup_failed".to_string();
            record.error = error.to_string();
            record.retired_resources = retired_resources;
            write_replacement_record(&record_path, &record).await?;
            return Ok(record.to_response(false));
        }
        retired_resources.push(format!("watcher-state:pr-{old_pr_number}"));

        if let Err(error) = self.service.cleanup_agent(&old_leaf_name).await {
            record.spawn_status = "cleanup_failed".to_string();
            record.error = error.to_string();
            record.retired_resources = retired_resources;
            write_replacement_record(&record_path, &record).await?;
            return Ok(record.to_response(false));
        }
        if old_leaf_worktree_exists(&self.service.worktree_base, &old_identity) {
            record.spawn_status = "cleanup_failed".to_string();
            record.error = format!(
                "old leaf worktree for '{}' still exists after cleanup",
                old_leaf_name
            );
            record.retired_resources = retired_resources;
            write_replacement_record(&record_path, &record).await?;
            return Ok(record.to_response(false));
        }
        retired_resources.push(format!("author-worktree:{old_leaf_name}"));
        record.retired_resources = retired_resources;
        record.spawn_status = "cleanup_complete".to_string();
        write_replacement_record(&record_path, &record).await?;

        let operator_context = req.operator_context.trim();
        let old_pr_context = if pr.state.eq_ignore_ascii_case("open") {
            "open and unmerged; this tool does not close it. After verifying the replacement PR, explicitly reconcile or close the old PR"
        } else {
            "closed and unmerged; do not reopen or resume it"
        };
        let task = format!(
            "{replacement_task}\n\nReplacement PR context:\n- Chainlink issue: #{issue_id} (keep this issue open and continue it)\n- Old PR: #{old_pr_number} ({old_pr_context})\n- Source branch: {old_head_branch}\n- Source head SHA: {source_head_sha}\n- New PR base branch: {original_base_branch}\n- Fresh leaf identity: {new_leaf_name}\n\nStart from the exact source SHA, make the requested fixes, and file a NEW PR targeting the stated base branch. Do not create a new Chainlink issue.{}",
            if operator_context.is_empty() {
                String::new()
            } else {
                format!("\n- Operator context: {operator_context}")
            }
        );
        let options = SpawnLeafOptions {
            task,
            branch_name: new_slug.clone(),
            role: Some(crate::domain::Role::dev()),
            agent_type,
            claude_flags: ClaudeSpawnFlags::default(),
            standalone_repo: false,
            allowed_dirs: Vec::new(),
            start_point: Some(source_head_sha.clone()),
            base_branch: Some(original_base_branch.clone()),
            expected_agent_name: None,
            invocation_pr_number: None,
            recovery_lineage: None,
            model: None,
            effort: None,
            role_route: None,
        };
        info!(
            chainlink_issue_id = issue_id,
            old_pr_number,
            old_pr_state = %pr.state,
            source_head_sha = %source_head_sha,
            original_base_branch = %original_base_branch,
            new_branch = %new_branch,
            "Spawning approved PR replacement leaf"
        );
        let spawn_result = match self
            .service
            .spawn_leaf_subtree(&options, &ctx.birth_branch)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                warn!(
                    chainlink_issue_id = issue_id,
                    old_pr_number,
                    source_head_sha = %source_head_sha,
                    original_base_branch = %original_base_branch,
                    new_branch = %new_branch,
                    error = %error,
                    "Approved PR replacement leaf failed to spawn"
                );
                record.spawn_status = "spawn_failed".to_string();
                record.error = error.to_string();
                write_replacement_record(&record_path, &record).await?;
                return Ok(record.to_response(false));
            }
        };

        let agent_info = leaf_subtree_result_to_proto(&new_slug, &spawn_result)?;
        if spawn_result.agent_type == ServiceAgentType::Claude {
            self.register_claude_team_child(
                &spawn_result.agent_name,
                &format!("{}-leaf", spawn_result.agent_type.suffix()),
                &new_branch,
                ctx,
            )
            .await;
        } else {
            self.register_child_supervisor(agent_info.id.as_str(), ctx)
                .await;
        }

        record.spawn_status = "spawned".to_string();
        record.error.clear();
        record.worktree_path = spawn_result.worktree_path.to_string_lossy().to_string();
        info!(
            chainlink_issue_id = issue_id,
            old_pr_number,
            old_pr_state = %pr.state,
            source_head_sha = %source_head_sha,
            original_base_branch = %original_base_branch,
            new_branch = %new_branch,
            new_agent = %agent_info.id,
            "Approved PR replacement leaf spawned; new PR will be filed by the leaf"
        );
        write_replacement_record(&record_path, &record).await?;
        if let Some(log) = self.ctx.event_log() {
            let _ = log.append(
                "pr.replaced",
                ctx.agent_name.as_ref(),
                &serde_json::json!({
                    "chainlink_issue_id": issue_id,
                    "old_pr_number": old_pr_number,
                    "old_leaf_name": old_leaf_name,
                    "source_branch": old_head_branch,
                    "source_head_sha": source_head_sha,
                    "base_branch": original_base_branch,
                    "new_leaf_name": new_slug,
                    "new_branch": new_branch,
                    "worktree_path": record.worktree_path,
                    "new_agent": agent_info.id,
                }),
            );
        }
        Ok(record.to_response(false))
    }

    async fn resolve_live_pr_for_slice(
        &self,
        req: ResolveLivePrForSliceRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<ResolveLivePrForSliceResponse> {
        let slice_id = req.slice_id.trim();
        if slice_id.is_empty() {
            return Err(EffectError::invalid_input("slice_id is required"));
        }
        let heads = read_published_heads(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        let abandoned_attempts = if let Some(event_log) = self.ctx.event_log() {
            event_log
                .ledger()
                .read_events()
                .effect_err("agent")?
                .into_iter()
                .filter_map(|record| {
                    if record.event.event_type != "tl.slice_abandoned" {
                        return None;
                    }
                    let data = record.event.data.as_object()?;
                    if data.get("slice_id").and_then(|value| value.as_str()) != Some(slice_id) {
                        return None;
                    }
                    Some(AbandonedAttempt {
                        attempt: data
                            .get("attempt")
                            .and_then(|value| value.as_u64())
                            .unwrap_or(1),
                        pr_number: data
                            .get("pr_number")
                            .and_then(|value| value.as_u64())
                            .filter(|value| *value > 0),
                        head_sha: data
                            .get("head_sha")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        invocation_id: data
                            .get("invocation_id")
                            .and_then(|value| value.as_str())
                            .filter(|value| !value.is_empty())
                            .map(str::to_string),
                    })
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let Some(forgejo) = self.ctx.forgejo_client() else {
            return Ok(ResolveLivePrForSliceResponse {
                success: false,
                error: "Forgejo is not configured; cannot resolve a live PR".to_string(),
                slice_id: slice_id.to_string(),
                resolution: LivePrResolutionKind::Unspecified as i32,
                pr_number: 0,
                publication: None,
            });
        };
        let repo_info = crate::services::repo::get_repo_info(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        let mut live_pr_numbers = HashSet::new();
        for publication in publication_history_for_slice(&heads, slice_id) {
            if live_pr_numbers.contains(&publication.pr_number) {
                continue;
            }
            let pr = forgejo
                .get_pull_request(
                    &repo_info.owner,
                    &repo_info.repo,
                    PRNumber::new(publication.pr_number),
                )
                .await
                .effect_err("agent")?;
            if !pr.merged && pr.state.eq_ignore_ascii_case("open") {
                live_pr_numbers.insert(publication.pr_number);
            }
        }
        let resolution = resolve_live_pr_for_slice_with_abandonments(
            &heads,
            slice_id,
            &live_pr_numbers,
            &abandoned_attempts,
        );
        let (resolution_kind, pr_number) = match resolution {
            LivePrResolution::NeverPublished => (LivePrResolutionKind::NeverPublished, 0),
            LivePrResolution::AllAttemptsAbandoned => {
                (LivePrResolutionKind::AllAttemptsAbandoned, 0)
            }
            LivePrResolution::Live(pr_number) => (LivePrResolutionKind::Live, pr_number),
        };
        let publication = if pr_number > 0 {
            publication_history_for_slice(&heads, slice_id)
                .into_iter()
                .find(|head| head.pr_number == pr_number)
        } else {
            None
        };
        Ok(ResolveLivePrForSliceResponse {
            success: true,
            error: String::new(),
            slice_id: slice_id.to_string(),
            resolution: resolution_kind as i32,
            pr_number,
            publication: published_head_evidence(publication),
        })
    }

    async fn watcher_pr_state(
        &self,
        req: WatcherPrStateRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<WatcherPrStateResponse> {
        let pr_number = req.pr_number;
        if pr_number == 0 {
            return Err(EffectError::invalid_input("pr_number is required"));
        }

        let Some(forgejo) = self.ctx.forgejo_client() else {
            return Ok(watcher_pr_state_error(
                pr_number,
                "Forgejo is not configured; cannot query PR state",
            ));
        };
        let repo_info = match crate::services::repo::get_repo_info(self.ctx.project_dir()).await {
            Ok(repo_info) => repo_info,
            Err(error) => return Ok(watcher_pr_state_error(pr_number, error.to_string())),
        };

        let pr = match forgejo
            .get_pull_request(&repo_info.owner, &repo_info.repo, PRNumber::new(pr_number))
            .await
        {
            Ok(pr) => pr,
            Err(error) => return Ok(watcher_pr_state_error(pr_number, error.to_string())),
        };
        let head_sha = pr.head_sha.clone().unwrap_or_default();
        let project_dir = self.ctx.project_dir().to_string_lossy().into_owned();
        let (evidence, head_reachable, evidence_error) =
            match crate::services::merge_pr::observe_pr_evidence_for_pr(
                &project_dir,
                pr.base_ref.as_str(),
                &head_sha,
                pr_number,
                pr.merge_commit_sha.as_deref(),
            )
            .await
            {
                Ok(evidence) => (Some(evidence), true, String::new()),
                Err(error) if error.to_string().contains("pr_head_unreachable:") => {
                    (None, false, error.to_string())
                }
                Err(error) => return Ok(watcher_pr_state_error(pr_number, error.to_string())),
            };

        let reviews = match forgejo
            .list_pull_request_reviews(&repo_info.owner, &repo_info.repo, PRNumber::new(pr_number))
            .await
        {
            Ok(reviews) => reviews,
            Err(error) => return Ok(watcher_pr_state_error(pr_number, error.to_string())),
        };
        let (review_state, review_count) = review_state_from_forgejo_reviews(&reviews, &head_sha);
        let ci_status = if head_sha.is_empty() {
            CIStatus::Unknown
        } else {
            forgejo
                .commit_status_for_head(&repo_info.owner, &repo_info.repo, &head_sha)
                .await
                .unwrap_or(CIStatus::Unknown)
        };
        let verified_publication = crate::services::pr_registry::verified_current_publication(
            self.ctx.project_dir(),
            self.ctx.agent_resolver(),
            pr_number,
            pr.head_ref.as_str(),
            pr.base_ref.as_str(),
            &head_sha,
        )
        .await;
        let (publication_ownership_verified, publication_ownership_error, publication) =
            match verified_publication {
                Ok(verified) => (true, String::new(), Some(verified.publication)),
                Err(error) => (false, error.to_string(), None),
            };
        let (
            review_id,
            review_verdict,
            review_head_sha,
            review_submitted_at,
            review_body,
            reviewer_agent_id,
            reviewer_identity_error,
        ) = match latest_exact_forgejo_review(&reviews, &head_sha) {
            None => (
                0,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
            Some(review) => {
                let review_id = review.id.unwrap_or_default();
                let review_verdict = normalized_review_verdict(&review.state)
                    .unwrap_or_default()
                    .to_string();
                let review_body = review.body.clone();
                let reviewer_login = match self.ctx.forgejo_reviewer_client() {
                    Some(client) => client.authenticated_user_login().await.ok().flatten(),
                    None => None,
                };
                let resolved = resolve_durable_review_author(
                    self.ctx.as_ref(),
                    pr_number,
                    &head_sha,
                    review.author_login.as_deref(),
                    reviewer_login.as_deref(),
                    publication
                        .as_ref()
                        .and_then(|value| value.author_agent.as_deref()),
                )
                .await;
                let owner = publication
                    .as_ref()
                    .and_then(|value| value.author_agent.as_deref());
                match resolved {
                    Some(agent_id) if owner != Some(agent_id.as_str()) => (
                        review_id,
                        review_verdict,
                        head_sha.clone(),
                        review_body.clone(),
                        review.submitted_at.clone().unwrap_or_default(),
                        agent_id,
                        String::new(),
                    ),
                    Some(_) => (
                        review_id,
                        review_verdict,
                        head_sha.clone(),
                        review_body.clone(),
                        review.submitted_at.clone().unwrap_or_default(),
                        String::new(),
                        "Forgejo review author is the PR owner".to_string(),
                    ),
                    None => (
                        review_id,
                        review_verdict,
                        head_sha.clone(),
                        review_body,
                        review.submitted_at.clone().unwrap_or_default(),
                        String::new(),
                        "Forgejo review author did not resolve to a registered agent".to_string(),
                    ),
                }
            }
        };
        Ok(WatcherPrStateResponse {
            success: true,
            error: String::new(),
            pr_number,
            found: true,
            review_state,
            ci_status: ci_status.as_str().to_string(),
            head_sha,
            head_branch: pr.head_ref.to_string(),
            base_branch: pr.base_ref.to_string(),
            base_sha: evidence
                .as_ref()
                .map(|value| value.base_sha.clone())
                .unwrap_or_default(),
            patch_digest: evidence
                .as_ref()
                .map(|value| value.patch_digest.clone())
                .unwrap_or_default(),
            merge_tree_sha: evidence
                .as_ref()
                .map(|value| value.merge_tree_sha.clone())
                .unwrap_or_default(),
            pr_head_tree_sha: evidence
                .as_ref()
                .map(|value| value.pr_head_tree_sha.clone())
                .unwrap_or_default(),
            merge_commit_sha: evidence
                .as_ref()
                .and_then(|value| value.merge_commit_sha.clone())
                .unwrap_or_default(),
            merge_commit_tree_sha: evidence
                .as_ref()
                .and_then(|value| value.merge_commit_tree_sha.clone())
                .unwrap_or_default(),
            pr_state: pr.state,
            merged: pr.merged,
            review_count,
            head_reachable,
            evidence_error,
            publication_ownership_verified,
            publication_ownership_error,
            publication: published_head_evidence(publication.as_ref()),
            review_id,
            review_verdict,
            review_head_sha,
            review_submitted_at,
            reviewer_agent_id,
            reviewer_identity_error,
            review_body,
        })
    }

    async fn repository_identity(
        &self,
        _req: RepositoryIdentityRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<RepositoryIdentityResponse> {
        let dir = self.ctx.project_dir();
        tracing::info!(dir = ?dir, "Resolving repository identity");
        let remote_url = match crate::services::repo::get_repository_remote_url(dir).await {
            Ok(remote_url) => remote_url,
            Err(error) => {
                tracing::error!(%error, "Repository identity resolution failed");
                return Ok(repository_identity_error(error.to_string()));
            }
        };
        tracing::info!("Resolved canonical repository identity");
        Ok(RepositoryIdentityResponse {
            success: true,
            error: String::new(),
            remote_url,
        })
    }

    async fn prepare_scope_handoff(
        &self,
        req: PrepareScopeHandoffRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<PrepareScopeHandoffResponse> {
        super::scope_handoff::prepare_scope_handoff(
            self.ctx.project_dir(),
            &ctx.working_dir,
            ctx.agent_name.as_ref(),
            ctx.birth_branch.as_ref(),
            req,
        )
        .await
    }

    async fn spawn_leaf_subtree(
        &self,
        req: SpawnLeafSubtreeRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnLeafSubtreeResponse> {
        if req.blocked_issue_id != 0
            || !req.expected_invocation_id.trim().is_empty()
            || !req.expected_branch.trim().is_empty()
            || !req.expected_worktree_fingerprint.trim().is_empty()
        {
            return self.resume_blocked_leaf(&req, ctx).await;
        }
        if req.resume_pr_number != 0 || !req.expected_head_sha.trim().is_empty() {
            return self.resume_existing_pr(&req, ctx).await;
        }
        self.reject_orphan_pr_spawn(&req).await?;
        if req.branch_name.trim().is_empty() {
            return Err(EffectError::invalid_input(
                "branch_name is required for an ordinary spawn",
            ));
        }
        let requested_agent_type = req.agent_type();
        let requested_model = non_empty(req.model.clone());
        let requested_role = non_empty(req.role.clone());
        let role_route = self
            .accepted_role_route(
                req.role_route.as_ref(),
                RoleRouteValidation {
                    expected_scope: &req.branch_name,
                    allowed_roles: &["dev", "dev_leaf", "worker"],
                    requested_type: requested_agent_type,
                    requested_model: requested_model.as_deref(),
                    requested_role: requested_role.as_deref(),
                    host_intent_id: Some(req.intent_id.as_str()),
                    caller: &ctx.agent_name,
                    dispatch_supersession: None,
                },
            )
            .await?;
        self.ensure_tl_spawn_preflight_for_child(ctx, &req.branch_name, &req.intent_id)
            .await?;
        let default_type = self.service.default_spawn_agent_type();
        let effective_agent_type = match role_route.as_ref() {
            Some(route) => route.agent_type,
            None => convert_agent_type_or_default(requested_agent_type, default_type)?,
        };
        let (model, effort) = match role_route.as_ref() {
            Some(route) => (route.model.clone(), route.effort.clone()),
            None => (
                self.service.effective_model_for(
                    effective_agent_type,
                    "dev",
                    requested_model.as_deref(),
                ),
                self.service.effective_effort_for("dev", None),
            ),
        };
        let harness_role = role_route
            .as_ref()
            .map(|route| route.role.clone())
            .or_else(|| requested_role.clone())
            .unwrap_or_else(|| "dev".to_string());
        self.enforce_harness_switch_policy(
            ctx,
            "spawn_leaf_subtree",
            self.service
                .configured_harness_for_role(&harness_role, effective_agent_type),
            requested_agent_type,
            effective_agent_type,
            model.clone(),
            effort.clone(),
        )?;
        let effective_role = role_route
            .as_ref()
            .map(|route| route.role.clone())
            .or(requested_role);
        info!(
            requested_agent_type = proto_agent_type_label(requested_agent_type),
            default_agent_type = default_type.suffix(),
            effective_agent_type = effective_agent_type.suffix(),
            branch_name = %req.branch_name,
            "Resolved spawn_leaf_subtree agent type"
        );
        let options = SpawnLeafOptions {
            task: req.task.clone(),
            branch_name: req.branch_name.clone(),
            role: effective_role.map(crate::domain::Role::new),
            agent_type: effective_agent_type,
            model: model.clone(),
            effort: effort.clone(),
            role_route: role_route.clone(),
            claude_flags: claude_spawn_flags(
                req.permission_mode.clone(),
                req.allowed_tools.clone(),
                req.disallowed_tools.clone(),
            ),
            standalone_repo: req.standalone_repo,
            allowed_dirs: req.allowed_dirs,
            start_point: None,
            base_branch: None,
            expected_agent_name: None,
            invocation_pr_number: None,
            recovery_lineage: None,
        };

        let result = match self
            .service
            .spawn_leaf_subtree_with_intent_from_worktree(
                &options,
                &ctx.birth_branch,
                Some(req.intent_id.as_str()),
                &ctx.working_dir,
            )
            .await
            .effect_err_preserve("agent")
        {
            Ok(result) => result,
            Err(error) => {
                append_spawn_failed(
                    &self.ctx,
                    ctx.agent_name.as_ref(),
                    &req.branch_name,
                    &req.intent_id,
                    &error,
                );
                return Err(error);
            }
        };
        let agent_info = leaf_subtree_result_to_proto(&req.branch_name, &result)?;
        let provenance = self.ctx.agent_resolver().get(&result.agent_name).await;
        let model = provenance
            .as_ref()
            .and_then(|record| record.model.clone())
            .or(model);
        let effort = provenance
            .as_ref()
            .and_then(|record| record.effort.clone())
            .or(effort);
        let topology = provenance
            .as_ref()
            .map(|record| format!("{:?}", record.topology).to_lowercase())
            .unwrap_or_else(|| "unknown".to_string());

        tracing::info!(
            otel.name = "agent.spawned",
            child_agent = %agent_info.id,
            agent_type = %AgentType::try_from(agent_info.agent_type).map(|t| format!("{:?}", t)).unwrap_or_else(|_| "unknown".to_string()),
            branch = %agent_info.branch_name,
            spawn_type = "leaf_subtree",
            model = ?model,
            effort = ?effort,
            topology = %topology,
            "[event] agent.spawned"
        );
        if let Some(log) = self.ctx.event_log() {
            let mut payload = serde_json::json!({
                "child_agent": agent_info.id, "agent_type": format!("{:?}", options.agent_type), "spawn_type": "leaf_subtree",
                "branch": agent_info.branch_name,
                "model": model,
                "effort": effort,
                "topology": topology,
            });
            if !req.intent_id.trim().is_empty() {
                payload["intent_id"] = serde_json::json!(req.intent_id);
            }
            if let Some(invocation_id) =
                spawned_invocation_id(self.ctx.project_dir(), result.agent_name.as_str()).await
            {
                payload["invocation_id"] = serde_json::json!(invocation_id);
            }
            let _ = log.append("agent.spawned", ctx.agent_name.as_ref(), &payload);
        }

        if options.agent_type == ServiceAgentType::Claude {
            // Claude Code leaves can participate in Claude Teams inboxes.
            let leaf_identity = crate::services::agent_control::AgentIdentity::new(
                crate::services::agent_control::slugify(&req.branch_name),
                options.agent_type,
            );
            let member_type_suffix = options.agent_type.suffix();
            self.register_claude_team_child(
                &leaf_identity.internal_name(),
                &format!("{}-leaf", member_type_suffix),
                &req.branch_name,
                ctx,
            )
            .await;
        } else {
            self.register_child_supervisor(agent_info.id.as_str(), ctx)
                .await;
        }

        capture_memory(
            ctx,
            self.ctx.as_ref(),
            spawned_child_capture(
                &agent_info.id,
                options.agent_type.suffix(),
                &agent_info.branch_name,
                "leaf_subtree",
                model.as_deref(),
                effort.as_deref(),
                &topology,
            ),
        );

        let invocation_dir = self
            .ctx
            .project_dir()
            .join(".exo/agents")
            .join(result.agent_name.as_str());
        let invocation = read_invocation(&invocation_dir)
            .await
            .effect_err("agent")?
            .ok_or_else(|| {
                EffectError::invalid_input(
                    "spawn_leaf_subtree completed without a durable invocation",
                )
            })?;
        validate_invocation_role_route(&invocation, role_route.as_ref(), "spawn_leaf_subtree")?;
        let invocation_handoff =
            invocation_handoff_to_proto(&invocation, &result.branch_name, true, true, "started");

        Ok(SpawnLeafSubtreeResponse {
            agent: Some(agent_info),
            invocation: Some(invocation_handoff),
        })
    }

    async fn cleanup(
        &self,
        req: CleanupRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CleanupResponse> {
        match self.service.cleanup_agent(&req.issue).await {
            Ok(_) => Ok(CleanupResponse {
                success: true,
                error: String::new(),
            }),
            Err(e) => Ok(CleanupResponse {
                success: false,
                error: e.to_string(),
            }),
        }
    }

    async fn dispose_orphan(
        &self,
        req: DisposeOrphanRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<DisposeOrphanResponse> {
        let agent_slug = req.agent_slug.trim();
        if !req.sweep && agent_slug.is_empty() {
            return Err(EffectError::invalid_input("agent_slug is required"));
        }

        // Keep the wire-level flag for compatibility, but route every disposal
        // request through the verified service so callers cannot bypass safety checks.
        self.run_verified_cleanup(req).await
    }

    async fn cleanup_batch(
        &self,
        req: CleanupBatchRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CleanupBatchResponse> {
        let subrepo = non_empty(req.subrepo);
        let result = self
            .service
            .cleanup_agents(&req.issues, subrepo.as_deref())
            .await;

        let failed_ids: Vec<String> = result.failed.iter().map(|(id, _)| id.clone()).collect();
        let errors: Vec<String> = result.failed.iter().map(|(_, err)| err.clone()).collect();

        Ok(CleanupBatchResponse {
            cleaned: result.cleaned,
            failed: failed_ids,
            errors,
        })
    }

    async fn list(
        &self,
        req: ListRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<ListResponse> {
        let infos = self.service.list_agents().await.effect_err("agent")?;
        let filter_type = non_empty(req.filter_type).map(|value| value.to_ascii_lowercase());
        let mut agents = Vec::new();

        for info in infos
            .iter()
            .filter(|info| agent_matches_filter(info, filter_type.as_deref()))
        {
            let (is_alive, routing_snapshot) = resolve_agent_liveness(info).await;
            if req.filter_alive_only && !is_alive {
                continue;
            }
            let agent_key = info.internal_name.as_str();
            let birth_branch = self
                .ctx
                .agent_resolver()
                .get(&info.internal_name)
                .await
                .map(|record| record.birth_branch.to_string())
                .unwrap_or_default();
            let has_unread = self
                .ctx
                .inbox_store()
                .has_unread(agent_key)
                .effect_err("agent")?;
            let last_check_inbox_at = self
                .ctx
                .inbox_store()
                .last_check_inbox_at(agent_key)
                .effect_err("agent")?
                .unwrap_or_default();
            let last_activity_at = info.last_activity_at.unwrap_or_default();

            agents.push(service_info_to_proto(
                info,
                AgentListMetadata {
                    birth_branch,
                    has_unread,
                    last_check_inbox_at,
                    last_activity_at,
                    is_alive,
                    last_known_routing: routing_snapshot.routing,
                    routing_retired: routing_snapshot.retired,
                    routing_exit_code: routing_snapshot.exit_code,
                },
            ));
        }

        Ok(ListResponse { agents })
    }

    async fn close_self(
        &self,
        _req: CloseSelfRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CloseSelfResponse> {
        let agent_key = ctx.agent_name.to_string();
        let agents_dir = self.ctx.project_dir().join(".exo/agents");

        // FIXME: Routing is written under internal_name (slug-suffix, e.g. "beta-codex")
        // but MCP config passes bare slug as --name (e.g. "beta"). This suffix probing
        // is a band-aid — the real fix is making agent_name consistent between MCP config
        // and routing.json (either always include the suffix, or never).
        let candidates = std::iter::once(agent_key.clone()).chain(
            ["claude", "shoal", "opencode", "codex"]
                .iter()
                .map(|suffix| format!("{}-{}", agent_key, suffix)),
        );

        let mut routing = None;
        let mut resolved_internal_name = agent_key.clone();
        for candidate in candidates {
            let path = agents_dir.join(&candidate).join("routing.json");
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) {
                    info!(agent = %ctx.agent_name, path = %path.display(), "Found routing.json");
                    resolved_internal_name = candidate;
                    routing = Some(parsed);
                    break;
                }
            }
        }

        let mut closed = false;

        if let Some(ref r) = routing {
            let agent_dir = agents_dir.join(&resolved_internal_name);
            // Tombstone before killing the tmux target so future TL messages cannot route
            // through a stale routing.json if the pane/window disappears immediately.
            // The exact routing guard prevents an old close from killing a resumed
            // invocation that replaced this target.
            let Some(expected_routing) = serde_json::from_value::<RoutingInfo>(r.clone()).ok()
            else {
                warn!(agent = %ctx.agent_name, "Refusing to close agent with malformed routing metadata");
                return Ok(CloseSelfResponse {
                    success: false,
                    error: "malformed routing metadata".to_string(),
                });
            };
            if !tombstone_agent_dir_with_routing(&agent_dir, &expected_routing).await {
                warn!(agent = %ctx.agent_name, "Refusing to close stale agent routing target");
                return Ok(CloseSelfResponse {
                    success: false,
                    error: "agent routing changed before close".to_string(),
                });
            }

            // Try pane_id first (ephemeral workers)
            if let Some(pane_id) = r["pane_id"].as_str() {
                info!(agent = %ctx.agent_name, pane_id = %pane_id, "Closing worker pane");
                if let Err(e) = crate::services::tmux_events::close_worker_pane(pane_id).await {
                    warn!(agent = %ctx.agent_name, pane_id = %pane_id, error = %e, "Failed to close worker pane");
                } else {
                    closed = true;
                }
            }
            // Try window_id (worktree-based agents)
            else if let Some(window_id) = r["window_id"].as_str() {
                info!(agent = %ctx.agent_name, window_id = %window_id, "Closing agent window");
                let session = std::env::var("EXOMONAD_TMUX_SESSION")
                    .unwrap_or_else(|_| "exomonad".to_string());
                let ipc = crate::services::tmux_ipc::TmuxIpc::new(&session);
                match crate::services::tmux_ipc::WindowId::parse(window_id) {
                    Ok(wid) => {
                        if let Err(e) = ipc.kill_window(&wid).await {
                            warn!(agent = %ctx.agent_name, window_id = %window_id, error = %e, "Failed to close agent window");
                        } else {
                            closed = true;
                        }
                    }
                    Err(e) => {
                        warn!(agent = %ctx.agent_name, window_id = %window_id, error = %e, "Invalid window_id in routing.json");
                    }
                }
            } else {
                warn!(agent = %ctx.agent_name, "No pane_id or window_id in routing.json");
            }
        } else {
            warn!(agent = %ctx.agent_name, "Could not read routing.json (tried {agent_key} and suffixed variants)");
        }

        // Remove synthetic team member registration after closing.
        // AgentResolver is the canonical source for agent identity.
        if closed {
            {
                let team_reg = self.ctx.team_registry();
                let member_name = {
                    let resolver = self.ctx.agent_resolver();
                    let name =
                        crate::domain::AgentName::try_from_str(resolved_internal_name.as_str())
                            .expect("validated string input is non-empty");
                    if let Ok(records) = resolver.records_ref().try_read() {
                        records.get(&name).map(|r| r.agent_name.clone())
                    } else {
                        None
                    }
                };
                if let Some(member_name) = member_name {
                    let birth_branch_str = ctx.birth_branch.as_str();
                    let team_info = if let Some(info) = team_reg.get(&agent_key).await {
                        Some(info)
                    } else if let Some(info) = team_reg.get(birth_branch_str).await {
                        Some(info)
                    } else if let Some(parent) = ctx.birth_branch.parent() {
                        team_reg.get(parent.as_str()).await
                    } else {
                        None
                    };
                    if let Some(info) = team_info {
                        let team_name = TeamName::try_from_str(info.team_name.as_str())
                            .expect("validated string input is non-empty");
                        if let Err(e) = crate::services::synthetic_members::remove_synthetic_member(
                            &team_name,
                            &member_name,
                        ) {
                            warn!(team = %team_name, member = %member_name, error = %e, "Failed to remove synthetic member on close_self (non-fatal)");
                        }
                    }
                } else {
                    warn!(agent = %ctx.agent_name, "No resolver record for agent, skipping synthetic member cleanup");
                }
            }
        }

        info!(agent = %ctx.agent_name, closed, "Agent requested self-closure");

        Ok(CloseSelfResponse {
            success: closed,
            error: String::new(),
        })
    }

    async fn close_worker_pane(
        &self,
        req: CloseWorkerPaneRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CloseWorkerPaneResponse> {
        if req.pane_id.is_empty() {
            return Ok(CloseWorkerPaneResponse {
                success: false,
                error: "pane_id is required".to_string(),
            });
        }

        match crate::services::tmux_events::close_worker_pane(&req.pane_id).await {
            Ok(()) => {
                tombstone_agent_by_pane(self.ctx.project_dir(), &req.pane_id).await;
                Ok(CloseWorkerPaneResponse {
                    success: true,
                    error: String::new(),
                })
            }
            Err(e) => {
                let cleaned = tombstone_agent_by_pane(self.ctx.project_dir(), &req.pane_id).await;
                Ok(CloseWorkerPaneResponse {
                    success: cleaned,
                    error: if cleaned {
                        String::new()
                    } else {
                        e.to_string()
                    },
                })
            }
        }
    }

    async fn close_reviewer_window(
        &self,
        req: CloseReviewerWindowRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CloseReviewerWindowResponse> {
        if req.pr_number == 0 {
            return Err(EffectError::invalid_input("pr_number is required"));
        }

        match close_reviewer_windows_by_pr(&self.service, req.pr_number).await {
            Ok(closed_windows) => {
                let success = !closed_windows.is_empty();
                Ok(CloseReviewerWindowResponse {
                    success,
                    error: if success {
                        String::new()
                    } else {
                        format!(
                            "No reviewer tmux windows matched pattern review-pr-{}-",
                            req.pr_number
                        )
                    },
                    pr_number: req.pr_number,
                    closed_windows,
                })
            }
            Err(error) => Ok(CloseReviewerWindowResponse {
                success: false,
                error: error.to_string(),
                pr_number: req.pr_number,
                closed_windows: Vec::new(),
            }),
        }
    }

    async fn close_issue_and_cleanup(
        &self,
        req: CloseIssueAndCleanupRequest,
        _ctx: &crate::effects::EffectContext,
    ) -> EffectResult<CloseIssueAndCleanupResponse> {
        if req.issue_id == 0 {
            return Ok(close_issue_cleanup_error("issue_id is required"));
        }
        if req.leaf_name.trim().is_empty() {
            return Ok(close_issue_cleanup_error("leaf_name is required"));
        }

        let open_prs = self
            .matching_open_forgejo_prs_for_cleanup(req.issue_id, &req.leaf_name)
            .await?;
        if !open_prs.is_empty() {
            return Ok(CloseIssueAndCleanupResponse {
                success: false,
                error: format!(
                    "Refusing cleanup: PR(s) {} for leaf '{}' are not merged",
                    format_pr_numbers(&open_prs),
                    req.leaf_name
                ),
                leaf_name: req.leaf_name,
                cleaned_pr_numbers: Vec::new(),
            });
        }

        if let Err(error) =
            close_chainlink_issue_for_cleanup(self.ctx.project_dir(), req.issue_id).await
        {
            return Ok(CloseIssueAndCleanupResponse {
                success: false,
                error,
                leaf_name: req.leaf_name,
                cleaned_pr_numbers: Vec::new(),
            });
        }

        if let Err(error) = self.service.cleanup_agent(&req.leaf_name).await {
            return Ok(CloseIssueAndCleanupResponse {
                success: false,
                error: error.to_string(),
                leaf_name: req.leaf_name,
                cleaned_pr_numbers: Vec::new(),
            });
        }

        Ok(CloseIssueAndCleanupResponse {
            success: true,
            error: String::new(),
            leaf_name: req.leaf_name,
            cleaned_pr_numbers: Vec::new(),
        })
    }
}

#[derive(Debug, Default)]
struct PrBodyMetadata {
    author_agent: Option<String>,
    author_role: Option<String>,
    birth_branch: Option<String>,
    reviewer_agent: Option<String>,
    reviewer_birth_branch: Option<String>,
    chainlink_issue_id: Option<u64>,
}

impl<
        C: HasTeamRegistry
            + HasAgentResolver
            + HasGitHubClient
            + HasProjectDir
            + HasGitWorktreeService
            + HasInboxStore
            + HasSessionMemory
            + HasSupervisorRegistry
            + HasClaudeSessionRegistry
            + HasEventLog
            + HasForgejoClient
            + HasCleanupService
            + HasWatcherRuntimeState
            + 'static,
    > AgentHandler<C>
{
    async fn run_verified_cleanup(
        &self,
        req: DisposeOrphanRequest,
    ) -> EffectResult<DisposeOrphanResponse> {
        let target = (!req.sweep).then(|| req.agent_slug.trim().to_string());
        let cleanup_request = VerifiedCleanupRequest {
            target,
            sweep: req.sweep,
            apply: !req.dry_run,
            delete_remote_branch: req.delete_remote_branch,
            reason: (!req.reason.trim().is_empty()).then(|| req.reason.clone()),
            allow_no_pr: req.allow_no_pr,
            discard_dirty: req.discard_dirty,
            preserve_unique_commits: req.preserve_unique_commits,
        };
        let receipt = self
            .ctx
            .cleanup_service()
            .run(&cleanup_request)
            .await
            .effect_err("agent")?;
        let response = cleanup_receipt_response(&receipt);
        if !req.sweep && !response.errors.is_empty() {
            return Err(EffectError::invalid_input(
                response
                    .errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "verified cleanup refused the requested agent".to_string()),
            ));
        }
        Ok(response)
    }

    async fn resolve_forgejo_pr(&self, pr_number: u64) -> EffectResult<ForgejoPullRequest> {
        let Some(forgejo) = self.ctx.forgejo_client() else {
            return Err(EffectError::not_found(
                "Forgejo is not configured; cannot replace a closed PR",
            ));
        };
        let repo_info = crate::services::repo::get_repo_info(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        forgejo
            .get_pull_request(&repo_info.owner, &repo_info.repo, PRNumber::new(pr_number))
            .await
            .effect_err("agent")
    }

    async fn replacement_identity_conflict(
        &self,
        new_slug: &str,
        new_branch: &str,
        new_worktree_path: &Path,
    ) -> EffectResult<Option<String>> {
        let slug = Slug::try_from_str(new_slug).expect("validated replacement slug is non-empty");
        if self
            .service
            .agent_resolver()
            .lookup_by_slug(&slug)
            .await
            .is_some()
        {
            return Ok(Some(format!(
                "new leaf identity '{new_slug}' is already registered"
            )));
        }
        if new_worktree_path.exists()
            || self.service.worktree_base.join(new_slug).exists()
            || self.service.git_wt().branch_exists(
                &BranchName::try_from_str(new_branch)
                    .expect("validated replacement branch is non-empty"),
            )?
        {
            return Ok(Some(format!(
                "new leaf identity '{new_slug}' or branch '{new_branch}' already exists; choose a fresh slug"
            )));
        }
        Ok(None)
    }

    async fn matching_open_forgejo_prs_for_cleanup(
        &self,
        issue_id: u64,
        leaf_name: &str,
    ) -> EffectResult<Vec<u64>> {
        let Some(forgejo) = self.ctx.forgejo_client() else {
            return Ok(Vec::new());
        };
        let repo_info = crate::services::repo::get_repo_info(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        let prs = forgejo
            .list_open_pull_requests(&repo_info.owner, &repo_info.repo)
            .await
            .effect_err("agent")?;
        let mut numbers: Vec<u64> = prs
            .into_iter()
            .map(pr_entry_from_forgejo_pull_request)
            .filter(|pr| pr_matches_cleanup_target(pr, issue_id, leaf_name))
            .map(|pr| pr.number)
            .collect();
        numbers.sort_unstable();
        Ok(numbers)
    }

    async fn resolve_open_forgejo_pr_entry(&self, pr_number: u64) -> EffectResult<PrEntry> {
        let Some(forgejo) = self.ctx.forgejo_client() else {
            return Err(EffectError::not_found(
                "Forgejo is not configured; cannot spawn a reviewer for a PR",
            ));
        };
        let repo_info = crate::services::repo::get_repo_info(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        let pr = forgejo
            .get_pull_request(&repo_info.owner, &repo_info.repo, PRNumber::new(pr_number))
            .await
            .effect_err("agent")?;
        ensure_open_unmerged_pr(&pr, pr_number)?;
        Ok(pr_entry_from_forgejo_pull_request(pr))
    }
}

impl<
        C: HasTeamRegistry
            + HasAgentResolver
            + HasGitHubClient
            + HasProjectDir
            + HasGitWorktreeService
            + HasInboxStore
            + HasSessionMemory
            + HasSupervisorRegistry
            + HasClaudeSessionRegistry
            + HasEventLog
            + HasForgejoClient
            + HasCleanupService
            + HasWatcherRuntimeState
            + 'static,
    > AgentHandler<C>
{
    async fn resume_existing_pr(
        &self,
        req: &SpawnLeafSubtreeRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnLeafSubtreeResponse> {
        validate_resume_request(req)?;
        let _resume_guard = resume_reconciliation_lock().lock().await;
        let desired_route = self.service.configured_runtime_route("dev");
        let desired_agent_type = desired_route.agent_type;
        let desired_model = desired_route.model.clone();
        let desired_effort = desired_route.effort.clone();
        let forgejo = self.ctx.forgejo_client().ok_or_else(|| {
            EffectError::invalid_input("Forgejo is not configured; cannot resume a PR")
        })?;
        let repo_info = crate::services::repo::get_repo_info(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        let pr = forgejo
            .get_pull_request(
                &repo_info.owner,
                &repo_info.repo,
                PRNumber::new(req.resume_pr_number),
            )
            .await
            .effect_err("agent")?;
        ensure_open_unmerged_pr(&pr, req.resume_pr_number)?;

        let head_branch = pr.head_ref.as_str();
        let head_sha = pr
            .head_sha
            .as_deref()
            .filter(|sha| !sha.trim().is_empty())
            .ok_or_else(|| {
                EffectError::invalid_input(format!(
                    "PR #{} has no head SHA; refusing to resume it",
                    req.resume_pr_number
                ))
            })?;
        if head_sha != req.expected_head_sha.trim() {
            return Err(EffectError::invalid_input(format!(
                "PR #{} head SHA changed: expected {}, found {}; retry resume_pr to refresh state",
                req.resume_pr_number,
                req.expected_head_sha.trim(),
                head_sha
            )));
        }
        if head_branch.trim().is_empty() || pr.base_ref.as_str().trim().is_empty() {
            return Err(EffectError::invalid_input(format!(
                "PR #{} has an incomplete branch identity; refusing to resume it",
                req.resume_pr_number
            )));
        }

        let metadata = parse_pr_body_metadata(&pr.body);
        if let Some(metadata_branch) = metadata.birth_branch.as_deref() {
            if metadata_branch != head_branch {
                return Err(EffectError::invalid_input(format!(
                    "PR #{} Birth-Branch metadata '{}' does not match head branch '{}'",
                    req.resume_pr_number, metadata_branch, head_branch
                )));
            }
        }

        let owners = self
            .ctx
            .agent_resolver()
            .all()
            .await
            .into_iter()
            .filter(|record| {
                record.topology == Topology::WorktreePerAgent
                    && record.birth_branch.as_str() == head_branch
            })
            .collect::<Vec<_>>();
        let owner = match owners.as_slice() {
            [] => {
                return Err(EffectError::invalid_input(format!(
                    "PR #{} owner is unresolved for head branch '{}'; use replace_close_pr only with human approval",
                    req.resume_pr_number, head_branch
                )));
            }
            [owner] => owner,
            _ => {
                return Err(EffectError::invalid_input(format!(
                    "PR #{} has multiple owners for head branch '{}'; refusing to resume it",
                    req.resume_pr_number, head_branch
                )));
            }
        };
        if let Some(metadata_agent) = metadata.author_agent.as_deref() {
            let matches_owner = metadata_agent == owner.agent_name.as_str()
                || metadata_agent == owner.slug.as_str()
                || leaf_identity_matches(metadata_agent, owner.agent_name.as_str());
            if !matches_owner {
                return Err(EffectError::invalid_input(format!(
                    "PR #{} Authoring-Agent metadata '{}' does not match resolved owner '{}'",
                    req.resume_pr_number, metadata_agent, owner.agent_name
                )));
            }
        }
        let expected_birth_branch = BirthBranch::try_from_str(pr.base_ref.as_str())
            .map_err(|error| EffectError::invalid_input(error.to_string()))?
            .child(owner.agent_name.as_str());
        if expected_birth_branch.as_str() != head_branch {
            return Err(EffectError::invalid_input(format!(
                "PR #{} head branch '{}' is not the resolved owner's child of base branch '{}'",
                req.resume_pr_number, head_branch, pr.base_ref
            )));
        }
        self.ensure_tl_spawn_preflight_for_child(ctx, owner.agent_name.as_str(), &req.intent_id)
            .await?;
        let continuation_prefix = resume_pr_prefix(
            self.ctx.as_ref(),
            &self.service,
            &ctx.birth_branch,
            req.resume_pr_number,
            head_sha,
            owner,
        )
        .await;
        let owner_dir = self
            .ctx
            .project_dir()
            .join(".exo/agents")
            .join(owner.agent_name.as_str());
        let previous_invocation = read_invocation(&owner_dir).await.effect_err("agent")?;
        let Some(previous) = previous_invocation.as_ref() else {
            return Err(EffectError::invalid_input(format!(
                "PR #{} owner has no durable invocation history; refusing to change its configured route",
                req.resume_pr_number
            )));
        };
        let worktree = resolve_owner_worktree(self.ctx.project_dir(), owner)?;
        let current_branch = git_current_branch(&worktree).await?;
        if current_branch != head_branch {
            return Err(EffectError::invalid_input(format!(
                "PR #{} owner worktree branch changed: expected {}, found {}",
                req.resume_pr_number, head_branch, current_branch
            )));
        }
        if previous.is_live() {
            return self
                .adopt_resume_pr_successor(
                    req,
                    ctx,
                    owner,
                    &owner_dir,
                    previous,
                    &pr,
                    head_branch,
                    head_sha,
                    &desired_route,
                    &worktree,
                )
                .await;
        }
        if !invocation_has_terminal_outcome(previous) {
            return Err(EffectError::invalid_input(format!(
                "PR #{} owner invocation outcome is unresolved; reconcile it before changing runtime configuration",
                req.resume_pr_number
            )));
        }
        let next_generation = previous.generation.checked_add(1).ok_or_else(|| {
            EffectError::invalid_input("PR owner invocation generation is exhausted")
        })?;
        let next_recovery_round = previous
            .recovery_round
            .checked_add(1)
            .ok_or_else(|| EffectError::invalid_input("PR owner recovery round is exhausted"))?;
        let fingerprint = worktree_fingerprint(&worktree).await?;
        let intent_id = if req.intent_id.trim().is_empty() {
            blocked_resume_intent_id(
                owner,
                req.resume_pr_number,
                &previous.invocation_id,
                head_branch,
                &fingerprint,
            )
        } else {
            req.intent_id.clone()
        };
        if configured_route_changed(
            previous,
            owner,
            desired_agent_type,
            desired_model.as_deref(),
            desired_effort.as_deref(),
        ) {
            let transition_id = configured_route_transition_id(
                &intent_id,
                desired_agent_type,
                desired_model.as_deref(),
                desired_effort.as_deref(),
            );
            let data = serde_json::json!({
                "operation": "resume_pr",
                "transition_id": transition_id,
                "scope": owner.slice_id,
                "pr_number": req.resume_pr_number,
                "head_sha": head_sha,
                "agent_id": owner.agent_name,
                "prior_invocation_id": previous.invocation_id,
                "prior_generation": previous.generation,
                "from_harness": owner.agent_type.suffix(),
                "from_model": previous.model,
                "from_effort": previous.effort,
                "to_harness": desired_agent_type.suffix(),
                "to_model": desired_model,
                "to_effort": desired_effort,
                "branch": head_branch,
                "base_branch": pr.base_ref,
                "worktree": worktree.display().to_string(),
                "worktree_fingerprint": fingerprint,
                "authorization_source": "accepted_operator_role_configuration",
            });
            let log = self.ctx.event_log().ok_or_else(|| {
                EffectError::invalid_input(
                    "configured runtime change is blocked because durable event history is unavailable",
                )
            })?;
            record_configured_route_transition(
                log,
                ctx.agent_name.as_ref(),
                &transition_id,
                &data,
            )?;
        }
        let resume_intent = ResumePrIntentBinding {
            intent_id: &intent_id,
            owner,
            requested_task: &req.task,
            prior_invocation_id: &previous.invocation_id,
            prior_generation: previous.generation,
            pr_number: req.resume_pr_number,
            head_sha,
            head_branch,
            base_branch: pr.base_ref.as_str(),
            worktree: &worktree,
            route: &desired_route,
        };
        record_resume_pr_intent(
            self.ctx.event_log().ok_or_else(|| {
                EffectError::invalid_input(
                    "PR resume is blocked because durable intent history is unavailable",
                )
            })?,
            ctx.agent_name.as_ref(),
            &resume_pr_intent_data(&resume_intent, &fingerprint),
        )?;
        let options = SpawnLeafOptions {
            task: req.task.clone(),
            branch_name: owner.slug.to_string(),
            role: Some(crate::domain::Role::dev()),
            agent_type: desired_agent_type,
            claude_flags: ClaudeSpawnFlags::default(),
            standalone_repo: false,
            allowed_dirs: Vec::new(),
            start_point: Some(head_sha.to_string()),
            base_branch: Some(pr.base_ref.to_string()),
            expected_agent_name: Some(owner.agent_name.clone()),
            invocation_pr_number: Some(req.resume_pr_number),
            recovery_lineage: None,
            model: desired_model.clone(),
            effort: desired_route.effort.clone(),
            role_route: None,
        };
        let mut options = options;
        options.recovery_lineage = Some(RecoveryInvocationLineage {
            prior_invocation_id: previous.invocation_id.clone(),
            invocation_generation: next_generation,
            recovery_round: next_recovery_round,
            authorization_source: RecoveryAuthorization::Reconciler,
        });
        let options = with_resume_task(options, continuation_prefix.as_deref());
        let result = self
            .service
            .spawn_leaf_subtree_with_intent_from_worktree(
                &options,
                &ctx.birth_branch,
                Some(&intent_id),
                &ctx.working_dir,
            )
            .await
            .effect_err_preserve("agent")?;
        let invocation = read_invocation(&owner_dir)
            .await
            .effect_err("agent")?
            .ok_or_else(|| {
                EffectError::invalid_input(format!(
                    "PR #{} resume failed: host did not persist a fresh invocation",
                    req.resume_pr_number
                ))
            })?;
        let fresh = invocation_is_fresh(previous_invocation.as_ref(), &invocation);
        if !fresh {
            return Err(EffectError::invalid_input(format!(
                "PR #{} owner is already running invocation {}; resume_pr did not create a fresh invocation",
                req.resume_pr_number, invocation.invocation_id
            )));
        }
        if invocation.prior_invocation_id.as_deref() != Some(previous.invocation_id.as_str())
            || invocation.generation != next_generation
            || invocation.runtime != desired_agent_type
            || invocation.model.as_deref() != desired_model.as_deref()
            || invocation.effort.as_deref() != desired_effort.as_deref()
            || invocation.pr_number != Some(req.resume_pr_number)
            || invocation.head_sha.as_deref() != Some(head_sha)
        {
            return Err(EffectError::invalid_input(format!(
                "PR #{} resume did not preserve exact publication coordinates on the configured runtime",
                req.resume_pr_number
            )));
        }
        let target_alive = self.service.routing_liveness(&owner_dir).await == Some(true);
        if !invocation.is_live() || !target_alive {
            return Err(EffectError::invalid_input(format!(
                "PR #{} resume failed: {} target {} was not live at readiness confirmation",
                req.resume_pr_number,
                invocation_status_label(invocation.status),
                invocation_target_label(&invocation)
            )));
        }
        self.reconcile_owner_runtime_metadata(
            owner,
            desired_agent_type,
            desired_model.as_deref(),
            desired_effort.as_deref(),
        )
        .await?;
        let mut agent_info = leaf_subtree_result_to_proto(owner.slug.as_str(), &result)?;
        agent_info.alive = true;
        agent_info.is_alive = true;
        agent_info.intent_id = intent_id.clone();
        let invocation_handoff = invocation_handoff_to_proto(
            &invocation,
            &result.branch_name,
            true,
            target_alive,
            "started",
        );

        if result.agent_type == ServiceAgentType::Claude {
            self.register_claude_team_child(
                &result.agent_name,
                &format!("{}-leaf", result.agent_type.suffix()),
                &result.branch_name,
                ctx,
            )
            .await;
        } else {
            self.register_child_supervisor(agent_info.id.as_str(), ctx)
                .await;
        }

        let model = invocation.model.clone();
        let effort = invocation.effort.clone();
        let topology = format!("{:?}", owner.topology).to_lowercase();
        info!(
            pr_number = req.resume_pr_number,
            head_branch,
            head_sha,
            owner = %owner.agent_name,
            model = ?model,
            effort = ?effort,
            topology = %topology,
            "Resumed exact existing PR owner"
        );
        if let Some(log) = self.ctx.event_log() {
            let _ = log.append(
                "agent.resumed",
                ctx.agent_name.as_ref(),
                &serde_json::json!({
                    "child_agent": owner.agent_name,
                    "agent_type": desired_agent_type.suffix(),
                    "branch": head_branch,
                    "spawn_type": "resume_pr",
                    "pr_number": req.resume_pr_number,
                    "head_sha": head_sha,
                    "model": model,
                    "effort": effort,
                    "topology": topology,
                }),
            );
        }

        capture_memory(
            ctx,
            self.ctx.as_ref(),
            resume_fix_direction_capture(
                req.resume_pr_number,
                head_sha,
                owner.agent_name.as_str(),
                head_branch,
                &req.task,
                model.as_deref(),
                effort.as_deref(),
                &topology,
            ),
        );

        Ok(SpawnLeafSubtreeResponse {
            agent: Some(agent_info),
            invocation: Some(invocation_handoff),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn adopt_resume_pr_successor(
        &self,
        req: &SpawnLeafSubtreeRequest,
        ctx: &crate::effects::EffectContext,
        owner: &AgentIdentityRecord,
        owner_dir: &Path,
        invocation: &InvocationRecord,
        pr: &ForgejoPullRequest,
        head_branch: &str,
        head_sha: &str,
        route: &ConfiguredRuntimeRoute,
        worktree: &Path,
    ) -> EffectResult<SpawnLeafSubtreeResponse> {
        let prior_invocation_id = invocation
            .prior_invocation_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                EffectError::invalid_input(
                    "live PR owner has no durable predecessor; refusing response-loss adoption",
                )
            })?;
        if invocation.trigger != crate::services::agent_control::InvocationTrigger::ResumePr
            || invocation.pr_number != Some(req.resume_pr_number)
            || invocation.head_sha.as_deref() != Some(head_sha)
            || invocation.branch.as_deref() != Some(head_branch)
            || invocation.worktree.as_deref() != Some(owner.working_dir.to_string_lossy().as_ref())
            || invocation.runtime != route.agent_type
            || invocation.model.as_deref() != route.model.as_deref()
            || invocation.effort.as_deref() != route.effort.as_deref()
            || invocation.generation == 0
            || invocation.runtime_agent_id.as_deref() != Some(owner.agent_name.as_str())
            || invocation.slice_id != owner.slice_id
        {
            return Err(EffectError::invalid_input(format!(
                "PR #{} response cannot be adopted: live invocation {} conflicts with the requested PR, head, owner, or configured route",
                req.resume_pr_number, invocation.invocation_id
            )));
        }
        let intent_id = read_resume_pr_intent_id(req, owner_dir, invocation).await?;
        let event_log = self.ctx.event_log().ok_or_else(|| {
            EffectError::invalid_input(
                "PR response-loss adoption is blocked because durable intent history is unavailable",
            )
        })?;
        let resume_intent = ResumePrIntentBinding {
            intent_id: &intent_id,
            owner,
            requested_task: &req.task,
            prior_invocation_id,
            prior_generation: invocation.generation - 1,
            pr_number: req.resume_pr_number,
            head_sha,
            head_branch,
            base_branch: pr.base_ref.as_str(),
            worktree,
            route,
        };
        validate_resume_pr_intent_history(event_log, invocation, &resume_intent)?;
        validate_terminal_invocation_history(event_log, owner, prior_invocation_id)?;
        validate_resume_pr_publication(
            self.ctx.project_dir(),
            owner,
            invocation,
            req.resume_pr_number,
            head_branch,
            pr.base_ref.as_str(),
            head_sha,
        )
        .await?;
        let routing = RoutingInfo::read_from_dir(owner_dir)
            .await
            .map_err(|error| {
                EffectError::invalid_input(format!(
                    "PR response-loss adoption cannot read current routing ownership: {error}"
                ))
            })?;
        if !routing.has_ownership_proof()
            || routing.owner_agent_id.as_deref() != Some(owner.agent_name.as_str())
            || routing.owner_invocation_id.as_deref() != Some(invocation.invocation_id.as_str())
            || routing.owner_generation != Some(invocation.generation)
            || !routing.same_delivery_target(&invocation.routing)
        {
            return Err(EffectError::invalid_input(
                "PR response-loss adoption found missing or conflicting invocation routing ownership",
            ));
        }
        self.reconcile_owner_runtime_metadata(
            owner,
            route.agent_type,
            route.model.as_deref(),
            route.effort.as_deref(),
        )
        .await?;
        verify_owner_runtime_metadata(
            self.ctx.project_dir(),
            self.ctx.agent_resolver(),
            owner,
            route,
        )
        .await?;
        verify_current_publication_ownership(
            self.ctx.project_dir(),
            self.ctx.agent_resolver(),
            req.resume_pr_number,
            head_branch,
            pr.base_ref.as_str(),
            head_sha,
        )
        .await
        .map_err(|error| {
            EffectError::invalid_input(format!(
                "PR response-loss adoption publication ownership is not current: {error}"
            ))
        })?;
        if self.service.routing_liveness(owner_dir).await != Some(true) {
            return Err(EffectError::invalid_input(format!(
                "PR #{} successor {} is no longer authoritatively live; retry after lifecycle reconciliation",
                req.resume_pr_number, invocation.invocation_id
            )));
        }

        let result = crate::services::agent_control::SpawnResult {
            agent_dir: owner_dir.to_path_buf(),
            worktree_path: worktree.to_path_buf(),
            branch_name: head_branch.to_string(),
            agent_name: owner.agent_name.clone(),
            issue_title: owner.slug.to_string(),
            agent_type: route.agent_type,
            pane_id: invocation
                .routing
                .window_id
                .as_ref()
                .map(ToString::to_string),
        };
        let mut agent_info = leaf_subtree_result_to_proto(owner.slug.as_str(), &result)?;
        agent_info.alive = true;
        agent_info.is_alive = true;
        agent_info.intent_id = intent_id.to_owned();
        self.register_child_supervisor(agent_info.id.as_str(), ctx)
            .await;
        let invocation_handoff = invocation_handoff_to_proto(
            invocation,
            head_branch,
            false,
            true,
            "adopted_after_response_loss",
        );
        Ok(SpawnLeafSubtreeResponse {
            agent: Some(agent_info),
            invocation: Some(invocation_handoff),
        })
    }

    async fn resume_blocked_leaf(
        &self,
        req: &SpawnLeafSubtreeRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnLeafSubtreeResponse> {
        // A blocked-leaf resume mutates durable state across several awaits
        // (route transition, preflight, worktree/tmux launch, launch rows). The
        // transport drops a request handler when its client disconnects, so the
        // mutating work runs on its own task. The caller still observes the
        // result while it is connected; a disconnect can no longer cut the
        // resume off after the route transition was recorded.
        let service = Arc::clone(&self.service);
        let handler_context = Arc::clone(&self.ctx);
        let request = req.clone();
        let effect_context = ctx.clone();
        let task = tokio::spawn(async move {
            AgentHandler::new(service, handler_context)
                .resume_blocked_leaf_durable(&request, &effect_context)
                .await
        });
        match task.await {
            Ok(result) => result,
            Err(error) => Err(EffectError::custom(
                "agent_error",
                format!("blocked resume task did not complete: {error}"),
            )),
        }
    }

    async fn resume_blocked_leaf_durable(
        &self,
        req: &SpawnLeafSubtreeRequest,
        ctx: &crate::effects::EffectContext,
    ) -> EffectResult<SpawnLeafSubtreeResponse> {
        validate_blocked_resume_request(req)?;
        // Check the transient init fences before reading the owner or rendering
        // runtime config. A replay that lands while init is still reconciling
        // must not dirty the owner worktree before it is deferred; otherwise
        // the next tick would refuse its own config side effect as a changed
        // worktree fingerprint.
        crate::services::agent_control::dispatch_preconditions_ready(self.ctx.project_dir())
            .await
            .map_err(|error| EffectError::custom("agent_error", error.to_string()))?;
        let _resume_guard = resume_reconciliation_lock().lock().await;
        ensure_chainlink_issue_open(self.ctx.project_dir(), req.blocked_issue_id)
            .await
            .map_err(EffectError::invalid_input)?;
        if req.role_route.is_none()
            && self
                .service
                .role_route_configuration_fingerprint()
                .is_some()
        {
            return Err(EffectError::invalid_input(
                "blocked-leaf controller recovery requires its accepted role route",
            ));
        }
        let records = self.ctx.agent_resolver().all().await;
        let mut owners = Vec::new();
        for record in records {
            let agent_dir = self
                .ctx
                .project_dir()
                .join(".exo/agents")
                .join(record.agent_name.as_str());
            let active_issue = match fs::read_to_string(agent_dir.join("active_issue")).await {
                Ok(value) => value.trim().parse::<u64>().ok(),
                Err(_) => None,
            };
            if active_issue == Some(req.blocked_issue_id) {
                owners.push((record, agent_dir));
            }
        }
        let [(owner, owner_dir)] = owners.as_slice() else {
            return Err(EffectError::invalid_input(format!(
                "blocked issue #{} must resolve to exactly one dormant owner (found {})",
                req.blocked_issue_id,
                owners.len()
            )));
        };
        if owner.topology != Topology::WorktreePerAgent {
            return Err(EffectError::invalid_input(
                "blocked leaf resume requires an isolated worktree owner",
            ));
        }
        let parked_slice_id = owner.slice_id.as_deref().unwrap_or(owner.slug.as_str());
        let invocation = read_invocation(owner_dir)
            .await
            .effect_err("agent")?
            .ok_or_else(|| {
                EffectError::invalid_input(
                    "blocked owner has no invocation record; refusing resume",
                )
            })?;
        // Preflight is a read-only precondition, so it runs before the host
        // mints the logical resume intent or writes the resume journal. A
        // dirty-worktree refusal therefore records the typed spawn failure
        // without claiming an intent that never owned a dispatch boundary.
        self.ensure_tl_spawn_preflight_for_child(ctx, owner.agent_name.as_str(), &req.intent_id)
            .await?;
        // Bind the controller's route identity to the host-derived logical
        // resume intent before any authorization resolution. The expected
        // predecessor/branch/worktree are verified against the durable owner
        // below; the same identity is then used for adoption and fresh launch.
        let intent_id = blocked_resume_intent_id(
            owner,
            req.blocked_issue_id,
            &req.expected_invocation_id,
            &req.expected_branch,
            &req.expected_worktree_fingerprint,
        );
        // The request's full route tuple is the authorization-specific dispatch
        // identity. The owner invocation is the durable no-effect boundary for
        // every earlier declaration under the same logical resume intent.
        let dispatch_supersession = DispatchNoEffectProof {
            expected_invocation_id: req.expected_invocation_id.as_str(),
            expected_issue_id: req.blocked_issue_id,
            expected_branch: req.expected_branch.as_str(),
            expected_worktree_fingerprint: req.expected_worktree_fingerprint.as_str(),
            invocation: &invocation,
        };
        let role_route = self
            .accepted_role_route(
                req.role_route.as_ref(),
                RoleRouteValidation {
                    expected_scope: parked_slice_id,
                    allowed_roles: &["dev", "dev_leaf", "worker"],
                    requested_type: AgentType::Unspecified,
                    requested_model: None,
                    requested_role: None,
                    host_intent_id: Some(&intent_id),
                    caller: &ctx.agent_name,
                    dispatch_supersession: Some(&dispatch_supersession),
                },
            )
            .await?;
        let desired_route = role_route
            .as_ref()
            .map(|route| ConfiguredRuntimeRoute {
                agent_type: route.agent_type,
                model: route.model.clone(),
                effort: route.effort.clone(),
            })
            .unwrap_or_else(|| self.service.configured_runtime_route("dev"));
        let desired_agent_type = desired_route.agent_type;
        let desired_model = desired_route.model.clone();
        let desired_effort = desired_route.effort.clone();
        let parked_event_seen = self
            .ctx
            .event_log()
            .ok_or_else(|| {
                EffectError::invalid_input(
                    "blocked leaf resume requires an authoritative parked event",
                )
            })?
            .ledger()
            .read_events()
            .effect_err("agent")?
            .into_iter()
            .rev()
            .any(|record| {
                let slice_matches = record
                    .event
                    .data
                    .get("slice_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(parked_slice_id);
                let cause_matches = |key: &str| {
                    record
                        .event
                        .data
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|cause| {
                            matches!(
                                cause,
                                "base_ci_unstable"
                                    | "external_dependency"
                                    | "scope_boundary"
                                    | "human_decision_required"
                            )
                        })
                };
                slice_matches
                    && ((record.event.event_type == "tl.slice_parked"
                        && cause_matches("park_cause"))
                        || (record.event.event_type == "agent.task_blocked"
                            && record
                                .event
                                .data
                                .get("outcome")
                                .and_then(serde_json::Value::as_str)
                                == Some("blocked")
                            && cause_matches("cause")))
            });
        if !parked_event_seen {
            return Err(EffectError::invalid_input(format!(
                "blocked owner has no authoritative parked event for slice {parked_slice_id:?}"
            )));
        }
        if invocation.invocation_id != req.expected_invocation_id {
            return self
                .adopt_blocked_resume_successor(BlockedResumeAdoption {
                    owner,
                    owner_dir,
                    request: req,
                    invocation: &invocation,
                    route: &desired_route,
                    role_route: role_route.as_ref(),
                    intent_id: &intent_id,
                    context: ctx,
                })
                .await;
        }
        if invocation.is_live() {
            return Err(EffectError::invalid_input(
                "blocked owner invocation is still live; refusing duplicate resume",
            ));
        }
        if !invocation_has_terminal_outcome(&invocation) {
            return Err(EffectError::invalid_input(
                "blocked owner invocation outcome is unresolved; reconcile its lifecycle before changing runtime configuration",
            ));
        }
        if invocation.pr_number.is_some() {
            return Err(EffectError::invalid_input(
                "blocked owner already has PR context; use resume_pr",
            ));
        }
        if owner.birth_branch.as_str() != req.expected_branch {
            return Err(EffectError::invalid_input(format!(
                "blocked owner branch changed: expected {}, found {}",
                req.expected_branch, owner.birth_branch
            )));
        }

        let worktree = resolve_owner_worktree(self.ctx.project_dir(), owner)?;
        let actual_branch = git_current_branch(&worktree).await?;
        if actual_branch != req.expected_branch {
            return Err(EffectError::invalid_input(format!(
                "blocked worktree branch changed: expected {}, found {}",
                req.expected_branch, actual_branch
            )));
        }
        let fingerprint = worktree_fingerprint(&worktree).await?;
        if fingerprint != req.expected_worktree_fingerprint {
            return Err(EffectError::invalid_input(
                "blocked worktree fingerprint changed; refusing resume",
            ));
        }
        let agents = self.service.list_agents().await.effect_err("agent")?;
        if agents
            .iter()
            .any(|agent| agent.internal_name == owner.agent_name && agent.has_tab)
        {
            return Err(EffectError::invalid_input(
                "blocked owner still has a live tmux target; refusing duplicate resume",
            ));
        }

        let next_generation = invocation.generation.checked_add(1).ok_or_else(|| {
            EffectError::invalid_input("blocked owner invocation generation is exhausted")
        })?;
        let next_recovery_round = invocation.recovery_round.checked_add(1).ok_or_else(|| {
            EffectError::invalid_input("blocked owner recovery round is exhausted")
        })?;
        let transition_id = configured_route_transition_id(
            &intent_id,
            desired_agent_type,
            desired_model.as_deref(),
            desired_effort.as_deref(),
        );
        // The journal is written before the first durable route record. From
        // here on every exit path either records the launch or a terminal
        // failure; a restart-triggered reconciler finishes a pending journal
        // instead of leaving a route transition with no outcome.
        let mut journal = BlockedResumeJournal {
            schema_version: BLOCKED_RESUME_JOURNAL_SCHEMA,
            intent_id: intent_id.clone(),
            transition_id: transition_id.clone(),
            owner_agent: owner.agent_name.to_string(),
            caller_agent: ctx.agent_name.to_string(),
            birth_branch: ctx.birth_branch.to_string(),
            working_dir: ctx.working_dir.display().to_string(),
            phase: BLOCKED_RESUME_PHASE_PENDING.to_string(),
            owner_pid: std::process::id(),
            updated_at: unix_now_secs(),
            request: BlockedResumeJournalRequest::from_request(req),
        };
        write_blocked_resume_journal(owner_dir, &journal).await?;

        let outcome: EffectResult<SpawnLeafSubtreeResponse> = async {
        if configured_route_changed(
            &invocation,
            owner,
            desired_agent_type,
            desired_model.as_deref(),
            desired_effort.as_deref(),
        ) {
            let transition_id = transition_id.clone();
            let data = serde_json::json!({
                "operation": "resume_blocked_leaf",
                "transition_id": transition_id,
                "scope": owner.slice_id,
                "chainlink_issue_id": req.blocked_issue_id,
                "agent_id": owner.agent_name,
                "prior_invocation_id": invocation.invocation_id,
                "prior_generation": invocation.generation,
                "from_harness": owner.agent_type.suffix(),
                "from_model": invocation.model,
                "from_effort": invocation.effort,
                "to_harness": desired_agent_type.suffix(),
                "to_model": desired_model,
                "to_effort": desired_effort,
                "branch": req.expected_branch,
                "worktree": worktree.display().to_string(),
                "worktree_fingerprint": fingerprint,
                "authorization_source": "accepted_operator_role_configuration",
            });
            let log = self.ctx.event_log().ok_or_else(|| {
                EffectError::invalid_input(
                    "configured runtime change is blocked because durable event history is unavailable",
                )
            })?;
            record_configured_route_transition(
                log,
                ctx.agent_name.as_ref(),
                &transition_id,
                &data,
            )?;
        }
        // Inert unless a compiled acceptance opts in. The boundary names the
        // exact point where a durable route transition exists but the launch
        // has not started, so cancellation and restart recovery can be proven
        // against it instead of raced with sleeps.
        crate::e2e_interrupt::interrupt_at("blocked_resume_before_launch", &intent_id);

        let options = SpawnLeafOptions {
            task: format!(
                "{}\n\nResume the existing parked assignment for Chainlink issue #{}. Preserve the current branch and worktree; do not create a new owner or PR until the task is complete.",
                req.task.trim(),
                req.blocked_issue_id
            ),
            branch_name: owner.slug.to_string(),
            role: Some(crate::domain::Role::new(
                role_route
                    .as_ref()
                    .map(|route| route.role.clone())
                    .unwrap_or_else(|| "dev".to_string()),
            )),
            agent_type: desired_agent_type,
            claude_flags: ClaudeSpawnFlags::default(),
            standalone_repo: false,
            allowed_dirs: Vec::new(),
            start_point: None,
            base_branch: Some(owner.parent_branch.to_string()),
            expected_agent_name: Some(owner.agent_name.clone()),
            invocation_pr_number: None,
            recovery_lineage: Some(RecoveryInvocationLineage {
                prior_invocation_id: invocation.invocation_id.clone(),
                invocation_generation: next_generation,
                recovery_round: next_recovery_round,
                authorization_source: RecoveryAuthorization::HumanApproved,
            }),
            model: desired_model.clone(),
            effort: desired_effort.clone(),
            role_route: role_route.clone(),
        };
        // The outer exit match records one classified terminal row for every
        // failure after the journal; preflight already ran before the journal
        // was written, so it must not append a second generic row here.
        let result = self
            .service
            .spawn_leaf_subtree_with_intent_from_worktree(
                &options,
                &ctx.birth_branch,
                Some(&intent_id),
                &ctx.working_dir,
            )
            .await
            .effect_err_preserve("agent")?;
        let fresh_invocation = read_invocation(owner_dir)
            .await
            .effect_err("agent")?
            .ok_or_else(|| {
                EffectError::invalid_input("blocked resume did not persist a fresh invocation")
            })?;
        if fresh_invocation.invocation_id == invocation.invocation_id || !fresh_invocation.is_live()
        {
            return Err(EffectError::invalid_input(
                "blocked resume did not start a fresh live invocation",
            ));
        }
        if fresh_invocation.prior_invocation_id.as_deref()
            != Some(invocation.invocation_id.as_str())
            || fresh_invocation.generation != next_generation
            || fresh_invocation.trigger
                != crate::services::agent_control::InvocationTrigger::ResumeBlocked
            || fresh_invocation.runtime != desired_agent_type
            || fresh_invocation.model.as_deref() != desired_model.as_deref()
            || fresh_invocation.effort.as_deref() != desired_effort.as_deref()
            || fresh_invocation.role_route != role_route
            || fresh_invocation.branch.as_deref() != Some(req.expected_branch.as_str())
            || fresh_invocation.worktree.as_deref()
                != Some(owner.working_dir.to_string_lossy().as_ref())
        {
            return Err(EffectError::invalid_input(
                "blocked resume invocation does not match the configured route or preserved owner coordinates",
            ));
        }
        let updated_owner = self
            .ctx
            .agent_resolver()
            .get(&owner.agent_name)
            .await
            .ok_or_else(|| {
                EffectError::invalid_input("blocked resume did not persist current owner metadata")
            })?;
        if updated_owner.agent_type != desired_agent_type
            || updated_owner.model.as_deref() != desired_model.as_deref()
            || updated_owner.effort.as_deref() != desired_effort.as_deref()
            || updated_owner.birth_branch != owner.birth_branch
            || updated_owner.parent_branch != owner.parent_branch
            || updated_owner.working_dir != owner.working_dir
            || updated_owner.slice_id != owner.slice_id
            || updated_owner.ledger_owned != owner.ledger_owned
        {
            return Err(EffectError::invalid_input(
                "blocked resume changed the configured runtime without preserving the logical owner binding",
            ));
        }
        let target_alive = self.service.routing_liveness(owner_dir).await == Some(true);
        if !target_alive {
            return Err(EffectError::invalid_input(
                "blocked resume target was not live at readiness confirmation",
            ));
        }
        // Inert unless a compiled acceptance opts in. The successor window and
        // its routing record exist here, but the launch row has not been
        // written yet, so a kill at this exact boundary proves that a restart
        // re-drives the pending journal without creating a duplicate owner.
        crate::e2e_interrupt::interrupt_at("blocked_resume_window_before_launch_row", &intent_id);
        let mut agent_info = leaf_subtree_result_to_proto(owner.slug.as_str(), &result)?;
        agent_info.alive = true;
        agent_info.is_alive = true;
        let invocation_handoff = invocation_handoff_to_proto(
            &fresh_invocation,
            &result.branch_name,
            true,
            true,
            "started",
        );
        if let Some(log) = self.ctx.event_log() {
            record_blocked_resume_launch(
                log,
                ctx.agent_name.as_ref(),
                owner,
                &fresh_invocation,
                &intent_id,
                req.expected_branch.as_str(),
            )?;
        }
        if let Some(log) = self.ctx.event_log() {
            let _ = log.append(
                "agent.resumed",
                ctx.agent_name.as_ref(),
                &serde_json::json!({
                    "child_agent": owner.agent_name,
                    "agent_type": desired_agent_type.suffix(),
                    "model": fresh_invocation.model,
                    "effort": fresh_invocation.effort,
                    "branch": owner.birth_branch,
                    "spawn_type": "resume_blocked",
                    "chainlink_issue_id": req.blocked_issue_id,
                    "intent_id": intent_id,
                    "previous_invocation_id": invocation.invocation_id,
                    "invocation_id": fresh_invocation.invocation_id,
                    "generation": fresh_invocation.generation,
                    "worktree_fingerprint": fingerprint,
                    "same_owner": true,
                }),
            );
        }
        // The compiled interruption acceptance stops the real server after the
        // successor is launched and its launch row is durable, but before the
        // controller can observe and adopt it.
        crate::e2e_interrupt::interrupt_at("launch_before_adoption", &intent_id);
        Ok(SpawnLeafSubtreeResponse {
            agent: Some(agent_info),
            invocation: Some(invocation_handoff),
        })
        }
        .await;

        match outcome {
            Ok(response) => {
                journal.phase = BLOCKED_RESUME_PHASE_LAUNCHED.to_string();
                journal.updated_at = unix_now_secs();
                if let Err(error) = write_blocked_resume_journal(owner_dir, &journal).await {
                    warn!(
                        intent_id = %intent_id,
                        owner = %owner.agent_name,
                        %error,
                        "blocked resume launched but its journal could not be completed; a restart reconciler will adopt the live successor"
                    );
                }
                Ok(response)
            }
            Err(error)
                if crate::services::agent_control::dispatch_precondition_is_transient(
                    &error.to_string(),
                ) =>
            {
                // init --continue is still reconciling the control plane. A
                // dispatch made by the durable journal re-drive is refused
                // until that handoff commits; this is a transient startup
                // ordering, not a launch failure. Leave the journal pending so
                // the next recovery tick re-drives it after init releases the
                // fence. No terminal row is written and nothing is relaunched
                // by this decision.
                journal.updated_at = unix_now_secs();
                if let Err(write_error) = write_blocked_resume_journal(owner_dir, &journal).await {
                    warn!(
                        intent_id = %intent_id,
                        owner = %owner.agent_name,
                        %write_error,
                        "blocked resume deferral journal could not be refreshed; it stays pending for the next tick"
                    );
                }
                info!(
                    intent_id = %intent_id,
                    owner = %owner.agent_name,
                    %error,
                    "blocked resume deferred until init reconciles the controller startup handoff"
                );
                Err(error)
            }
            Err(error) => {
                journal.phase = BLOCKED_RESUME_PHASE_FAILED.to_string();
                journal.updated_at = unix_now_secs();
                if let Err(write_error) = write_blocked_resume_journal(owner_dir, &journal).await {
                    error!(
                        intent_id = %intent_id,
                        owner = %owner.agent_name,
                        %write_error,
                        "blocked resume failure journal could not be completed; the terminal failure row is still written"
                    );
                }
                append_blocked_resume_failed(
                    &self.ctx,
                    ctx.agent_name.as_ref(),
                    owner.agent_name.as_str(),
                    owner.slice_id.as_deref().unwrap_or(owner.slug.as_str()),
                    &intent_id,
                    &transition_id,
                    &error,
                );
                Err(error)
            }
        }
    }

    async fn adopt_blocked_resume_successor(
        &self,
        adoption: BlockedResumeAdoption<'_>,
    ) -> EffectResult<SpawnLeafSubtreeResponse> {
        let BlockedResumeAdoption {
            owner,
            owner_dir,
            request: req,
            invocation,
            route,
            role_route,
            intent_id,
            context: ctx,
        } = adoption;
        let desired_agent_type = route.agent_type;
        let desired_model = route.model.as_deref();
        let desired_effort = route.effort.as_deref();
        let linked =
            invocation.prior_invocation_id.as_deref() == Some(req.expected_invocation_id.as_str());
        let route_matches = invocation.runtime == desired_agent_type
            && invocation.model.as_deref() == desired_model
            && invocation.effort.as_deref() == desired_effort
            && invocation.role_route.as_ref() == role_route;
        let execution_matches = invocation.is_live()
            && invocation.trigger
                == crate::services::agent_control::InvocationTrigger::ResumeBlocked
            && invocation.pr_number.is_none()
            && invocation.head_sha.is_none()
            && invocation.branch.as_deref() == Some(req.expected_branch.as_str())
            && invocation.worktree.as_deref() == Some(owner.working_dir.to_string_lossy().as_ref());
        if !linked || !route_matches || !execution_matches {
            return Err(EffectError::invalid_input(format!(
                "blocked resume response cannot be reconciled: current invocation {} is not the configured successor of {}",
                invocation.invocation_id, req.expected_invocation_id
            )));
        }
        if owner.birth_branch.as_str() != req.expected_branch {
            return Err(EffectError::invalid_input(
                "blocked resume successor has a conflicting owner branch",
            ));
        }
        let persisted_intent = fs::read_to_string(owner_dir.join("dispatch_intent"))
            .await
            .map_err(|error| {
                EffectError::invalid_input(format!(
                    "blocked resume successor intent is unavailable: {error}"
                ))
            })?;
        if persisted_intent.trim() != intent_id {
            return Err(EffectError::invalid_input(
                "blocked resume successor is not bound to this durable dispatch intent",
            ));
        }
        let worktree = resolve_owner_worktree(self.ctx.project_dir(), owner)?;
        let actual_branch = git_current_branch(&worktree).await?;
        if actual_branch != req.expected_branch {
            return Err(EffectError::invalid_input(format!(
                "blocked resume successor worktree branch changed: expected {}, found {}",
                req.expected_branch, actual_branch
            )));
        }
        let routing = crate::domain::RoutingInfo::read_from_dir(owner_dir)
            .await
            .map_err(|error| {
                EffectError::invalid_input(format!(
                    "blocked resume successor routing is unavailable: {error}"
                ))
            })?;
        if !routing.has_ownership_proof()
            || routing.owner_agent_id.as_deref() != Some(owner.agent_name.as_str())
            || routing.owner_invocation_id.as_deref() != Some(invocation.invocation_id.as_str())
            || routing.owner_generation != Some(invocation.generation)
        {
            return Err(EffectError::invalid_input(
                "blocked resume successor routing ownership is incomplete or conflicting",
            ));
        }
        if self.service.routing_liveness(owner_dir).await != Some(true) {
            return Err(EffectError::invalid_input(
                "blocked resume successor target is not authoritatively live",
            ));
        }
        self.reconcile_owner_runtime_metadata(
            owner,
            desired_agent_type,
            desired_model,
            desired_effort,
        )
        .await?;

        let result = crate::services::agent_control::SpawnResult {
            agent_dir: owner_dir.to_path_buf(),
            worktree_path: worktree,
            branch_name: req.expected_branch.clone(),
            agent_name: owner.agent_name.clone(),
            issue_title: owner.slug.to_string(),
            agent_type: desired_agent_type,
            pane_id: invocation
                .routing
                .window_id
                .as_ref()
                .map(ToString::to_string),
        };
        let mut agent_info = leaf_subtree_result_to_proto(owner.slug.as_str(), &result)?;
        agent_info.alive = true;
        agent_info.is_alive = true;
        self.register_child_supervisor(agent_info.id.as_str(), ctx)
            .await;
        let invocation_handoff = invocation_handoff_to_proto(
            invocation,
            &result.branch_name,
            false,
            true,
            "adopted_after_response_loss",
        );
        if let Some(log) = self.ctx.event_log() {
            record_blocked_resume_launch(
                log,
                ctx.agent_name.as_ref(),
                owner,
                invocation,
                intent_id,
                req.expected_branch.as_str(),
            )?;
        }
        record_blocked_resume_adoption_receipt(owner_dir, &invocation.invocation_id, intent_id)
            .await?;
        // The compiled interruption acceptance stops the real server after the
        // already-launched successor is durably adopted, but before the
        // controller observes the adoption response.
        crate::e2e_interrupt::interrupt_at("adoption_before_response", intent_id);
        Ok(SpawnLeafSubtreeResponse {
            agent: Some(agent_info),
            invocation: Some(invocation_handoff),
        })
    }

    /// Complete blocked-leaf resumes whose server died mid-handler.
    ///
    /// The journal is the durable progress marker: a pending entry means the
    /// route transition may already exist with no launch and no terminal row.
    /// Each tick re-drives the same idempotent resume, so an already-launched
    /// successor is adopted and a launch that never happened fails closed with
    /// a classified terminal row. Returns the number of journals processed.
    pub async fn reconcile_blocked_resume_journals(&self) -> Result<usize, String> {
        let agents_dir = self.ctx.project_dir().join(".exo/agents");
        let mut entries = match fs::read_dir(&agents_dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
            Err(error) => {
                return Err(format!(
                    "cannot inspect blocked resume journals in {}: {error}",
                    agents_dir.display()
                ))
            }
        };
        let now = unix_now_secs();
        let pid = std::process::id();
        let mut processed = 0;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| format!("cannot read blocked resume journal entry: {error}"))?
        {
            let owner_dir = entry.path();
            if !entry
                .file_type()
                .await
                .map_err(|error| format!("cannot inspect {}: {error}", owner_dir.display()))?
                .is_dir()
            {
                continue;
            }
            let mut journal = match read_blocked_resume_journal(&owner_dir).await {
                Some(journal) => journal,
                None => continue,
            };
            if journal.phase != BLOCKED_RESUME_PHASE_PENDING {
                continue;
            }
            if journal.owner_pid == pid
                && now.saturating_sub(journal.updated_at) < BLOCKED_RESUME_IN_FLIGHT_WINDOW_SECS
            {
                continue;
            }
            let caller = AgentName::try_from_str(&journal.caller_agent).map_err(|error| {
                format!(
                    "blocked resume journal {} has an invalid caller: {error}",
                    journal.intent_id
                )
            })?;
            let birth_branch =
                BirthBranch::try_from_str(&journal.birth_branch).map_err(|error| {
                    format!(
                        "blocked resume journal {} has an invalid birth branch: {error}",
                        journal.intent_id
                    )
                })?;
            let context = crate::effects::EffectContext {
                agent_name: caller,
                birth_branch,
                working_dir: PathBuf::from(&journal.working_dir),
            };
            let outcome = self
                .resume_blocked_leaf_durable(&journal.request.clone().into_request(), &context)
                .await;
            processed += 1;
            match outcome {
                Ok(_) => {
                    journal.phase = BLOCKED_RESUME_PHASE_LAUNCHED.to_string();
                    journal.updated_at = unix_now_secs();
                    if let Err(error) = write_blocked_resume_journal(&owner_dir, &journal).await {
                        warn!(
                            intent_id = %journal.intent_id,
                            %error,
                            "recovered blocked resume launched but its journal could not be completed"
                        );
                    }
                }
                Err(error)
                    if crate::services::agent_control::dispatch_precondition_is_transient(
                        &error.to_string(),
                    ) =>
                {
                    // The durable journal is still valid; init is reconciling
                    // its startup handoff. Keep it pending so a later tick can
                    // re-drive it after the fence releases.
                    journal.updated_at = unix_now_secs();
                    if let Err(write_error) =
                        write_blocked_resume_journal(&owner_dir, &journal).await
                    {
                        warn!(
                            intent_id = %journal.intent_id,
                            %write_error,
                            "recovered blocked resume deferral journal could not be refreshed; it stays pending"
                        );
                    }
                    info!(
                        intent_id = %journal.intent_id,
                        %error,
                        "recovered blocked resume deferred until init reconciles the controller startup handoff"
                    );
                }
                Err(error) => {
                    journal.phase = BLOCKED_RESUME_PHASE_FAILED.to_string();
                    journal.updated_at = unix_now_secs();
                    if let Err(write_error) =
                        write_blocked_resume_journal(&owner_dir, &journal).await
                    {
                        error!(
                            intent_id = %journal.intent_id,
                            %write_error,
                            "recovered blocked resume failure journal could not be completed"
                        );
                    }
                    append_blocked_resume_failed(
                        &self.ctx,
                        context.agent_name.as_ref(),
                        &journal.owner_agent,
                        "",
                        &journal.intent_id,
                        &journal.transition_id,
                        &error,
                    );
                }
            }
        }
        Ok(processed)
    }

    async fn reconcile_owner_runtime_metadata(
        &self,
        owner: &AgentIdentityRecord,
        agent_type: ServiceAgentType,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> EffectResult<()> {
        let mut updated = owner.clone();
        updated.agent_type = agent_type;
        updated.model = model.map(str::to_owned);
        updated.effort = effort.map(str::to_owned);
        if owner.agent_type != agent_type
            || owner.model.as_deref() != model
            || owner.effort.as_deref() != effort
        {
            self.ctx
                .agent_resolver()
                .register(updated)
                .await
                .map_err(|error| {
                    EffectError::invalid_input(format!(
                        "configured runtime ownership could not be reconciled: {error}"
                    ))
                })?;
        }
        verify_owner_runtime_metadata(
            self.ctx.project_dir(),
            self.ctx.agent_resolver(),
            owner,
            &ConfiguredRuntimeRoute {
                agent_type,
                model: model.map(str::to_owned),
                effort: effort.map(str::to_owned),
            },
        )
        .await
    }

    async fn reject_orphan_pr_spawn(&self, req: &SpawnLeafSubtreeRequest) -> EffectResult<()> {
        let Some(pr_number) = referenced_pr_number(&req.task) else {
            return Ok(());
        };
        let Some(forgejo) = self.ctx.forgejo_client() else {
            return Ok(());
        };
        let repo_info = crate::services::repo::get_repo_info(self.ctx.project_dir())
            .await
            .effect_err("agent")?;
        let pr = forgejo
            .get_pull_request(&repo_info.owner, &repo_info.repo, PRNumber::new(pr_number))
            .await
            .effect_err("agent")?;
        if pr.merged || !pr.state.eq_ignore_ascii_case("open") {
            return Ok(());
        }

        let owners = self
            .ctx
            .agent_resolver()
            .all()
            .await
            .into_iter()
            .filter(|record| {
                record.topology == Topology::WorktreePerAgent
                    && record.birth_branch.as_str() == pr.head_ref.as_str()
            })
            .collect::<Vec<_>>();
        match owners.as_slice() {
            [] => Ok(()),
            [owner] => Err(EffectError::invalid_input(format!(
                "task references open PR #{pr_number} owned by {}; call resume_pr instead of spawning {}",
                owner.agent_name, req.branch_name
            ))),
            _ => Err(EffectError::invalid_input(format!(
                "task references open PR #{pr_number} with multiple persisted owners; call resume_pr instead of spawn_leaf"
            ))),
        }
    }
}

fn ensure_open_unmerged_pr(pr: &ForgejoPullRequest, pr_number: u64) -> EffectResult<()> {
    if pr.merged || !pr.state.eq_ignore_ascii_case("open") {
        return Err(EffectError::invalid_input(format!(
            "PR #{pr_number} is not open and unmerged; use replace_close_pr for a closed PR"
        )));
    }
    Ok(())
}

fn validate_resume_request(req: &SpawnLeafSubtreeRequest) -> EffectResult<()> {
    if req.resume_pr_number == 0 {
        return Err(EffectError::invalid_input(
            "resume_pr_number is required for a PR resume",
        ));
    }
    if req.expected_head_sha.trim().is_empty() {
        return Err(EffectError::invalid_input(
            "expected_head_sha is required for a PR resume",
        ));
    }
    if !req.branch_name.trim().is_empty() {
        return Err(EffectError::invalid_input(
            "resume_pr resolves the owning branch; branch_name must be omitted",
        ));
    }
    if !req.role.trim().is_empty()
        || req.agent_type() != AgentType::Unspecified
        || !req.permission_mode.trim().is_empty()
        || !req.allowed_tools.is_empty()
        || !req.disallowed_tools.is_empty()
        || !req.model.trim().is_empty()
        || req.standalone_repo
        || !req.allowed_dirs.is_empty()
    {
        return Err(EffectError::invalid_input(
            "resume_pr accepts only pr_number, expected_head_sha, and task; the host resolves all agent identity",
        ));
    }
    if req.task.trim().is_empty() {
        return Err(EffectError::invalid_input(
            "task is required for a PR resume",
        ));
    }
    Ok(())
}

fn blocked_resume_launch_payload(
    owner: &AgentIdentityRecord,
    invocation: &InvocationRecord,
    intent_id: &str,
    branch: &str,
) -> serde_json::Value {
    serde_json::json!({
        "child_agent": owner.agent_name,
        "agent_type": invocation.runtime.suffix(),
        "spawn_type": "resume_blocked",
        "branch": branch,
        "model": invocation.model,
        "effort": invocation.effort,
        "topology": "worktree_per_agent",
        "intent_id": intent_id,
        "invocation_id": invocation.invocation_id,
    })
}

/// Record the authoritative launch row a blocked-leaf resume owes its controller.
///
/// The dispatch lifecycle confirms an accepted spawn from this exact row. A
/// resumed worker is a fresh invocation on the same owner, so it needs the same
/// ``agent.spawned`` confirmation as a first launch; ``agent.resumed`` remains
/// the human-facing resume audit. Repeated adoption of an already-recorded
/// successor must not append a second row.
///
/// A ledger that cannot be read cannot prove the row is absent, and a failed
/// append leaves the controller without its confirmation, so both fail the
/// resume instead of silently continuing.
fn record_blocked_resume_launch(
    log: &crate::services::EventLog,
    caller: &str,
    owner: &AgentIdentityRecord,
    invocation: &InvocationRecord,
    intent_id: &str,
    branch: &str,
) -> EffectResult<()> {
    let records = log.ledger().read_events().map_err(|error| {
        error!(
            child = %owner.agent_name,
            intent_id,
            invocation_id = %invocation.invocation_id,
            %error,
            "blocked-resume launch ledger read failed; refusing to append another launch row"
        );
        EffectError::custom(
            "event_log_error",
            format!("blocked-resume launch ledger is unreadable: {error}"),
        )
    })?;
    let already_recorded = records.iter().any(|record| {
        record.event.event_type == "agent.spawned"
            && record
                .event
                .data
                .get("invocation_id")
                .and_then(|value| value.as_str())
                == Some(invocation.invocation_id.as_str())
            && record
                .event
                .data
                .get("intent_id")
                .and_then(|value| value.as_str())
                == Some(intent_id)
    });
    if already_recorded {
        return Ok(());
    }
    log.append(
        "agent.spawned",
        caller,
        &blocked_resume_launch_payload(owner, invocation, intent_id, branch),
    )
    .map_err(|error| {
        error!(
            child = %owner.agent_name,
            intent_id,
            invocation_id = %invocation.invocation_id,
            %error,
            "blocked-resume launch confirmation could not be recorded"
        );
        EffectError::custom(
            "event_log_error",
            format!("blocked-resume launch confirmation could not be recorded: {error}"),
        )
    })?;
    Ok(())
}

/// Persist the response-loss adoption receipt for an already-launched successor.
///
/// The write must be durable before the adoption response, so a genuine write
/// failure still fails the resume. A second dispatch intent adopting the same
/// successor is recorded inside the receipt instead of becoming an
/// `invalid_input` refusal, because the receipt is host audit evidence only.
async fn record_blocked_resume_adoption_receipt(
    owner_dir: &Path,
    invocation_id: &str,
    intent_id: &str,
) -> EffectResult<()> {
    crate::services::agent_control::invocation::record_blocked_resume_adoption(
        owner_dir,
        invocation_id,
        intent_id,
    )
    .await
    .map(|_| ())
    .map_err(|error| {
        EffectError::invalid_input(format!(
            "blocked resume adoption receipt could not be recorded: {error}"
        ))
    })
}

fn validate_blocked_resume_request(req: &SpawnLeafSubtreeRequest) -> EffectResult<()> {
    if req.blocked_issue_id == 0 {
        return Err(EffectError::invalid_input(
            "blocked_issue_id is required for a parked-leaf resume",
        ));
    }
    for (name, value) in [
        ("expected_invocation_id", req.expected_invocation_id.trim()),
        ("expected_branch", req.expected_branch.trim()),
        (
            "expected_worktree_fingerprint",
            req.expected_worktree_fingerprint.trim(),
        ),
        ("task", req.task.trim()),
    ] {
        if value.is_empty() {
            return Err(EffectError::invalid_input(format!("{name} is required")));
        }
    }
    if !req.human_approved {
        return Err(EffectError::invalid_input(
            "human_approved must be true before resuming a parked leaf",
        ));
    }
    if req.resume_pr_number != 0 || !req.expected_head_sha.trim().is_empty() {
        return Err(EffectError::invalid_input(
            "a parked-leaf resume cannot include PR resume fields",
        ));
    }
    if !req.intent_id.trim().is_empty() {
        return Err(EffectError::invalid_input(
            "parked-leaf resume intent is host-owned and must be omitted",
        ));
    }
    if !req.branch_name.trim().is_empty()
        || !req.role.trim().is_empty()
        || req.agent_type() != AgentType::Unspecified
        || !req.permission_mode.trim().is_empty()
        || !req.allowed_tools.is_empty()
        || !req.disallowed_tools.is_empty()
        || !req.model.trim().is_empty()
        || req.standalone_repo
        || !req.allowed_dirs.is_empty()
    {
        return Err(EffectError::invalid_input(
            "parked-leaf resume accepts only issue, identity proofs, task, and approval",
        ));
    }
    Ok(())
}

fn resolve_owner_worktree(
    project_dir: &Path,
    owner: &AgentIdentityRecord,
) -> EffectResult<PathBuf> {
    let path = if owner.working_dir.is_absolute() {
        owner.working_dir.clone()
    } else {
        project_dir.join(&owner.working_dir)
    };
    if !path.starts_with(project_dir) {
        return Err(EffectError::invalid_input(
            "blocked owner worktree is outside the project",
        ));
    }
    if !path.is_dir() {
        return Err(EffectError::invalid_input(format!(
            "blocked owner worktree does not exist: {}",
            path.display()
        )));
    }
    Ok(path)
}

async fn git_current_branch(worktree: &Path) -> EffectResult<String> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(worktree)
        .output()
        .await
        .map_err(|error| {
            EffectError::invalid_input(format!("failed to inspect worktree branch: {error}"))
        })?;
    if !output.status.success() {
        return Err(EffectError::invalid_input(
            "git could not determine the blocked worktree branch",
        ));
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() {
        return Err(EffectError::invalid_input(
            "blocked worktree is detached; refusing resume",
        ));
    }
    Ok(branch)
}

async fn worktree_fingerprint(worktree: &Path) -> EffectResult<String> {
    let output = Command::new("git")
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(worktree)
        .output()
        .await
        .map_err(|error| {
            EffectError::invalid_input(format!("failed to inspect worktree state: {error}"))
        })?;
    if !output.status.success() {
        return Err(EffectError::invalid_input(
            "git could not determine the blocked worktree fingerprint",
        ));
    }
    Ok(format!("sha256:{:x}", Sha256::digest(&output.stdout)))
}

fn resume_reconciliation_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

const BLOCKED_RESUME_JOURNAL_SCHEMA: u32 = 1;
const BLOCKED_RESUME_JOURNAL_FILE: &str = "blocked_resume_journal.json";
const BLOCKED_RESUME_PHASE_PENDING: &str = "pending";
const BLOCKED_RESUME_PHASE_LAUNCHED: &str = "launched";
const BLOCKED_RESUME_PHASE_FAILED: &str = "failed";
/// A pending journal owned by this live process is an in-flight handler. After
/// this window even the same process treats it as abandoned, so a panic cannot
/// park a resume forever without a restart.
const BLOCKED_RESUME_IN_FLIGHT_WINDOW_SECS: u64 = 900;

/// Durable progress for one blocked-leaf resume.
///
/// The journal is written before the route transition and is only ever moved
/// forward (`pending` -> `launched` | `failed`). It is progress evidence, not a
/// historical lifecycle record: the append-only ledger and the invocation
/// history are never rewritten.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockedResumeJournal {
    schema_version: u32,
    intent_id: String,
    transition_id: String,
    owner_agent: String,
    caller_agent: String,
    birth_branch: String,
    working_dir: String,
    phase: String,
    owner_pid: u32,
    updated_at: u64,
    request: BlockedResumeJournalRequest,
}

/// JSON-safe projection of the blocked-resume request.
///
/// Effect messages are protobuf-only, so the journal stores the validated
/// fields it needs to re-drive the same resume instead of the whole message.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockedResumeJournalRequest {
    task: String,
    blocked_issue_id: u64,
    expected_invocation_id: String,
    expected_branch: String,
    expected_worktree_fingerprint: String,
    human_approved: bool,
    intent_id: String,
    resume_pr_number: u64,
    expected_head_sha: String,
    role_route: Option<BlockedResumeJournalRoleRoute>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlockedResumeJournalRoleRoute {
    role: String,
    harness: String,
    agent_type: i32,
    model: String,
    effort: String,
    configuration_fingerprint: String,
    policy_fingerprint: String,
    manifest_digest: String,
    route_fingerprint: String,
    dispatch_intent_id: String,
    scope_id: String,
}

impl BlockedResumeJournalRequest {
    fn from_request(request: &SpawnLeafSubtreeRequest) -> Self {
        Self {
            task: request.task.clone(),
            blocked_issue_id: request.blocked_issue_id,
            expected_invocation_id: request.expected_invocation_id.clone(),
            expected_branch: request.expected_branch.clone(),
            expected_worktree_fingerprint: request.expected_worktree_fingerprint.clone(),
            human_approved: request.human_approved,
            intent_id: request.intent_id.clone(),
            resume_pr_number: request.resume_pr_number,
            expected_head_sha: request.expected_head_sha.clone(),
            role_route: request
                .role_route
                .as_ref()
                .map(|route| BlockedResumeJournalRoleRoute {
                    role: route.role.clone(),
                    harness: route.harness.clone(),
                    agent_type: route.agent_type,
                    model: route.model.clone(),
                    effort: route.effort.clone(),
                    configuration_fingerprint: route.configuration_fingerprint.clone(),
                    policy_fingerprint: route.policy_fingerprint.clone(),
                    manifest_digest: route.manifest_digest.clone(),
                    route_fingerprint: route.route_fingerprint.clone(),
                    dispatch_intent_id: route.dispatch_intent_id.clone(),
                    scope_id: route.scope_id.clone(),
                }),
        }
    }

    fn into_request(self) -> SpawnLeafSubtreeRequest {
        SpawnLeafSubtreeRequest {
            task: self.task,
            blocked_issue_id: self.blocked_issue_id,
            expected_invocation_id: self.expected_invocation_id,
            expected_branch: self.expected_branch,
            expected_worktree_fingerprint: self.expected_worktree_fingerprint,
            human_approved: self.human_approved,
            intent_id: self.intent_id,
            resume_pr_number: self.resume_pr_number,
            expected_head_sha: self.expected_head_sha,
            role_route: self.role_route.map(|route| RoleRoute {
                role: route.role,
                harness: route.harness,
                agent_type: route.agent_type,
                model: route.model,
                effort: route.effort,
                configuration_fingerprint: route.configuration_fingerprint,
                policy_fingerprint: route.policy_fingerprint,
                manifest_digest: route.manifest_digest,
                route_fingerprint: route.route_fingerprint,
                dispatch_intent_id: route.dispatch_intent_id,
                scope_id: route.scope_id,
            }),
            ..Default::default()
        }
    }
}

fn blocked_resume_journal_path(owner_dir: &Path) -> PathBuf {
    owner_dir.join(BLOCKED_RESUME_JOURNAL_FILE)
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

async fn write_blocked_resume_journal(
    owner_dir: &Path,
    journal: &BlockedResumeJournal,
) -> EffectResult<()> {
    use tokio::io::AsyncWriteExt;

    let path = blocked_resume_journal_path(owner_dir);
    let temporary = owner_dir.join(format!(
        ".{BLOCKED_RESUME_JOURNAL_FILE}.{}.tmp",
        std::process::id()
    ));
    let bytes = serde_json::to_vec_pretty(journal).map_err(|error| {
        EffectError::custom(
            "blocked_resume_journal_error",
            format!("blocked resume journal could not be encoded: {error}"),
        )
    })?;
    let mut file = fs::File::create(&temporary).await.map_err(|error| {
        EffectError::custom(
            "blocked_resume_journal_error",
            format!("blocked resume journal could not be created: {error}"),
        )
    })?;
    file.write_all(&bytes).await.map_err(|error| {
        EffectError::custom(
            "blocked_resume_journal_error",
            format!("blocked resume journal could not be written: {error}"),
        )
    })?;
    file.sync_all().await.map_err(|error| {
        EffectError::custom(
            "blocked_resume_journal_error",
            format!("blocked resume journal could not be flushed: {error}"),
        )
    })?;
    drop(file);
    fs::rename(&temporary, &path).await.map_err(|error| {
        EffectError::custom(
            "blocked_resume_journal_error",
            format!("blocked resume journal could not be published: {error}"),
        )
    })
}

async fn read_blocked_resume_journal(owner_dir: &Path) -> Option<BlockedResumeJournal> {
    let path = blocked_resume_journal_path(owner_dir);
    let bytes = match fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(path = %path.display(), %error, "blocked resume journal is unreadable");
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(journal) => Some(journal),
        Err(error) => {
            warn!(path = %path.display(), %error, "blocked resume journal is malformed");
            None
        }
    }
}

fn blocked_resume_intent_id(
    owner: &AgentIdentityRecord,
    issue_id: u64,
    prior_invocation_id: &str,
    branch: &str,
    fingerprint: &str,
) -> String {
    let input = format!(
        "blocked-resume-v1\0{}\0{issue_id}\0{prior_invocation_id}\0{branch}\0{}\0{fingerprint}",
        owner.agent_name,
        owner.working_dir.display()
    );
    format!("blocked-resume:{:x}", Sha256::digest(input.as_bytes()))
}

fn configured_route_transition_id(
    intent_id: &str,
    agent_type: ServiceAgentType,
    model: Option<&str>,
    effort: Option<&str>,
) -> String {
    let input = format!(
        "configured-route-v1\0{intent_id}\0{}\0{}\0{}",
        agent_type.suffix(),
        model.unwrap_or_default(),
        effort.unwrap_or_default()
    );
    format!("runtime-route:{:x}", Sha256::digest(input.as_bytes()))
}

fn configured_route_changed(
    invocation: &InvocationRecord,
    owner: &AgentIdentityRecord,
    agent_type: ServiceAgentType,
    model: Option<&str>,
    effort: Option<&str>,
) -> bool {
    invocation.runtime != agent_type
        || invocation.model.as_deref() != model
        || invocation.effort.as_deref() != effort
        || owner.agent_type != agent_type
        || owner.model.as_deref() != model
        || owner.effort.as_deref() != effort
}

struct ResumePrIntentBinding<'a> {
    intent_id: &'a str,
    owner: &'a AgentIdentityRecord,
    requested_task: &'a str,
    prior_invocation_id: &'a str,
    prior_generation: u64,
    pr_number: u64,
    head_sha: &'a str,
    head_branch: &'a str,
    base_branch: &'a str,
    worktree: &'a Path,
    route: &'a ConfiguredRuntimeRoute,
}

fn resume_pr_intent_data(
    binding: &ResumePrIntentBinding<'_>,
    fingerprint: &str,
) -> serde_json::Value {
    serde_json::json!({
        "intent_id": binding.intent_id,
        "owner_agent_id": binding.owner.agent_name,
        "slice_id": binding.owner.slice_id,
        "requested_task": binding.requested_task,
        "prior_invocation_id": binding.prior_invocation_id,
        "prior_generation": binding.prior_generation,
        "pr_number": binding.pr_number,
        "head_sha": binding.head_sha,
        "head_branch": binding.head_branch,
        "base_branch": binding.base_branch,
        "worktree": binding.worktree.to_string_lossy(),
        "worktree_fingerprint": fingerprint,
        "configured_harness": binding.route.agent_type.suffix(),
        "configured_model": binding.route.model,
        "configured_effort": binding.route.effort,
        "authorization_source": "accepted_operator_role_configuration",
    })
}

fn record_resume_pr_intent(
    log: &crate::services::EventLog,
    actor: &str,
    data: &serde_json::Value,
) -> EffectResult<()> {
    const EVENT_TYPE: &str = "agent.resume_pr.intent";
    let intent_id = data["intent_id"].as_str().ok_or_else(|| {
        EffectError::invalid_input("PR resume intent record is missing its intent ID")
    })?;
    let matches = log
        .ledger()
        .read_events()
        .effect_err("agent")?
        .into_iter()
        .filter(|record| {
            record.event.event_type == EVENT_TYPE
                && record.event.data["intent_id"].as_str() == Some(intent_id)
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [record] if record.event.data == *data => return Ok(()),
        [] => {}
        _ => {
            return Err(EffectError::invalid_input(format!(
                "PR resume intent {intent_id} already has conflicting durable coordinates"
            )));
        }
    }
    log.append(EVENT_TYPE, actor, data).map_err(|error| {
        EffectError::custom("agent_resume_pr_intent_write_failed", error.to_string())
    })?;
    Ok(())
}

async fn read_resume_pr_intent_id(
    req: &SpawnLeafSubtreeRequest,
    owner_dir: &Path,
    invocation: &InvocationRecord,
) -> EffectResult<String> {
    let intent_id = fs::read_to_string(owner_dir.join("dispatch_intent"))
        .await
        .map_err(|error| {
            EffectError::invalid_input(format!(
                "PR #{} live successor has no durable dispatch intent: {error}",
                req.resume_pr_number
            ))
        })?
        .trim()
        .to_string();
    if intent_id.is_empty()
        || (!req.intent_id.trim().is_empty() && req.intent_id.trim() != intent_id)
    {
        return Err(EffectError::invalid_input(format!(
            "PR #{} live successor dispatch intent does not match this resume request",
            req.resume_pr_number
        )));
    }
    if invocation.generation < 2 {
        return Err(EffectError::invalid_input(
            "PR response-loss adoption requires a successor generation",
        ));
    }
    Ok(intent_id)
}

fn validate_resume_pr_intent_history(
    log: &crate::services::EventLog,
    invocation: &InvocationRecord,
    binding: &ResumePrIntentBinding<'_>,
) -> EffectResult<()> {
    let prior_id = invocation.prior_invocation_id.as_deref().ok_or_else(|| {
        EffectError::invalid_input("PR successor is missing its predecessor invocation")
    })?;
    if prior_id != binding.prior_invocation_id
        || invocation.generation.checked_sub(1) != Some(binding.prior_generation)
    {
        return Err(EffectError::invalid_input(
            "PR successor predecessor identity conflicts with its durable resume intent",
        ));
    }
    let events = log.ledger().read_events().effect_err("agent")?;
    let matching = events
        .iter()
        .filter(|record| {
            record.event.event_type == "agent.resume_pr.intent"
                && record.event.data["intent_id"].as_str() == Some(binding.intent_id)
        })
        .collect::<Vec<_>>();
    let [record] = matching.as_slice() else {
        return Err(EffectError::invalid_input(format!(
            "PR resume intent {} is missing or ambiguous in durable history",
            binding.intent_id
        )));
    };
    let data = &record.event.data;
    let fingerprint = data["worktree_fingerprint"].as_str().unwrap_or_default();
    let valid_fingerprint = fingerprint
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if !valid_fingerprint
        || data["owner_agent_id"].as_str() != Some(binding.owner.agent_name.as_str())
        || data["slice_id"].as_str() != binding.owner.slice_id.as_deref()
        || data["requested_task"].as_str() != Some(binding.requested_task)
        || data["prior_invocation_id"].as_str() != Some(prior_id)
        || data["prior_generation"].as_u64() != Some(binding.prior_generation)
        || data["pr_number"].as_u64() != Some(binding.pr_number)
        || data["head_sha"].as_str() != Some(binding.head_sha)
        || data["head_branch"].as_str() != Some(binding.head_branch)
        || data["base_branch"].as_str() != Some(binding.base_branch)
        || data["worktree"].as_str() != Some(binding.worktree.to_string_lossy().as_ref())
        || data["configured_harness"].as_str() != Some(binding.route.agent_type.suffix())
        || data["configured_model"].as_str() != binding.route.model.as_deref()
        || data["configured_effort"].as_str() != binding.route.effort.as_deref()
        || data["authorization_source"].as_str() != Some("accepted_operator_role_configuration")
        || invocation.recovery_round == 0
    {
        return Err(EffectError::invalid_input(format!(
            "PR resume intent {} does not prove the requested task, owner, predecessor, PR, head, branch, worktree, and configured route",
            binding.intent_id
        )));
    }
    Ok(())
}

fn validate_terminal_invocation_history(
    log: &crate::services::EventLog,
    owner: &AgentIdentityRecord,
    invocation_id: &str,
) -> EffectResult<()> {
    let found = log
        .ledger()
        .read_events()
        .effect_err("agent")?
        .iter()
        .any(|record| {
            record.event.event_type == "agent.invocation.finished"
                && record.event.agent_id.as_deref() == Some(owner.agent_name.as_str())
                && record.event.data["invocation_id"].as_str() == Some(invocation_id)
        });
    if !found {
        return Err(EffectError::invalid_input(format!(
            "PR successor predecessor {invocation_id} has no durable terminal lifecycle record"
        )));
    }
    Ok(())
}

async fn validate_resume_pr_publication(
    project_dir: &Path,
    owner: &AgentIdentityRecord,
    invocation: &InvocationRecord,
    pr_number: u64,
    head_branch: &str,
    base_branch: &str,
    head_sha: &str,
) -> EffectResult<()> {
    let publications = read_published_heads(project_dir).await.map_err(|error| {
        EffectError::invalid_input(format!(
            "PR #{pr_number} publication history is unavailable: {error}"
        ))
    })?;
    let matches = publications
        .iter()
        .filter(|publication| {
            publication.matches_current(pr_number, head_branch, base_branch, head_sha)
        })
        .collect::<Vec<_>>();
    let [publication] = matches.as_slice() else {
        return Err(EffectError::invalid_input(format!(
            "PR #{pr_number} exact published head is missing or ambiguous during response-loss adoption"
        )));
    };
    let prior_id = invocation
        .prior_invocation_id
        .as_deref()
        .unwrap_or_default();
    if publication.author_agent.as_deref() != Some(owner.agent_name.as_str())
        || publication.slice_id != owner.slice_id
        || !publication.invocation_succession.iter().any(|succession| {
            succession.from_invocation_id == prior_id
                && succession.to_invocation_id == invocation.invocation_id
        })
    {
        return Err(EffectError::invalid_input(format!(
            "PR #{pr_number} publication history does not authorize this exact owner successor"
        )));
    }
    crate::services::pr_registry::verify_publication_ownership(
        publication,
        Some(owner.agent_name.as_str()),
        Some(head_branch),
        Some(base_branch),
        owner.slice_id.as_deref(),
        Some(invocation.invocation_id.as_str()),
    )
    .map_err(|error| {
        EffectError::invalid_input(format!(
            "PR #{pr_number} publication successor is not verified: {error}"
        ))
    })
}

async fn verify_owner_runtime_metadata(
    project_dir: &Path,
    resolver: &crate::services::AgentResolver,
    owner: &AgentIdentityRecord,
    route: &ConfiguredRuntimeRoute,
) -> EffectResult<()> {
    let mut expected = owner.clone();
    expected.agent_type = route.agent_type;
    expected.model.clone_from(&route.model);
    expected.effort.clone_from(&route.effort);
    let registered = resolver.get(&owner.agent_name).await;
    if registered.as_ref() != Some(&expected) {
        return Err(EffectError::invalid_input(format!(
            "configured runtime owner {} was not persisted in the current resolver registry",
            owner.agent_name
        )));
    }
    let identity_path = project_dir
        .join(".exo/agents")
        .join(owner.agent_name.as_str())
        .join("identity.json");
    let contents = fs::read(&identity_path).await.map_err(|error| {
        EffectError::invalid_input(format!(
            "configured runtime owner {} identity is unavailable at {}: {error}",
            owner.agent_name,
            identity_path.display()
        ))
    })?;
    let persisted: AgentIdentityRecord = serde_json::from_slice(&contents).map_err(|error| {
        EffectError::invalid_input(format!(
            "configured runtime owner {} identity is malformed: {error}",
            owner.agent_name
        ))
    })?;
    if persisted != expected {
        return Err(EffectError::invalid_input(format!(
            "configured runtime owner {} disk identity conflicts with its verified invocation",
            owner.agent_name
        )));
    }
    Ok(())
}

fn invocation_has_terminal_outcome(invocation: &InvocationRecord) -> bool {
    invocation.ended_at.is_some()
        && matches!(
            invocation.status,
            InvocationStatus::Exited
                | InvocationStatus::Failed
                | InvocationStatus::Killed
                | InvocationStatus::TimedOut
        )
}

fn record_configured_route_transition(
    log: &crate::services::EventLog,
    actor: &str,
    transition_id: &str,
    data: &serde_json::Value,
) -> EffectResult<()> {
    let records = log.ledger().read_events().map_err(|error| {
        EffectError::invalid_input(format!("cannot verify runtime-route history: {error}"))
    })?;
    if let Some(existing) = records.iter().find(|record| {
        record.event.event_type == "agent.harness_switch"
            && record
                .event
                .data
                .get("transition_id")
                .and_then(serde_json::Value::as_str)
                == Some(transition_id)
    }) {
        if existing.event.data != *data {
            return Err(EffectError::invalid_input(
                "runtime-route transition identity conflicts with its durable audit record",
            ));
        }
        return Ok(());
    }
    log.append("agent.harness_switch", actor, data)
        .map_err(|error| {
            EffectError::invalid_input(format!("cannot persist runtime-route transition: {error}"))
        })?;
    Ok(())
}

fn record_dispatch_authorization_resolution(
    log: &crate::services::EventLog,
    caller: &AgentName,
    dispatch_intent_id: &str,
    route: &RoleRoute,
    resolution: &DispatchAuthorizationResolution,
) -> EffectResult<()> {
    let approval = resolution.supersession_approval.as_ref();
    let resolution_id = dispatch_authorization_resolution_id(
        dispatch_intent_id,
        resolution.selected_run_seq,
        &resolution.superseded_run_seqs,
        &resolution.superseded_refusal_run_seqs,
        approval,
    );
    let data = serde_json::json!({
        "resolution_id": resolution_id,
        "intent_id": dispatch_intent_id,
        "scope_id": route.scope_id.as_str(),
        "role": route.role.as_str(),
        "harness": route.harness.as_str(),
        "configuration_fingerprint": route.configuration_fingerprint.as_str(),
        "route_fingerprint": route.route_fingerprint.as_str(),
        "selected_run_seq": resolution.selected_run_seq,
        "superseded_run_seqs": resolution.superseded_run_seqs,
        "superseded_refusal_run_seqs": resolution.superseded_refusal_run_seqs,
        "supersession_approval_run_seq": approval.and_then(|value| value.ledger_answer_run_seq),
        "supersession_approval": approval.map(|value| serde_json::json!({
            "gate_name": value.gate_name,
            "run_id": value.run_id,
            "controller_epoch": value.controller_epoch,
            "source": value.source,
            "ledger_answer_run_seq": value.ledger_answer_run_seq,
        })),
        "reason": "superseded_declaration_proven_prelaunch_refusal_with_current_approval",
    });
    let records = log.ledger().read_events().map_err(|error| {
        EffectError::invalid_input(format!(
            "cannot verify dispatch authorization resolution history: {error}"
        ))
    })?;
    if let Some(existing) = records.iter().find(|record| {
        record.event.event_type == "tl.dispatch_authorization_resolved"
            && record
                .event
                .data
                .get("resolution_id")
                .and_then(serde_json::Value::as_str)
                == Some(resolution_id.as_str())
    }) {
        if existing.event.data != data {
            return Err(EffectError::invalid_input(
                "dispatch authorization resolution conflicts with its durable audit record",
            ));
        }
        return Ok(());
    }
    log.append("tl.dispatch_authorization_resolved", caller.as_str(), &data)
        .map_err(|error| {
            EffectError::invalid_input(format!(
                "cannot persist dispatch authorization resolution: {error}"
            ))
        })?;
    Ok(())
}

fn with_resume_task(options: SpawnLeafOptions, prefix: Option<&str>) -> SpawnLeafOptions {
    SpawnLeafOptions {
        task: prefix_task(prefix, &options.task),
        ..options
    }
}

fn ensure_replaceable_unmerged_pr(
    pr: &ForgejoPullRequest,
    pr_number: u64,
) -> Result<(), EffectError> {
    if pr.merged {
        return Err(EffectError::invalid_input(format!(
            "PR #{pr_number} is merged; replacement requires an unmerged PR"
        )));
    }
    if !pr.state.eq_ignore_ascii_case("closed") && !pr.state.eq_ignore_ascii_case("open") {
        return Err(EffectError::invalid_input(format!(
            "PR #{pr_number} has unsupported state '{}'; replacement requires an open or closed PR",
            pr.state
        )));
    }
    Ok(())
}

fn leaf_identity_matches(metadata_name: &str, requested_name: &str) -> bool {
    if metadata_name == requested_name {
        return true;
    }
    let has_runtime_suffix = ["-claude", "-shoal", "-opencode", "-codex"]
        .iter()
        .any(|suffix| metadata_name.ends_with(suffix));
    !has_runtime_suffix
        && AgentIdentity::from_internal_name(metadata_name).slug()
            == AgentIdentity::from_internal_name(requested_name).slug()
}

fn referenced_pr_number(task: &str) -> Option<u64> {
    let task = task.to_ascii_lowercase();
    ["pull request #", "pr #", "pr#"].iter().find_map(|marker| {
        let start = task.find(marker)? + marker.len();
        let rest = &task[start..];
        let digits = rest
            .bytes()
            .take_while(u8::is_ascii_digit)
            .collect::<Vec<_>>();
        if digits.is_empty()
            || rest
                .as_bytes()
                .get(digits.len())
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
        {
            return None;
        }
        std::str::from_utf8(&digits).ok()?.parse::<u64>().ok()
    })
}

async fn ensure_chainlink_issue_open(project_dir: &Path, issue_id: u64) -> Result<(), String> {
    let output = Command::new("chainlink")
        .args(["show", &issue_id.to_string()])
        .current_dir(project_dir)
        .output()
        .await
        .map_err(|error| format!("failed to inspect Chainlink issue #{issue_id}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Chainlink issue #{issue_id} could not be inspected: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("Status: closed"))
    {
        return Err(format!(
            "Chainlink issue #{issue_id} is closed; replacement must continue the existing open issue"
        ));
    }
    if !stdout
        .lines()
        .any(|line| line.trim().to_ascii_lowercase().starts_with("status:"))
    {
        return Err(format!(
            "Chainlink issue #{issue_id} status was not returned; refusing replacement"
        ));
    }
    Ok(())
}

async fn ensure_git_revision_reachable(
    project_dir: &Path,
    source_branch: &str,
    source_sha: &str,
) -> Result<(), String> {
    let revision = format!("{source_sha}^{{commit}}");
    let reachable = Command::new("git")
        .args(["cat-file", "-e", &revision])
        .current_dir(project_dir)
        .output()
        .await
        .map_err(|error| format!("failed to inspect source SHA {source_sha}: {error}"))?;
    if reachable.status.success() {
        return Ok(());
    }

    let fetched = Command::new("git")
        .args(["fetch", "--all", "--prune", "--recurse-submodules=no"])
        .current_dir(project_dir)
        .output()
        .await
        .map_err(|error| format!("failed to fetch source branch '{source_branch}': {error}"))?;
    if !fetched.status.success() {
        return Err(format!(
            "source SHA {source_sha} for branch '{source_branch}' is unavailable and fetch failed: {}",
            String::from_utf8_lossy(&fetched.stderr).trim()
        ));
    }

    let reachable_after_fetch = Command::new("git")
        .args(["cat-file", "-e", &revision])
        .current_dir(project_dir)
        .output()
        .await
        .map_err(|error| format!("failed to verify fetched source SHA {source_sha}: {error}"))?;
    if reachable_after_fetch.status.success() {
        Ok(())
    } else {
        Err(format!(
            "source SHA {source_sha} for branch '{source_branch}' is not reachable locally or from configured remotes"
        ))
    }
}

fn old_leaf_worktree_exists(worktree_base: &Path, identity: &AgentIdentity) -> bool {
    worktree_base.join(identity.slug()).exists()
        || worktree_base
            .join(identity.internal_name().as_str())
            .exists()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReplacementRecord {
    chainlink_issue_id: u64,
    old_pr_number: u64,
    old_pr_state: String,
    old_pr_merged: bool,
    old_head_branch: String,
    source_head_sha: String,
    original_base_branch: String,
    old_leaf_name: String,
    new_leaf_name: String,
    new_branch: String,
    worktree_path: String,
    retired_resources: Vec<String>,
    spawn_status: String,
    error: String,
}

impl ReplacementRecord {
    #[allow(clippy::too_many_arguments)]
    fn new(
        chainlink_issue_id: u64,
        old_pr_number: u64,
        old_pr_state: &str,
        old_pr_merged: bool,
        old_head_branch: &str,
        source_head_sha: &str,
        original_base_branch: &str,
        old_leaf_name: &str,
        new_leaf_name: &str,
        new_branch: &str,
        worktree_path: &Path,
    ) -> Self {
        Self {
            chainlink_issue_id,
            old_pr_number,
            old_pr_state: old_pr_state.to_string(),
            old_pr_merged,
            old_head_branch: old_head_branch.to_string(),
            source_head_sha: source_head_sha.to_string(),
            original_base_branch: original_base_branch.to_string(),
            old_leaf_name: old_leaf_name.to_string(),
            new_leaf_name: new_leaf_name.to_string(),
            new_branch: new_branch.to_string(),
            worktree_path: worktree_path.to_string_lossy().to_string(),
            retired_resources: Vec::new(),
            spawn_status: "pending".to_string(),
            error: String::new(),
        }
    }

    fn matches_request(
        &self,
        issue_id: u64,
        old_pr_number: u64,
        old_leaf_name: &str,
        new_leaf_name: &str,
        source_head_sha: &str,
        original_base_branch: &str,
    ) -> bool {
        self.chainlink_issue_id == issue_id
            && self.old_pr_number == old_pr_number
            && self.old_leaf_name == old_leaf_name
            && self.new_leaf_name == new_leaf_name
            && self.source_head_sha == source_head_sha
            && self.original_base_branch == original_base_branch
    }

    fn to_response(&self, already_exists: bool) -> ReplaceClosedPrResponse {
        let success = self.spawn_status == "spawned";
        let next_action = if success {
            if self.old_pr_state.eq_ignore_ascii_case("open") {
                format!(
                    "Wait for the fresh leaf to file a new PR, then explicitly reconcile or close superseded PR #{}",
                    self.old_pr_number
                )
            } else {
                "Wait for the fresh leaf to file a new PR against the original base branch"
                    .to_string()
            }
        } else {
            "Inspect the reported state and retry replace_close_pr; the old PR head and replacement record are preserved"
                .to_string()
        };
        ReplaceClosedPrResponse {
            success,
            error: self.error.clone(),
            chainlink_issue_id: self.chainlink_issue_id,
            old_pr_number: self.old_pr_number,
            old_pr_state: self.old_pr_state.clone(),
            old_pr_merged: self.old_pr_merged,
            old_head_branch: self.old_head_branch.clone(),
            source_head_sha: self.source_head_sha.clone(),
            original_base_branch: self.original_base_branch.clone(),
            old_leaf_name: self.old_leaf_name.clone(),
            retired_resources: self.retired_resources.clone(),
            new_leaf_name: self.new_leaf_name.clone(),
            new_branch: self.new_branch.clone(),
            worktree_path: self.worktree_path.clone(),
            spawn_status: self.spawn_status.clone(),
            next_action,
            replacement_already_exists: already_exists,
        }
    }
}

fn replace_closed_pr_error(message: &str) -> ReplaceClosedPrResponse {
    ReplaceClosedPrResponse {
        success: false,
        error: message.to_string(),
        ..Default::default()
    }
}

fn replacement_record_path(project_dir: &Path, old_pr_number: u64) -> PathBuf {
    project_dir
        .join(".exo/replacements")
        .join(format!("pr-{old_pr_number}.json"))
}

async fn read_replacement_record(path: &Path) -> EffectResult<Option<ReplacementRecord>> {
    match tokio::fs::read_to_string(path).await {
        Ok(contents) => serde_json::from_str(&contents)
            .map(Some)
            .effect_err("agent"),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(EffectError::custom(
            "replacement_record_error",
            format!("failed to read {}: {error}", path.display()),
        )),
    }
}

async fn write_replacement_record(path: &Path, record: &ReplacementRecord) -> EffectResult<()> {
    tokio::fs::create_dir_all(
        path.parent()
            .expect("replacement record path always has a parent directory"),
    )
    .await
    .effect_err("agent")?;
    let contents = serde_json::to_vec_pretty(record).effect_err("agent")?;
    tokio::fs::write(path, contents).await.effect_err("agent")
}

fn pr_entry_from_forgejo_pull_request(pr: ForgejoPullRequest) -> PrEntry {
    let metadata = parse_pr_body_metadata(&pr.body);
    let birth_branch = metadata
        .birth_branch
        .as_deref()
        .unwrap_or(pr.head_ref.as_ref());
    let author_agent = metadata
        .author_agent
        .or_else(|| author_agent_from_branch(birth_branch))
        .unwrap_or_else(|| pr.head_ref.to_string());
    let author_role = metadata.author_role.unwrap_or_else(|| "dev".to_string());

    PrEntry {
        number: pr.number.as_u64(),
        head_branch: pr.head_ref.to_string(),
        base_branch: pr.base_ref.to_string(),
        title: pr.title,
        body: pr.body,
        author_agent,
        author_role,
        created_at: Utc::now(),
        state: PrState::Open,
        last_review_at: None,
        last_head_sha: pr.head_sha,
        approved_at_sha: None,
        reviewer_agent: metadata.reviewer_agent,
        reviewer_birth_branch: metadata.reviewer_birth_branch,
        rounds: 0,
        stuck: false,
        needs_human_review: false,
        merge_blocked_on_ci: false,
        chainlink_issue_id: metadata.chainlink_issue_id,
    }
}

fn parse_pr_body_metadata(body: &str) -> PrBodyMetadata {
    PrBodyMetadata {
        author_agent: pr_body_metadata_value(body, "Authoring-Agent"),
        author_role: pr_body_metadata_value(body, "Authoring-Role"),
        birth_branch: pr_body_metadata_value(body, "Birth-Branch"),
        reviewer_agent: pr_body_metadata_value(body, "Reviewer-Agent"),
        reviewer_birth_branch: pr_body_metadata_value(body, "Reviewer-Birth-Branch"),
        chainlink_issue_id: pr_body_metadata_value(body, "Chainlink-Issue")
            .and_then(|value| value.trim_start_matches('#').parse().ok()),
    }
}

fn pr_body_metadata_value(body: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    body.lines()
        .find_map(|line| line.trim().strip_prefix(&prefix).map(str::trim))
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn author_agent_from_branch(branch: &str) -> Option<String> {
    branch
        .rsplit_once('.')
        .map(|(_, slug)| slug.to_string())
        .filter(|slug| !slug.is_empty())
}

async fn live_reviewer_for_pr<C>(service: &AgentControlService<C>, pr_number: u64) -> Option<String>
where
    C: HasTeamRegistry
        + HasAgentResolver
        + HasGitHubClient
        + HasProjectDir
        + HasGitWorktreeService
        + 'static,
{
    let tmux = match service.tmux() {
        Ok(tmux) => tmux,
        Err(error) => {
            warn!(%error, "failed to create tmux client while checking reviewer liveness");
            return None;
        }
    };
    let windows = match tmux.list_windows().await {
        Ok(windows) => windows,
        Err(error) => {
            warn!(%error, "failed to list tmux windows while checking reviewer liveness");
            return None;
        }
    };

    windows
        .into_iter()
        .find(|window| reviewer_window_matches_pr(&window.window_name, pr_number))
        .map(|window| window.window_name)
}

async fn clear_reviewer_review_artifacts(project_dir: &Path, pr_number: u64) -> anyhow::Result<()> {
    remove_legacy_review_file(project_dir, pr_number).await?;
    clear_watcher_pr_state(project_dir, pr_number).await
}

fn cleanup_reviewer_leaf_response(
    pr_number: u64,
    cleaned_reviewers: Vec<String>,
    artifacts_result: anyhow::Result<()>,
) -> CleanupReviewerLeafResponse {
    match artifacts_result {
        Err(error) => CleanupReviewerLeafResponse {
            success: false,
            error: error.to_string(),
            pr_number,
            cleaned_reviewers,
        },
        Ok(()) if cleaned_reviewers.is_empty() => CleanupReviewerLeafResponse {
            success: false,
            error: format!("No reviewer tmux windows matched pattern review-pr-{pr_number}-"),
            pr_number,
            cleaned_reviewers,
        },
        Ok(()) => CleanupReviewerLeafResponse {
            success: true,
            error: String::new(),
            pr_number,
            cleaned_reviewers,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RestartReviewArtifactReset {
    watcher_state_found: bool,
    legacy_review_file_removed: bool,
}

async fn reset_reviewer_restart_artifacts(
    project_dir: &Path,
    pr_number: u64,
) -> anyhow::Result<RestartReviewArtifactReset> {
    let legacy_review_file_removed = remove_legacy_review_file(project_dir, pr_number).await?;
    let watcher_state_found = reset_watcher_pr_state_file(project_dir, pr_number).await?;
    Ok(RestartReviewArtifactReset {
        watcher_state_found,
        legacy_review_file_removed,
    })
}

async fn remove_legacy_review_file(project_dir: &Path, pr_number: u64) -> anyhow::Result<bool> {
    let review_path = project_dir
        .join(".exo/reviews")
        .join(format!("pr_{pr_number}.json"));
    match tokio::fs::remove_file(&review_path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

async fn clear_watcher_pr_state(project_dir: &Path, pr_number: u64) -> anyhow::Result<()> {
    let state_path = project_dir.join(".exo/watcher-state.json");
    let state = match tokio::fs::read_to_string(&state_path).await {
        Ok(state) => state,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut value: serde_json::Value = serde_json::from_str(&state)?;
    if let Some(prs) = value
        .get_mut("prs")
        .and_then(serde_json::Value::as_object_mut)
    {
        prs.remove(&pr_number.to_string());
    }
    tokio::fs::write(&state_path, serde_json::to_vec_pretty(&value)?).await?;
    Ok(())
}

async fn reset_watcher_pr_state_file(project_dir: &Path, pr_number: u64) -> anyhow::Result<bool> {
    let state_path = project_dir.join(".exo/watcher-state.json");
    let state = match tokio::fs::read_to_string(&state_path).await {
        Ok(state) => state,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut value: serde_json::Value = serde_json::from_str(&state)?;
    let found = value
        .get_mut("prs")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|prs| prs.get_mut(&pr_number.to_string()))
        .and_then(serde_json::Value::as_object_mut)
        .map(|entry| {
            entry.insert("rounds".to_string(), serde_json::json!(0));
            entry.insert("stuck".to_string(), serde_json::json!(false));
            entry.insert("needs_human_review".to_string(), serde_json::json!(false));
            entry.insert("reviewer_attempt".to_string(), serde_json::Value::Null);
            entry.remove("last_review_fingerprint");
        })
        .is_some();

    if found {
        tokio::fs::write(&state_path, serde_json::to_vec_pretty(&value)?).await?;
    }
    Ok(found)
}

async fn cleanup_force_reviewer_resources<C>(
    service: &AgentControlService<C>,
    pr_number: u64,
) -> Vec<String>
where
    C: HasTeamRegistry
        + HasAgentResolver
        + HasGitHubClient
        + HasProjectDir
        + HasGitWorktreeService
        + 'static,
{
    match close_reviewer_windows_by_pr(service, pr_number).await {
        Ok(killed) => {
            if !killed.is_empty() {
                tombstone_reviewer_agent_dirs(service.project_dir(), pr_number).await;
            }
            killed
        }
        Err(error) => {
            warn!(%error, "failed to clean reviewer resources");
            Vec::new()
        }
    }
}

async fn tombstone_reviewer_agent_dirs(project_dir: &Path, pr_number: u64) {
    let agents_dir = project_dir.join(".exo/agents");
    let Ok(mut entries) = tokio::fs::read_dir(&agents_dir).await else {
        return;
    };
    let prefix = format!("review-pr-{pr_number}-");

    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            tombstone_agent_dir(&entry.path()).await;
        }
    }
}

async fn close_reviewer_windows_by_pr<C>(
    service: &AgentControlService<C>,
    pr_number: u64,
) -> anyhow::Result<Vec<String>>
where
    C: HasTeamRegistry
        + HasAgentResolver
        + HasGitHubClient
        + HasProjectDir
        + HasGitWorktreeService
        + 'static,
{
    let tmux = service.tmux()?;
    let windows = tmux.list_windows().await?;

    let mut killed = Vec::new();
    for window in windows {
        if !reviewer_window_matches_pr(&window.window_name, pr_number) {
            continue;
        }
        if let Err(error) = tmux.kill_window(&window.window_id).await {
            warn!(window = %window.window_name, %error, "failed to kill reviewer tmux window");
        } else {
            info!(window = %window.window_name, "killed reviewer tmux window");
            killed.push(window.window_name);
        }
    }
    Ok(killed)
}

fn reviewer_window_matches_pr(window_name: &str, pr_number: u64) -> bool {
    window_name.contains(&format!("review-pr-{pr_number}-"))
}

async fn tombstone_agent_dir(agent_dir: &Path) {
    let Ok(routing) = RoutingInfo::read_from_dir(agent_dir).await else {
        warn!(path = %agent_dir.display(), "refusing to tombstone agent without valid routing");
        return;
    };
    let _ = tombstone_agent_dir_with_routing(agent_dir, &routing).await;
}

async fn tombstone_agent_dir_with_routing(agent_dir: &Path, routing: &RoutingInfo) -> bool {
    match finish_invocation_and_tombstone(agent_dir, routing, InvocationStatus::Killed, None).await
    {
        Ok(InvocationFinishResult::IgnoredStale) => false,
        Ok(InvocationFinishResult::Finished(_)) | Ok(InvocationFinishResult::Missing) => {
            info!(path = %agent_dir.display(), "retired agent routing after exit");
            true
        }
        Err(error) => {
            warn!(
                path = %agent_dir.display(),
                %error,
                "failed to finish invocation; preserving agent routing"
            );
            false
        }
    }
}

async fn tombstone_agent_by_pane(project_dir: &Path, pane_id: &str) -> bool {
    let agents_dir = project_dir.join(".exo/agents");
    let Ok(mut entries) = tokio::fs::read_dir(&agents_dir).await else {
        return false;
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let agent_dir = entry.path();
        let Ok(routing) = RoutingInfo::read_from_dir(&agent_dir).await else {
            continue;
        };
        if routing
            .pane_id
            .as_ref()
            .is_some_and(|candidate| candidate.as_str() == pane_id)
        {
            return tombstone_agent_dir_with_routing(&agent_dir, &routing).await;
        }
    }
    false
}

fn close_issue_cleanup_error(message: &str) -> CloseIssueAndCleanupResponse {
    CloseIssueAndCleanupResponse {
        success: false,
        error: message.to_string(),
        leaf_name: String::new(),
        cleaned_pr_numbers: Vec::new(),
    }
}

async fn close_chainlink_issue_for_cleanup(
    project_dir: &Path,
    issue_id: u64,
) -> Result<(), String> {
    let output = tokio::process::Command::new("chainlink")
        .args(["close", &issue_id.to_string()])
        .current_dir(project_dir)
        .output()
        .await
        .map_err(|error| format!("failed to run chainlink close {issue_id}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "chainlink close {issue_id} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
fn cleanup_prs_for_leaf<'a>(
    registry: &'a PrRegistry,
    issue_id: u64,
    leaf_name: &str,
) -> Vec<(u64, &'a PrEntry)> {
    let mut prs: Vec<(u64, &PrEntry)> = registry
        .prs
        .iter()
        .filter(|(_, pr)| pr_matches_cleanup_target(pr, issue_id, leaf_name))
        .map(|(number, pr)| (*number, pr))
        .collect();
    prs.sort_by_key(|(number, _)| *number);
    prs
}

fn pr_matches_cleanup_target(pr: &PrEntry, issue_id: u64, leaf_name: &str) -> bool {
    pr.chainlink_issue_id == Some(issue_id)
        || pr.author_agent == leaf_name
        || pr
            .head_branch
            .rsplit_once('.')
            .map(|(_, agent)| agent == leaf_name)
            .unwrap_or(false)
}

fn format_pr_numbers(numbers: &[u64]) -> String {
    numbers
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn spawn_result_to_proto(
    issue: &str,
    result: &crate::services::agent_control::SpawnResult,
) -> exomonad_proto::effects::agent::AgentInfo {
    use crate::services::agent_control::Topology;

    exomonad_proto::effects::agent::AgentInfo {
        id: format!("{}-{}", issue, result.agent_type.suffix()),
        issue: issue.to_string(),
        worktree_path: result.worktree_path.display().to_string(),
        branch_name: String::new(),
        agent_type: service_agent_type_to_proto(result.agent_type),
        role: 0,
        alive: true,
        mux_window: result.agent_name.to_string(),
        error: String::new(),
        pr_number: 0,
        pr_url: String::new(),
        topology: Topology::WorktreePerAgent.to_proto(),
        pane_id: String::new(),
        ..Default::default()
    }
}

/// The durable invocation a spawn just started for the new agent, if any.
///
/// `agent.spawned` is the controller's dispatch confirmation boundary: the
/// controller records the invocation that row proves, and every publication
/// that slice later files is bound to exactly that identity. The record is
/// read from the same place `file_pr` reads it, so the spawn row and the
/// publication row can only ever name one invocation; when no record exists
/// the field is omitted rather than guessed, which leaves the controller
/// refusing to bind anything to a dispatch it cannot prove.
async fn spawned_invocation_id(project_dir: &Path, agent_name: &str) -> Option<String> {
    let agent_dir = project_dir.join(".exo").join("agents").join(agent_name);
    crate::services::agent_control::read_invocation_conservatively(&agent_dir)
        .await
        .map(|record| record.invocation_id)
}

fn worker_result_to_proto(
    name: &str,
    result: &crate::services::agent_control::SpawnResult,
) -> exomonad_proto::effects::agent::AgentInfo {
    use crate::services::agent_control::Topology;

    exomonad_proto::effects::agent::AgentInfo {
        id: result.agent_name.to_string(),
        issue: String::new(),
        worktree_path: String::new(),
        branch_name: String::new(),
        agent_type: service_agent_type_to_proto(result.agent_type),
        role: 0,
        alive: true,
        mux_window: result.agent_type.tab_display_name(name),
        error: String::new(),
        pr_number: 0,
        pr_url: String::new(),
        topology: Topology::SharedDir.to_proto(),
        pane_id: result.pane_id.clone().unwrap_or_default(),
        ..Default::default()
    }
}

fn subtree_result_to_proto(
    branch_name: &str,
    result: &crate::services::agent_control::SpawnResult,
) -> EffectResult<exomonad_proto::effects::agent::AgentInfo> {
    use crate::services::agent_control::Topology;
    let actual_branch = spawn_result_branch_name(result)?;

    Ok(exomonad_proto::effects::agent::AgentInfo {
        id: result.agent_name.to_string(),
        issue: String::new(),
        worktree_path: result.worktree_path.display().to_string(),
        branch_name: actual_branch.to_string(),
        agent_type: service_agent_type_to_proto(result.agent_type),
        role: 0,
        alive: true,
        mux_window: result.agent_type.tab_display_name(branch_name),
        error: String::new(),
        pr_number: 0,
        pr_url: String::new(),
        topology: Topology::WorktreePerAgent.to_proto(),
        pane_id: result.pane_id.clone().unwrap_or_default(),
        ..Default::default()
    })
}

fn leaf_subtree_result_to_proto(
    branch_name: &str,
    result: &crate::services::agent_control::SpawnResult,
) -> EffectResult<exomonad_proto::effects::agent::AgentInfo> {
    use crate::services::agent_control::Topology;
    let actual_branch = spawn_result_branch_name(result)?;

    Ok(exomonad_proto::effects::agent::AgentInfo {
        id: result.agent_name.to_string(),
        issue: String::new(),
        worktree_path: result.worktree_path.display().to_string(),
        branch_name: actual_branch.to_string(),
        agent_type: service_agent_type_to_proto(result.agent_type),
        role: 0,
        alive: true,
        mux_window: result.agent_type.tab_display_name(branch_name),
        error: String::new(),
        pr_number: 0,
        pr_url: String::new(),
        topology: Topology::WorktreePerAgent.to_proto(),
        pane_id: result.pane_id.clone().unwrap_or_default(),
        ..Default::default()
    })
}

fn invocation_status_label(status: InvocationStatus) -> &'static str {
    match status {
        InvocationStatus::Running => "running",
        InvocationStatus::Exited => "exited_early",
        InvocationStatus::Failed => "startup_failed",
        InvocationStatus::Killed => "killed",
        InvocationStatus::TimedOut => "timed_out",
    }
}

fn invocation_is_fresh(previous: Option<&InvocationRecord>, current: &InvocationRecord) -> bool {
    previous.is_none_or(|record| record.invocation_id != current.invocation_id)
}

fn invocation_target_label(invocation: &InvocationRecord) -> String {
    if let Some(pane_id) = invocation.routing.pane_id.as_ref() {
        return match invocation.routing.window_id.as_ref() {
            Some(window_id) => format!("pane {pane_id} in window {window_id}"),
            None => format!("pane {pane_id}"),
        };
    }
    if let Some(window_id) = invocation.routing.window_id.as_ref() {
        return format!("window {window_id}");
    }
    "unresolved target".to_string()
}

fn invocation_handoff_to_proto(
    invocation: &InvocationRecord,
    branch_name: &str,
    fresh: bool,
    ready: bool,
    outcome: &str,
) -> InvocationHandoff {
    let (target_type, target_id) = if let Some(pane_id) = invocation.routing.pane_id.as_ref() {
        ("pane", pane_id.to_string())
    } else if let Some(window_id) = invocation.routing.window_id.as_ref() {
        ("window", window_id.to_string())
    } else {
        ("none", String::new())
    };
    InvocationHandoff {
        invocation_id: invocation.invocation_id.clone(),
        trigger: invocation.trigger.as_str().to_string(),
        runtime: invocation.runtime.suffix().to_string(),
        branch_name: branch_name.to_string(),
        target_type: target_type.to_string(),
        target_id,
        fresh,
        ready,
        outcome: outcome.to_string(),
        role_route: invocation
            .role_route
            .as_ref()
            .map(role_route_provenance_to_proto),
        model: invocation.model.clone().unwrap_or_default(),
        effort: invocation.effort.clone().unwrap_or_default(),
    }
}

fn role_route_provenance_to_proto(route: &RoleRouteProvenance) -> RoleRoute {
    RoleRoute {
        role: route.role.clone(),
        harness: route.harness.clone(),
        agent_type: service_agent_type_to_proto(route.agent_type),
        model: route.model.clone().unwrap_or_default(),
        effort: route.effort.clone().unwrap_or_default(),
        configuration_fingerprint: route.configuration_fingerprint.clone(),
        policy_fingerprint: route.policy_fingerprint.clone().unwrap_or_default(),
        manifest_digest: route.manifest_digest.clone().unwrap_or_default(),
        route_fingerprint: route.route_fingerprint.clone(),
        dispatch_intent_id: route.dispatch_intent_id.clone(),
        scope_id: route.scope_id.clone(),
    }
}

fn validate_invocation_role_route(
    invocation: &InvocationRecord,
    accepted: Option<&RoleRouteProvenance>,
    operation: &str,
) -> EffectResult<()> {
    let Some(route) = accepted else {
        return Ok(());
    };
    if invocation.role_route.as_ref() != Some(route)
        || invocation.runtime != route.agent_type
        || invocation.model != route.model
        || invocation.effort != route.effort
    {
        return Err(EffectError::invalid_input(format!(
            "{operation} invocation does not preserve the accepted role route (provenance_match={}, runtime={}/{}, model={:?}/{:?}, effort={:?}/{:?})",
            invocation.role_route.as_ref() == Some(route),
            invocation.runtime.suffix(),
            route.agent_type.suffix(),
            invocation.model,
            route.model,
            invocation.effort,
            route.effort,
        )));
    }
    Ok(())
}

fn route_harness_label(agent_type: ServiceAgentType, model: Option<&str>) -> String {
    match model {
        Some(model) => format!("{}/{}", agent_type.suffix(), model),
        None => agent_type.suffix().to_string(),
    }
}

fn spawn_result_branch_name(
    result: &crate::services::agent_control::SpawnResult,
) -> EffectResult<&str> {
    if result.branch_name.trim().is_empty() {
        tracing::error!(agent = %result.agent_name, "spawn result did not include the actual git branch");
        return Err(EffectError::invalid_input(
            "spawn result did not include the actual git branch",
        ));
    }
    Ok(&result.branch_name)
}

/// Record one refused spawn, carrying the typed code the controller classifies.
///
/// The controller's dispatch classification reads only `code`. `error` stays
/// operator-facing prose, so re-wording a message can never change whether a
/// dispatch is retried. An error with no typed code records a null `code`,
/// which the controller classifies as terminal.
///
/// A refusal that cannot be recorded leaves the controller with nothing to
/// classify, so both failure paths here are logged at `error!` with the child,
/// the intent, and the code. The refusal itself stays authoritative through the
/// tool response; this row is the durable evidence, not the decision.
fn spawn_failure_code(error: &EffectError) -> Option<String> {
    match error {
        EffectError::Custom { code, .. } => Some(code.clone()),
        EffectError::Timeout { .. } => Some("dispatch.transport_timeout".to_string()),
        _ => None,
    }
}

fn append_spawn_failed<C: HasEventLog>(
    ctx: &Arc<C>,
    parent_agent: &str,
    child_agent: &str,
    intent_id: &str,
    error: &EffectError,
) {
    let code = spawn_failure_code(error);
    let Some(log) = ctx.event_log() else {
        error!(
            parent_agent,
            child_agent,
            intent_id,
            code = code.as_deref().unwrap_or("untyped"),
            error = %error,
            "no event log; the refused spawn is unrecorded and the controller cannot classify it"
        );
        return;
    };
    let mut payload = serde_json::json!({
        "child_agent": child_agent,
        "error": error.to_string(),
        "code": code,
        "source": "rust",
    });
    if !intent_id.trim().is_empty() {
        payload["intent_id"] = serde_json::json!(intent_id);
    }
    if let Err(write_error) = log.append("agent.spawn_failed", parent_agent, &payload) {
        error!(
            parent_agent,
            child_agent,
            intent_id,
            code = code.as_deref().unwrap_or("untyped"),
            error = %write_error,
            "failed to record the refused spawn; the controller cannot classify it"
        );
    }
}

/// Record the terminal failure a blocked-leaf resume owes its controller.
///
/// The route transition row is written before the launch, so a resume that
/// fails afterwards must leave a classified terminal row beside it. The row
/// names the resume intent and the transition it terminates, which lets an
/// operator pair every durable route transition with exactly one outcome.
fn append_blocked_resume_failed<C: HasEventLog>(
    ctx: &Arc<C>,
    parent_agent: &str,
    owner_agent: &str,
    scope: &str,
    intent_id: &str,
    transition_id: &str,
    error: &EffectError,
) {
    let code = spawn_failure_code(error);
    let Some(log) = ctx.event_log() else {
        error!(
            parent_agent,
            owner_agent,
            intent_id,
            transition_id,
            code = code.as_deref().unwrap_or("untyped"),
            error = %error,
            "no event log; the blocked resume terminal failure is unrecorded"
        );
        return;
    };
    if log
        .ledger()
        .read_events()
        .map(|records| {
            records.iter().any(|record| {
                record.event.event_type == "agent.spawn_failed"
                    && record.event.data["intent_id"].as_str() == Some(intent_id)
                    && record.event.data["operation"].as_str() == Some("resume_blocked_leaf")
            })
        })
        .unwrap_or(false)
    {
        return;
    }
    let payload = serde_json::json!({
        "child_agent": owner_agent,
        "owner_agent_id": owner_agent,
        "scope": scope,
        "operation": "resume_blocked_leaf",
        "phase": "terminal_failure",
        "intent_id": intent_id,
        "transition_id": transition_id,
        "error": error.to_string(),
        "code": code,
        "source": "rust",
    });
    if let Err(write_error) = log.append("agent.spawn_failed", parent_agent, &payload) {
        error!(
            parent_agent,
            owner_agent,
            intent_id,
            transition_id,
            code = code.as_deref().unwrap_or("untyped"),
            error = %write_error,
            "failed to record the blocked resume terminal failure"
        );
    }
}

fn service_agent_type_to_proto(at: ServiceAgentType) -> i32 {
    match at {
        ServiceAgentType::Claude => AgentType::Claude as i32,
        ServiceAgentType::Shoal => AgentType::Shoal as i32,
        ServiceAgentType::OpenCode => AgentType::Opencode as i32,
        ServiceAgentType::Codex => AgentType::Codex as i32,
        ServiceAgentType::Process => AgentType::Unspecified as i32,
    }
}

pub(crate) struct AgentListMetadata {
    pub(crate) birth_branch: String,
    pub(crate) has_unread: bool,
    pub(crate) last_check_inbox_at: i64,
    pub(crate) last_activity_at: u64,
    pub(crate) is_alive: bool,
    pub(crate) last_known_routing: Option<RoutingInfo>,
    pub(crate) routing_retired: bool,
    pub(crate) routing_exit_code: Option<i32>,
}

#[derive(Debug, Default)]
pub(crate) struct AgentRoutingSnapshot {
    pub(crate) routing: Option<RoutingInfo>,
    pub(crate) retired: bool,
    pub(crate) exit_code: Option<i32>,
}

pub(crate) async fn resolve_agent_liveness(info: &AgentInfo) -> (bool, AgentRoutingSnapshot) {
    let routing_snapshot = read_agent_routing_snapshot(info.agent_dir.as_deref()).await;
    let is_alive = agent_is_alive(info)
        && !routing_snapshot.retired
        && routing_snapshot
            .routing
            .as_ref()
            .is_some_and(RoutingInfo::has_delivery_target);
    (is_alive, routing_snapshot)
}

pub(crate) async fn read_agent_routing_snapshot(agent_dir: Option<&Path>) -> AgentRoutingSnapshot {
    let Some(agent_dir) = agent_dir else {
        return AgentRoutingSnapshot::default();
    };

    let invocation = match read_invocation(agent_dir).await {
        Ok(invocation) => invocation,
        Err(error) => {
            warn!(path = %agent_dir.display(), %error, "Ignoring malformed invocation metadata while listing agents");
            None
        }
    };
    let routing = RoutingInfo::read_from_dir(agent_dir)
        .await
        .ok()
        .or_else(|| invocation.as_ref().map(|record| record.routing.clone()));
    let exit_code = invocation
        .as_ref()
        .and_then(|record| record.exit_code)
        .or_else(|| {
            std::fs::read_to_string(agent_dir.join("exit_code"))
                .ok()
                .and_then(|value| value.trim().parse().ok())
        });
    let retired = agent_dir.join("exited_at").exists()
        || invocation.as_ref().is_some_and(|record| !record.is_live());

    AgentRoutingSnapshot {
        routing,
        retired,
        exit_code,
    }
}

pub(crate) fn service_info_to_proto(
    info: &AgentInfo,
    metadata: AgentListMetadata,
) -> exomonad_proto::effects::agent::AgentInfo {
    let agent_type = match info.agent_type {
        Some(ServiceAgentType::Claude) => AgentType::Claude as i32,
        Some(ServiceAgentType::Shoal) => AgentType::Shoal as i32,
        Some(ServiceAgentType::OpenCode) => AgentType::Opencode as i32,
        Some(ServiceAgentType::Codex) => AgentType::Codex as i32,
        Some(ServiceAgentType::Process) => AgentType::Unspecified as i32,
        None => AgentType::Unspecified as i32,
    };
    let intent_id = info
        .agent_dir
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path.join("dispatch_intent")).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default();

    exomonad_proto::effects::agent::AgentInfo {
        id: info.internal_name.to_string(),
        issue: info.internal_name.to_string(),
        worktree_path: info
            .worktree_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        branch_name: String::new(),
        agent_type,
        role: 0,
        alive: metadata.is_alive,
        mux_window: metadata
            .last_known_routing
            .as_ref()
            .and_then(|routing| routing.window_id.as_ref())
            .map(ToString::to_string)
            .unwrap_or_default(),
        error: if metadata.last_known_routing.is_none() {
            "no routing recorded".to_string()
        } else if metadata.routing_retired {
            match metadata.routing_exit_code {
                Some(exit_code) => format!("retired routing (exit_code={exit_code})"),
                None => "retired routing".to_string(),
            }
        } else {
            String::new()
        },
        pr_number: info.pr.as_ref().map(|p| p.number as i32).unwrap_or(0),
        pr_url: info.pr.as_ref().map(|p| p.url.clone()).unwrap_or_default(),
        topology: info.topology.to_proto(),
        pane_id: metadata
            .last_known_routing
            .as_ref()
            .and_then(|routing| routing.pane_id.as_ref())
            .map(ToString::to_string)
            .unwrap_or_default(),
        birth_branch: metadata.birth_branch,
        has_unread: metadata.has_unread,
        last_check_inbox_at: metadata.last_check_inbox_at,
        is_alive: metadata.is_alive,
        last_activity_at: metadata.last_activity_at as i64,
        intent_id,
    }
}

fn agent_matches_filter(info: &AgentInfo, filter_type: Option<&str>) -> bool {
    let Some(filter_type) = filter_type else {
        return true;
    };

    info.agent_type.is_some_and(|agent_type| {
        agent_type.suffix().eq_ignore_ascii_case(filter_type)
            || format!("{agent_type:?}").eq_ignore_ascii_case(filter_type)
    })
}

fn agent_is_alive(info: &AgentInfo) -> bool {
    let tombstoned = info
        .agent_dir
        .as_ref()
        .is_some_and(|dir| dir.join("exited_at").exists());
    info.has_tab && !tombstoned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent_control::InvocationTrigger;
    use exomonad_test_support::{init_fixture_git_repository, TmuxTestServer};
    use prost::Message;
    use serial_test::serial;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    struct ResumePrAdoptionFixture {
        _temp: tempfile::TempDir,
        _forgejo: wiremock::MockServer,
        handler: AgentHandler<crate::services::Services>,
        context: crate::effects::EffectContext,
        project_dir: PathBuf,
        owner: AgentIdentityRecord,
        owner_dir: PathBuf,
        invocation_id: String,
        prior_invocation_id: String,
        head_sha: String,
        session: String,
        server: TmuxTestServer,
    }

    impl ResumePrAdoptionFixture {
        fn request(&self) -> SpawnLeafSubtreeRequest {
            SpawnLeafSubtreeRequest {
                task: "resume the exact existing PR owner".to_string(),
                // The production Python client intentionally omits intent_id;
                // the host resolves the durable successor intent from the owner.
                intent_id: String::new(),
                resume_pr_number: 46,
                expected_head_sha: self.head_sha.clone(),
                ..Default::default()
            }
        }
    }

    async fn resume_pr_adoption_fixture() -> ResumePrAdoptionFixture {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const OWNER: &str = "issue-814-opencode";
        const PRIOR: &str = "opencode-prior-invocation";
        const CURRENT: &str = "codex-successor-invocation";
        const SLICE: &str = "issue-814-substitution-model-kani";
        const PR_NUMBER: u64 = 46;
        let temp = tempfile::tempdir().expect("temporary PR-resume state");
        let project_dir = temp.path().join("repo");
        std::fs::create_dir_all(&project_dir).expect("create repository");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&project_dir)
                .output()
                .expect("run fixture Git command");
            assert!(
                output.status.success(),
                "Git setup failed for {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["config", "user.name", "PR resume acceptance"]);
        git(&["config", "user.email", "pr-resume@example.invalid"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://forgejo.local/acme/repo.git",
        ]);
        std::fs::write(project_dir.join(".gitignore"), ".exo/\n")
            .expect("write fixture ignore rules");
        std::fs::write(project_dir.join("README.md"), "PR resume fixture\n")
            .expect("write fixture readme");
        git(&["add", ".gitignore", "README.md"]);
        git(&["commit", "--quiet", "-m", "PR resume baseline"]);
        let branch = format!("main.{OWNER}");
        let worktree = project_dir.join(".exo/worktrees").join(OWNER);
        std::fs::create_dir_all(worktree.parent().expect("worktree parent"))
            .expect("create worktree parent");
        git(&[
            "worktree",
            "add",
            "--quiet",
            "-b",
            &branch,
            worktree.to_str().expect("worktree path UTF-8"),
        ]);
        let head_sha = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&worktree)
            .output()
            .expect("read PR head")
            .stdout;
        let head_sha = String::from_utf8(head_sha)
            .expect("head SHA UTF-8")
            .trim()
            .to_string();
        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/acme/repo/pulls/46"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER,
                "html_url": "https://forgejo.local/acme/repo/pulls/46",
                "title": "Resume existing PR owner",
                "body": "",
                "state": "open",
                "head": { "ref": branch, "sha": head_sha },
                "base": { "ref": "main", "sha": "base-46" }
            })))
            .mount(&forgejo)
            .await;

        let server = TmuxTestServer::new();
        let tmux_session = format!("exo-pr-resume-{}", std::process::id());
        let session = server
            .command()
            .args([
                "new-session",
                "-d",
                "-s",
                &tmux_session,
                "-n",
                "root",
                "sleep 300",
            ])
            .status()
            .expect("start isolated tmux server");
        assert!(session.success(), "isolated tmux session must start");
        let window = server
            .command()
            .args([
                "new-window",
                "-d",
                "-t",
                &tmux_session,
                "-n",
                "existing-owner",
                "-P",
                "-F",
                "#{window_id}",
                "sleep 300",
            ])
            .output()
            .expect("create existing owner target");
        assert!(
            window.status.success(),
            "existing owner tmux target must start: {}",
            String::from_utf8_lossy(&window.stderr)
        );
        let window_id = String::from_utf8(window.stdout)
            .expect("window ID UTF-8")
            .trim()
            .to_string();

        let owner = AgentIdentityRecord {
            agent_name: AgentName::try_from_str(OWNER).expect("owner identity"),
            slug: Slug::try_from_str("issue-814").expect("owner slug"),
            agent_type: ServiceAgentType::OpenCode,
            birth_branch: BirthBranch::try_from_str(&branch).expect("owner branch"),
            parent_branch: BirthBranch::try_from_str("main").expect("parent branch"),
            working_dir: PathBuf::from(format!(".exo/worktrees/{OWNER}")),
            display_name: format!("🤖 {OWNER}"),
            topology: Topology::WorktreePerAgent,
            model: Some("opencode-go/deepseek-v4.1-flash".to_string()),
            effort: Some("high".to_string()),
            role_route: None,
            ledger_owned: true,
            slice_id: Some(SLICE.to_string()),
        };
        let owner_dir = project_dir.join(".exo/agents").join(OWNER);
        std::fs::create_dir_all(&owner_dir).expect("create owner metadata directory");
        std::fs::write(
            owner_dir.join("identity.json"),
            serde_json::to_vec_pretty(&owner).expect("serialize historical owner"),
        )
        .expect("persist historical OpenCode owner");
        std::fs::write(owner_dir.join("dispatch_intent"), "resume-pr-intent-46\n")
            .expect("persist exact resume intent");
        let routing = RoutingInfo::window(
            crate::services::tmux_ipc::WindowId::parse(&window_id).expect("window identity"),
        )
        .with_ownership(OWNER, CURRENT, 2);
        routing
            .write_to_dir(&owner_dir)
            .await
            .expect("persist successor routing owner");
        let invocation = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: CURRENT.to_string(),
            runtime: ServiceAgentType::Codex,
            trigger: InvocationTrigger::ResumePr,
            mode: crate::services::agent_control::InvocationMode::OneShot,
            routing,
            started_at: 10,
            ended_at: None,
            status: InvocationStatus::Running,
            exit_code: None,
            pr_number: Some(PR_NUMBER),
            head_sha: Some(head_sha.clone()),
            model: Some("gpt-6-luna".to_string()),
            role_route: None,
            effort: Some("xhigh".to_string()),
            prior_invocation_id: Some(PRIOR.to_string()),
            recovery_round: 1,
            authorization_source: Some(RecoveryAuthorization::Reconciler),
            generation: 2,
            controller_epoch: None,
            runtime_agent_id: Some(OWNER.to_string()),
            slice_id: Some(SLICE.to_string()),
            branch: Some(branch.clone()),
            worktree: Some(owner.working_dir.to_string_lossy().into_owned()),
            exit_reason: None,
            exit_classification: None,
            stderr_tail: None,
            usage: None,
        };
        std::fs::write(
            owner_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&invocation).expect("serialize live successor"),
        )
        .expect("persist live successor invocation");
        let prior = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: PRIOR.to_string(),
            runtime: ServiceAgentType::OpenCode,
            trigger: InvocationTrigger::Spawn,
            mode: crate::services::agent_control::InvocationMode::OneShot,
            routing: RoutingInfo::window(
                crate::services::tmux_ipc::WindowId::parse(&window_id).expect("prior window"),
            ),
            started_at: 1,
            ended_at: Some(2),
            status: InvocationStatus::Exited,
            exit_code: Some(1),
            pr_number: Some(PR_NUMBER),
            head_sha: Some(head_sha.clone()),
            model: owner.model.clone(),
            effort: owner.effort.clone(),
            role_route: None,
            prior_invocation_id: None,
            recovery_round: 0,
            authorization_source: None,
            generation: 1,
            controller_epoch: None,
            runtime_agent_id: Some(OWNER.to_string()),
            slice_id: Some(SLICE.to_string()),
            branch: Some(branch.clone()),
            worktree: Some(owner.working_dir.to_string_lossy().into_owned()),
            exit_reason: Some("review_requested_changes".to_string()),
            exit_classification: Some("review_complete".to_string()),
            stderr_tail: None,
            usage: None,
        };
        let event_log = Arc::new(
            crate::services::EventLog::open(project_dir.join(".exo/logs"))
                .expect("open canonical event log"),
        );
        event_log
            .append(
                "agent.invocation.finished",
                OWNER,
                &serde_json::json!({ "invocation_id": PRIOR, "status": "exited" }),
            )
            .expect("retain terminal prior lifecycle record");
        let fingerprint = worktree_fingerprint(&worktree)
            .await
            .expect("fingerprint stable owner worktree");
        let route = ConfiguredRuntimeRoute {
            agent_type: ServiceAgentType::Codex,
            model: Some("gpt-6-luna".to_string()),
            effort: Some("xhigh".to_string()),
        };
        let intent_binding = ResumePrIntentBinding {
            intent_id: "resume-pr-intent-46",
            owner: &owner,
            requested_task: "resume the exact existing PR owner",
            prior_invocation_id: &prior.invocation_id,
            prior_generation: prior.generation,
            pr_number: PR_NUMBER,
            head_sha: &head_sha,
            head_branch: &branch,
            base_branch: "main",
            worktree: &worktree,
            route: &route,
        };
        let intent_data = resume_pr_intent_data(&intent_binding, &fingerprint);
        record_resume_pr_intent(&event_log, "root-controller", &intent_data)
            .expect("record original configured resume intent");
        std::fs::create_dir_all(project_dir.join(".exo")).expect("create Exo directory");
        std::fs::write(
            project_dir.join(".exo/published-heads.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 2,
                "heads": [{
                    "pr_number": PR_NUMBER,
                    "head_branch": branch,
                    "base_branch": "main",
                    "head_sha": head_sha,
                    "author_agent": OWNER,
                    "author_role": "dev",
                    "provenance": "ledger_owned",
                    "slice_id": SLICE,
                    "invocation_id": PRIOR,
                    "invocation_trigger": "spawn",
                    "invocation_runtime": "opencode",
                    "invocation_succession": [{
                        "from_invocation_id": PRIOR,
                        "to_invocation_id": CURRENT,
                        "reason": "session_recreate",
                        "recorded_at": 3
                    }]
                }]
            }))
            .expect("serialize current publication and succession"),
        )
        .expect("persist exact publication proof");

        let forgejo_client =
            crate::services::forgejo::ForgejoClient::new(&forgejo.uri(), "fixture-token")
                .expect("construct isolated Forgejo client");
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.event_log = Some(event_log);
        services.forgejo_client = Some(forgejo_client);
        services.agent_resolver =
            Arc::new(crate::services::AgentResolver::load(project_dir.clone()).await);
        let services = Arc::new(services);
        let service = Arc::new(
            AgentControlService::new(services.clone())
                .with_tmux_session(tmux_session.clone())
                .with_birth_branch(BirthBranch::try_from_str("main").expect("root branch"))
                .with_spawn_agent_type(ServiceAgentType::Codex)
                .with_spawn_agent_model(Some("gpt-6-luna".to_string()))
                .with_spawn_agent_effort(Some("xhigh".to_string())),
        );
        let handler = AgentHandler::new(service, services);
        ResumePrAdoptionFixture {
            _temp: temp,
            _forgejo: forgejo,
            handler,
            context: crate::effects::EffectContext {
                agent_name: AgentName::try_from_str("root-controller").expect("actor identity"),
                birth_branch: BirthBranch::try_from_str("main").expect("actor branch"),
                working_dir: project_dir.clone(),
            },
            project_dir,
            owner,
            owner_dir,
            invocation_id: CURRENT.to_string(),
            prior_invocation_id: PRIOR.to_string(),
            head_sha,
            session: tmux_session,
            server,
        }
    }

    #[tokio::test]
    #[serial]
    async fn resume_pr_adopts_the_exact_live_successor_after_response_loss() {
        let fixture = resume_pr_adoption_fixture().await;
        let invocation_path = fixture.owner_dir.join("invocation.json");
        let invocation_before = std::fs::read(&invocation_path).expect("read successor checkpoint");
        let publication_path = fixture.project_dir.join(".exo/published-heads.json");
        let publication_before =
            std::fs::read(&publication_path).expect("read publication history");
        let invocation: InvocationRecord =
            serde_json::from_slice(&invocation_before).expect("parse current successor");
        assert_eq!(
            invocation.prior_invocation_id.as_deref(),
            Some(fixture.prior_invocation_id.as_str())
        );

        let mut wrong_intent = fixture.request();
        wrong_intent.intent_id = "unrelated-resume-intent".to_string();
        let refused = fixture
            .handler
            .spawn_leaf_subtree(wrong_intent, &fixture.context)
            .await
            .expect_err("a different invocation intent must not adopt the live successor");
        assert!(refused.to_string().contains("dispatch intent"));
        assert_eq!(std::fs::read(&invocation_path).unwrap(), invocation_before);

        let mut changed_task = fixture.request();
        changed_task.task = "different guidance for the same PR".to_string();
        let refused = fixture
            .handler
            .spawn_leaf_subtree(changed_task, &fixture.context)
            .await
            .expect_err("different guidance cannot be silently dropped on response-loss adoption");
        assert!(
            refused.to_string().contains("requested task"),
            "task mismatch should produce an actionable refusal: {refused}"
        );
        assert_eq!(std::fs::read(&invocation_path).unwrap(), invocation_before);

        let mut wrong_pr = fixture.request();
        wrong_pr.resume_pr_number = 47;
        assert!(fixture
            .handler
            .spawn_leaf_subtree(wrong_pr, &fixture.context)
            .await
            .is_err());
        let mut wrong_head = fixture.request();
        wrong_head.expected_head_sha = "different-reviewed-head".to_string();
        let refused = fixture
            .handler
            .spawn_leaf_subtree(wrong_head, &fixture.context)
            .await
            .expect_err("a changed PR head must not adopt the saved successor");
        assert!(refused.to_string().contains("head SHA changed"));

        let invocation_before_owner_check =
            std::fs::read(&invocation_path).expect("read successor owner binding");
        let mut conflicting_owner: InvocationRecord =
            serde_json::from_slice(&invocation_before_owner_check)
                .expect("parse successor invocation");
        conflicting_owner.runtime_agent_id = Some("issue-814-foreign-owner".to_string());
        std::fs::write(
            &invocation_path,
            serde_json::to_vec_pretty(&conflicting_owner).expect("serialize conflicting owner"),
        )
        .expect("write conflicting owner binding");
        let refused = fixture
            .handler
            .spawn_leaf_subtree(fixture.request(), &fixture.context)
            .await
            .expect_err("a different runtime owner cannot adopt the saved PR successor");
        assert!(refused.to_string().contains("requested PR, head, owner"));
        std::fs::write(&invocation_path, &invocation_before_owner_check)
            .expect("restore successor owner binding");
        assert_eq!(std::fs::read(&invocation_path).unwrap(), invocation_before);

        for _ in 0..2 {
            let response = fixture
                .handler
                .spawn_leaf_subtree(fixture.request(), &fixture.context)
                .await
                .expect("exact response-lost successor should be adopted");
            let handoff = response.invocation.expect("successor invocation handoff");
            assert_eq!(handoff.invocation_id, fixture.invocation_id);
            assert!(!handoff.fresh);
            assert!(handoff.ready);
            assert_eq!(handoff.outcome, "adopted_after_response_loss");
        }

        let identity_path = fixture.owner_dir.join("identity.json");
        let identity: AgentIdentityRecord = serde_json::from_slice(
            &std::fs::read(&identity_path).expect("read current owner identity"),
        )
        .expect("parse current owner identity");
        assert_eq!(identity.agent_name, fixture.owner.agent_name);
        assert_eq!(identity.birth_branch, fixture.owner.birth_branch);
        assert_eq!(identity.parent_branch, fixture.owner.parent_branch);
        assert_eq!(identity.working_dir, fixture.owner.working_dir);
        assert_eq!(identity.slice_id, fixture.owner.slice_id);
        assert_eq!(identity.agent_type, ServiceAgentType::Codex);
        assert_eq!(identity.model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(identity.effort.as_deref(), Some("xhigh"));
        assert_eq!(std::fs::read(&invocation_path).unwrap(), invocation_before);
        assert_eq!(
            std::fs::read(&publication_path).unwrap(),
            publication_before
        );
        assert_eq!(
            std::fs::read_to_string(fixture.owner_dir.join("dispatch_intent"))
                .unwrap()
                .trim(),
            "resume-pr-intent-46"
        );
        let event_log = crate::services::EventLog::open(fixture.project_dir.join(".exo/logs"))
            .expect("open event ledger");
        assert_eq!(
            event_log
                .ledger()
                .read_events()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "agent.resume_pr.intent")
                .count(),
            1,
            "response-loss retries must retain one logical resume intent"
        );
        let windows = fixture
            .server
            .command()
            .args([
                "list-windows",
                "-t",
                &fixture.session,
                "-F",
                "#{window_name}",
            ])
            .output()
            .expect("list isolated owner windows");
        assert!(windows.status.success());
        assert_eq!(
            String::from_utf8(windows.stdout)
                .unwrap()
                .lines()
                .filter(|name| *name == "existing-owner")
                .count(),
            1,
            "retry adoption must not start a second owner process"
        );
    }

    #[tokio::test]
    #[serial]
    async fn resume_pr_does_not_report_success_when_owner_registration_fails() {
        let fixture = resume_pr_adoption_fixture().await;
        let identity_path = fixture.owner_dir.join("identity.json");
        let original_identity = std::fs::read(&identity_path).expect("read historical identity");
        std::fs::remove_file(&identity_path).expect("remove identity before write refusal");
        std::fs::create_dir(&identity_path).expect("make identity target unwritable");
        let invocation_path = fixture.owner_dir.join("invocation.json");
        let invocation_before = std::fs::read(&invocation_path).expect("read successor checkpoint");

        let refused = fixture
            .handler
            .spawn_leaf_subtree(fixture.request(), &fixture.context)
            .await
            .expect_err("owner registration failure must not be reported as success");
        assert!(
            refused
                .to_string()
                .contains("configured runtime ownership could not be reconciled"),
            "registration failure should be actionable: {refused}"
        );
        assert_eq!(std::fs::read(&invocation_path).unwrap(), invocation_before);

        std::fs::remove_dir(&identity_path).expect("remove injected identity fault");
        std::fs::write(&identity_path, original_identity).expect("restore historical identity");
        let adopted = fixture
            .handler
            .spawn_leaf_subtree(fixture.request(), &fixture.context)
            .await
            .expect("retry should repair owner metadata and adopt the existing successor");
        let handoff = adopted.invocation.expect("adopted invocation handoff");
        assert_eq!(handoff.invocation_id, fixture.invocation_id);
        assert_eq!(handoff.outcome, "adopted_after_response_loss");
        assert_eq!(std::fs::read(&invocation_path).unwrap(), invocation_before);
    }

    #[tokio::test]
    async fn authenticated_agent_effect_runs_scope_handoff_in_its_current_worktree() {
        let temp = tempfile::tempdir().expect("temporary worktree");
        let project_dir = temp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(project_dir)
                .output()
                .expect("run Git setup");
            assert!(output.status.success(), "Git setup failed: {:?}", args);
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Handler Test"]);
        git(&["config", "user.email", "handler@example.invalid"]);
        std::fs::write(project_dir.join(".gitignore"), ".exo/\n").expect("write ignore file");
        std::fs::write(project_dir.join("tracked.txt"), "before\n").expect("write tracked file");
        git(&["add", "-A"]);
        git(&["commit", "-m", "initial"]);

        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        let services = Arc::new(services);
        let service = Arc::new(AgentControlService::new(services.clone()));
        let handler = AgentHandler::new(service, services);
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("branch"),
            working_dir: project_dir.to_path_buf(),
        };
        std::fs::write(project_dir.join("tracked.txt"), "after\n").expect("modify source file");
        let request = PrepareScopeHandoffRequest {
            apply: false,
            handoff_id: "handoff-handler-test".into(),
            controller_id: "root-controller".into(),
            parent_run_id: "root-run".into(),
            parent_scope_id: "root".into(),
            child_scope_id: "architecture".into(),
            expected_branch: "main".into(),
            expected_head_sha: String::new(),
            expected_source_fingerprint: String::new(),
        };
        let inspection = handler
            .prepare_scope_handoff(request.clone(), &context)
            .await
            .expect("authenticated handoff inspection");
        assert!(inspection.ready, "{}", inspection.error);
        assert_eq!(
            inspection.source_worktree,
            std::fs::canonicalize(project_dir)
                .expect("canonical worktree")
                .to_string_lossy()
        );
        let apply = PrepareScopeHandoffRequest {
            apply: true,
            expected_head_sha: inspection.head_after.clone(),
            expected_source_fingerprint: inspection.source_fingerprint,
            ..request
        };
        let committed = handler
            .prepare_scope_handoff(apply, &context)
            .await
            .expect("authenticated handoff commit");
        assert!(committed.ready, "{}", committed.error);
        assert_eq!(committed.outcome, "committed");
        assert!(!committed.commit_sha.is_empty());
        assert_eq!(committed.head_before, inspection.head_after);
        assert_eq!(committed.head_after, committed.commit_sha);
    }

    #[test]
    fn watcher_publication_evidence_includes_resumed_invocation_lineage() {
        let publication = PublishedHead {
            pr_number: 46,
            head_branch: "main.architecture".to_string(),
            base_branch: "main".to_string(),
            head_sha: "head-current".to_string(),
            author_agent: Some("architecture".to_string()),
            author_role: Some("dev".to_string()),
            provenance: PublicationProvenance::LedgerOwned,
            slice_id: Some("architecture".to_string()),
            invocation_id: Some("invocation-original".to_string()),
            invocation_trigger: Some("spawn".to_string()),
            invocation_runtime: Some("codex".to_string()),
            invocation_succession: vec![InvocationSuccession {
                from_invocation_id: "invocation-original".to_string(),
                to_invocation_id: "invocation-resumed".to_string(),
                reason: SuccessionReason::SessionRecreate,
                recorded_at: 1,
            }],
        };

        let evidence = published_head_evidence(Some(&publication)).expect("evidence");

        assert_eq!(evidence.invocation_id, "invocation-original");
        assert_eq!(evidence.succession_invocation_ids, ["invocation-resumed"]);
    }

    #[test]
    fn cleanup_dry_run_reports_candidates_that_would_be_cleaned() {
        let receipt = CleanupReceipt {
            schema_version: 1,
            operation_id: "operation".to_string(),
            plan_id: "plan".to_string(),
            started_at: 1,
            finished_at: 2,
            dry_run: true,
            operator_reason: Some("operator confirmed abandonment".to_string()),
            preserve_unique_commits: true,
            entries: vec![CleanupReceiptEntry {
                candidate_id: "candidate".to_string(),
                agent_name: "leaf-codex".to_string(),
                agent_slug: "feature-codex".to_string(),
                identity_snapshot: None,
                recovered_provenance: None,
                pull_request: None,
                branch: None,
                status: CleanupReceiptStatus::WouldClean,
                actions: vec!["remove_worktree".to_string()],
                reason: None,
                dirty_evidence: None,
                codex_trust: None,
            }],
        };

        let response = cleanup_receipt_response(&receipt);
        assert_eq!(response.cleaned_agents, vec!["leaf-codex"]);
        assert!(response.skipped_agents.is_empty());
        assert!(!response.removed_worktree);
        assert!(!response.removed_agent_dir);
        assert!(response.dry_run);
        assert_eq!(response.operator_reason, "operator confirmed abandonment");
        assert!(response.preserved_unique_commits);
    }

    #[test]
    fn cleanup_response_reports_verified_remote_evidence_and_outcome() {
        let receipt = CleanupReceipt {
            schema_version: 1,
            operation_id: "operation".to_string(),
            plan_id: "plan".to_string(),
            started_at: 1,
            finished_at: 2,
            dry_run: false,
            operator_reason: None,
            preserve_unique_commits: false,
            entries: vec![CleanupReceiptEntry {
                candidate_id: "candidate".to_string(),
                agent_name: "leaf-codex".to_string(),
                agent_slug: "feature-codex".to_string(),
                identity_snapshot: None,
                recovered_provenance: None,
                pull_request: None,
                branch: Some(crate::services::CleanupBranchEvidence {
                    branch: Some("main.feature-codex".to_string()),
                    local_head_sha: Some("local-sha".to_string()),
                    remote_name: Some("origin".to_string()),
                    remote_branch: Some("main.feature-codex".to_string()),
                    remote_head_sha: Some("remote-sha".to_string()),
                    target_branch: Some("main".to_string()),
                    target_head_sha: Some("target-sha".to_string()),
                    merge_commit_reachable: None,
                    local: crate::services::CleanupBranchAction::default(),
                    remote: crate::services::CleanupBranchAction {
                        status: CleanupBranchActionStatus::Deleted,
                        reason: None,
                    },
                }),
                status: CleanupReceiptStatus::Cleaned,
                actions: vec!["delete_remote_branch".to_string()],
                reason: None,
                dirty_evidence: None,
                codex_trust: None,
            }],
        };

        let response = cleanup_receipt_response(&receipt);
        assert_eq!(response.verified_remote_name, "origin");
        assert_eq!(
            response.verified_remote_ref,
            "refs/heads/main.feature-codex"
        );
        assert_eq!(response.verified_remote_head_sha, "remote-sha");
        assert_eq!(response.remote_deletion_outcome, "deleted");
    }

    fn restart_test_pr() -> ForgejoPullRequest {
        ForgejoPullRequest {
            number: PRNumber::new(7),
            url: "https://forgejo.local/pr/7".to_string(),
            title: "Test PR".to_string(),
            body: String::new(),
            head_ref: BranchName::try_from_str("main.feature-codex")
                .expect("literal branch is non-empty"),
            base_ref: BranchName::try_from_str("main").expect("literal branch is non-empty"),
            state: "open".to_string(),
            merged: false,
            head_sha: Some("abc123".to_string()),
            base_sha: None,
            merge_commit_sha: None,
        }
    }

    fn test_handler() -> AgentHandler<crate::services::Services> {
        let services = Arc::new(crate::services::Services::test());
        let service = Arc::new(AgentControlService::new(services.clone()));
        AgentHandler::new(service, services)
    }

    /// A tracing subscriber that appends every event's level and fields to
    /// `sink`, so a test can assert that a failure path was actually reported
    /// rather than returning silently.
    fn capture_subscriber(
        sink: Arc<Mutex<Vec<String>>>,
    ) -> impl tracing::Subscriber + Send + Sync + 'static {
        use std::fmt::Write as _;
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::LookupSpan;

        struct Capture(Arc<Mutex<Vec<String>>>);

        #[derive(Default)]
        struct Fields(String);

        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={:?}", field.name(), value);
            }
        }

        impl<S> Layer<S> for Capture
        where
            S: tracing::Subscriber + for<'a> LookupSpan<'a>,
        {
            fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
                let mut fields = Fields::default();
                event.record(&mut fields);
                self.0.lock().expect("capture lock").push(format!(
                    "LEVEL_{:?}{}",
                    event.metadata().level(),
                    fields.0
                ));
            }
        }

        tracing_subscriber::registry().with(Capture(sink))
    }

    /// The controller classifies a refused spawn by this field alone, so the
    /// typed code must survive into the ledger next to the operator prose.
    #[test]
    fn a_refused_spawn_records_its_machine_code() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut services = crate::services::Services::test();
        services.project_dir = temp.path().to_path_buf();
        services.event_log = Some(Arc::new(
            crate::services::EventLog::open(temp.path().join(".exo/logs")).expect("event log"),
        ));
        let services = Arc::new(services);

        append_spawn_failed(
            &services,
            "root",
            "leaf-a",
            "intent-1",
            &EffectError::custom("worktree.branch_exists", "branch already exists"),
        );

        let records = crate::services::immutable_ledger::LedgerWriter::open_project(temp.path())
            .expect("ledger opens")
            .read_resolved_events()
            .expect("ledger reads");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event.event_type, "agent.spawn_failed");
        assert_eq!(records[0].event.data["code"], "worktree.branch_exists");
        assert_eq!(records[0].event.data["intent_id"], "intent-1");
    }

    #[test]
    fn dirty_tl_preflight_refusal_records_its_preexecution_code() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut services = crate::services::Services::test();
        services.project_dir = temp.path().to_path_buf();
        services.event_log = Some(Arc::new(
            crate::services::EventLog::open(temp.path().join(".exo/logs")).expect("event log"),
        ));
        let services = Arc::new(services);

        append_spawn_failed(
            &services,
            "root",
            "leaf-a",
            "intent-2",
            &EffectError::custom(
                DIRTY_TL_SPAWN_PREFLIGHT_CODE,
                "TL preflight blocked a dirty worktree before spawn",
            ),
        );

        let records = crate::services::immutable_ledger::LedgerWriter::open_project(temp.path())
            .expect("ledger opens")
            .read_resolved_events()
            .expect("ledger reads");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event.data["code"], DIRTY_TL_SPAWN_PREFLIGHT_CODE);
        assert_eq!(records[0].event.data["intent_id"], "intent-2");
    }

    #[tokio::test]
    async fn dirty_tl_spawn_preflight_records_the_real_leaf_and_worker_refusals() {
        let temp = tempfile::tempdir().expect("temp dir");
        let project_dir = temp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(project_dir)
                .output()
                .expect("run Git setup");
            assert!(output.status.success(), "Git setup failed: {args:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Preflight Test"]);
        git(&["config", "user.email", "preflight@example.invalid"]);
        std::fs::write(project_dir.join(".gitignore"), ".exo/\n").expect("write ignore file");
        std::fs::write(project_dir.join("tracked.txt"), "clean\n").expect("write tracked file");
        git(&["add", "-A"]);
        git(&["commit", "-m", "preflight test baseline"]);
        std::fs::write(project_dir.join("tracked.txt"), "dirty\n").expect("dirty source worktree");

        let event_log = Arc::new(
            crate::services::EventLog::open(project_dir.join(".exo/logs")).expect("open event log"),
        );
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.event_log = Some(event_log);
        let services = Arc::new(services);
        let handler = AgentHandler::new(
            Arc::new(AgentControlService::new(services.clone())),
            services,
        );
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root").expect("root identity"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project_dir.to_path_buf(),
        };

        let leaf_result = handler
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    branch_name: "main.leaf-a".to_string(),
                    intent_id: "leaf-preflight-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await;
        let worker_result = handler
            .spawn_worker(
                SpawnWorkerRequest {
                    name: "worker-a".to_string(),
                    intent_id: "worker-preflight-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await;
        assert!(matches!(
            leaf_result,
            Err(EffectError::Custom { ref code, .. }) if code == DIRTY_TL_SPAWN_PREFLIGHT_CODE
        ));
        assert!(matches!(
            worker_result,
            Err(EffectError::Custom { ref code, .. }) if code == DIRTY_TL_SPAWN_PREFLIGHT_CODE
        ));

        let records = crate::services::immutable_ledger::LedgerWriter::open_project(project_dir)
            .expect("ledger opens")
            .read_resolved_events()
            .expect("ledger reads");
        assert_eq!(records.len(), 2);
        for (record, (child, intent)) in records.iter().zip([
            ("main.leaf-a", "leaf-preflight-intent"),
            ("worker-a", "worker-preflight-intent"),
        ]) {
            assert_eq!(record.event.event_type, "agent.spawn_failed");
            assert_eq!(record.event.data["code"], DIRTY_TL_SPAWN_PREFLIGHT_CODE);
            assert_eq!(record.event.data["child_agent"], child);
            assert_eq!(record.event.data["intent_id"], intent);
        }
        assert!(!project_dir.join(".exo/agents/worker-a").exists());
        assert!(!project_dir.join(".exo/agents/main.leaf-a").exists());
    }

    #[tokio::test]
    async fn dirty_resume_preflight_records_the_resolved_owner_when_branch_name_is_empty() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const OWNER: &str = "leaf-codex";
        const PR_NUMBER: u64 = 46;
        const HEAD_SHA: &str = "resume-head-46";

        let temp = tempfile::tempdir().expect("temp dir");
        let project_dir = temp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(project_dir)
                .output()
                .expect("run Git setup");
            assert!(output.status.success(), "Git setup failed: {args:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Resume Preflight Test"]);
        git(&["config", "user.email", "resume-preflight@example.invalid"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://forgejo.invalid/owner/repo.git",
        ]);
        std::fs::write(project_dir.join(".gitignore"), ".exo/\n").expect("write ignore file");
        std::fs::write(project_dir.join("tracked.txt"), "clean\n").expect("write tracked file");
        git(&["add", "-A"]);
        git(&["commit", "-m", "resume preflight baseline"]);
        std::fs::write(project_dir.join("tracked.txt"), "dirty\n").expect("dirty source worktree");

        let forgejo = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/owner/repo/pulls/46"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": PR_NUMBER,
                "html_url": "https://forgejo.invalid/owner/repo/pulls/46",
                "title": "Resume existing owner",
                "body": "",
                "state": "open",
                "head": { "ref": "main.leaf-codex", "sha": HEAD_SHA },
                "base": { "ref": "main", "sha": "base-46" }
            })))
            .mount(&forgejo)
            .await;

        let event_log = Arc::new(
            crate::services::EventLog::open(project_dir.join(".exo/logs")).expect("open event log"),
        );
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.event_log = Some(event_log);
        services.forgejo_client = Some(
            crate::services::forgejo::ForgejoClient::new(&forgejo.uri(), "test-token")
                .expect("construct fake Forgejo client"),
        );
        services
            .agent_resolver
            .register(AgentIdentityRecord {
                agent_name: AgentName::try_from_str(OWNER).expect("owner name"),
                slug: Slug::try_from_str("leaf").expect("owner slug"),
                agent_type: ServiceAgentType::Codex,
                birth_branch: BirthBranch::try_from_str("main.leaf-codex").expect("owner branch"),
                parent_branch: BirthBranch::try_from_str("main").expect("parent branch"),
                working_dir: PathBuf::from(format!(".exo/agents/{OWNER}")),
                display_name: OWNER.to_string(),
                topology: Topology::WorktreePerAgent,
                model: None,
                effort: None,
                role_route: None,
                ledger_owned: true,
                slice_id: Some("issue-814".to_string()),
            })
            .await
            .expect("register authoritative resume owner");
        let services = Arc::new(services);
        let handler = AgentHandler::new(
            Arc::new(AgentControlService::new(services.clone())),
            services,
        );
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project_dir.to_path_buf(),
        };

        let result = handler
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    task: "Resume the existing owner".to_string(),
                    resume_pr_number: PR_NUMBER,
                    expected_head_sha: HEAD_SHA.to_string(),
                    intent_id: "resume-preflight-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await;
        assert!(matches!(
            result,
            Err(EffectError::Custom { ref code, .. }) if code == DIRTY_TL_SPAWN_PREFLIGHT_CODE
        ));

        let records = crate::services::immutable_ledger::LedgerWriter::open_project(project_dir)
            .expect("ledger opens")
            .read_resolved_events()
            .expect("ledger reads");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event.event_type, "agent.spawn_failed");
        assert_eq!(records[0].event.data["code"], DIRTY_TL_SPAWN_PREFLIGHT_CODE);
        assert_eq!(records[0].event.data["child_agent"], OWNER);
        assert_eq!(
            records[0].event.data["intent_id"],
            "resume-preflight-intent"
        );
        assert!(!project_dir
            .join(".exo/agents")
            .join(OWNER)
            .join("invocation.json")
            .exists());
    }

    #[test]
    fn an_untyped_refusal_records_no_code_rather_than_a_guess() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut services = crate::services::Services::test();
        services.project_dir = temp.path().to_path_buf();
        services.event_log = Some(Arc::new(
            crate::services::EventLog::open(temp.path().join(".exo/logs")).expect("event log"),
        ));
        let services = Arc::new(services);

        append_spawn_failed(
            &services,
            "root",
            "leaf-a",
            "intent-1",
            &EffectError::invalid_input("branch_name is required"),
        );

        let records = crate::services::immutable_ledger::LedgerWriter::open_project(temp.path())
            .expect("ledger opens")
            .read_resolved_events()
            .expect("ledger reads");
        assert_eq!(records.len(), 1);
        assert!(
            records[0].event.data["code"].is_null(),
            "an untyped refusal must leave the code absent, never inferred from prose"
        );
    }

    /// A refusal the controller cannot read is a silent loss of the only
    /// durable evidence it classifies from, so the missing write must be loud
    /// and must name the child, the intent, and the code.
    #[test]
    fn a_refusal_without_an_event_log_is_reported_loudly() {
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let _guard = tracing::subscriber::set_default(capture_subscriber(captured.clone()));
        let services = Arc::new(crate::services::Services::test());

        append_spawn_failed(
            &services,
            "root",
            "leaf-a",
            "intent-1",
            &EffectError::custom("worktree.branch_exists", "branch already exists"),
        );

        let records = captured.lock().expect("capture lock");
        let refusal = records
            .iter()
            .find(|message| message.contains("leaf-a"))
            .expect("the unrecorded refusal must be reported, not dropped");
        assert!(refusal.contains("Level(Error)"), "{refusal}");
        assert!(refusal.contains("intent-1"), "{refusal}");
        assert!(refusal.contains("worktree.branch_exists"), "{refusal}");
    }

    #[test]
    fn an_untyped_refusal_reports_no_code_rather_than_a_guess() {
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let _guard = tracing::subscriber::set_default(capture_subscriber(captured.clone()));
        let services = Arc::new(crate::services::Services::test());

        append_spawn_failed(
            &services,
            "root",
            "leaf-a",
            "intent-1",
            &EffectError::invalid_input("branch_name is required"),
        );

        let records = captured.lock().expect("capture lock");
        let refusal = records
            .iter()
            .find(|message| message.contains("leaf-a"))
            .expect("the unrecorded refusal must be reported, not dropped");
        assert!(refusal.contains("untyped"), "{refusal}");
    }

    async fn ownership_services(
        publication: &PublishedHead,
        current_invocation_id: &str,
        identity_slice_id: Option<&str>,
    ) -> (tempfile::TempDir, crate::services::Services) {
        let temp_dir = tempfile::tempdir().expect("ownership fixture directory");
        let project_dir = temp_dir.path();
        let agent_dir = project_dir.join(".exo/agents/leaf-codex");
        std::fs::create_dir_all(&agent_dir).expect("create ownership agent directory");
        let identity = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("leaf-codex").expect("agent name"),
            slug: Slug::try_from_str("feat-codex").expect("agent slug"),
            agent_type: ServiceAgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.feature-codex").expect("birth branch"),
            parent_branch: BirthBranch::try_from_str("main").expect("parent branch"),
            working_dir: PathBuf::from(".exo/worktrees/leaf-codex"),
            display_name: "leaf-codex".to_string(),
            topology: Topology::WorktreePerAgent,
            model: None,
            effort: None,
            role_route: None,
            ledger_owned: true,
            slice_id: identity_slice_id.map(str::to_owned),
        };
        std::fs::write(
            agent_dir.join("identity.json"),
            serde_json::to_vec_pretty(&identity).expect("serialize identity"),
        )
        .expect("write identity");

        let record = crate::services::agent_control::start_invocation(
            &agent_dir,
            ServiceAgentType::Codex,
            InvocationTrigger::Spawn,
            RoutingInfo::window(
                crate::services::tmux_ipc::WindowId::parse("@42").expect("window id"),
            ),
            Some(publication.pr_number),
            Some(publication.head_sha.clone()),
        )
        .await
        .expect("start fixture invocation");
        let mut record = serde_json::to_value(record).expect("serialize invocation");
        record["invocation_id"] = serde_json::json!(current_invocation_id);
        record["runtime_agent_id"] = serde_json::json!("leaf-codex");
        record["slice_id"] = serde_json::to_value(identity_slice_id).expect("serialize slice");
        record["branch"] = serde_json::json!("main.feature-codex");
        std::fs::write(
            agent_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&record).expect("serialize fixture invocation"),
        )
        .expect("write invocation");

        std::fs::create_dir_all(project_dir.join(".exo")).expect("create project Exo directory");
        std::fs::write(
            project_dir.join(".exo/published-heads.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 2,
                "heads": [publication],
            }))
            .expect("serialize publication"),
        )
        .expect("write publication");

        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.agent_resolver =
            Arc::new(crate::services::AgentResolver::load(project_dir.to_path_buf()).await);
        (temp_dir, services)
    }

    fn ownership_publication(slice_id: Option<&str>) -> PublishedHead {
        PublishedHead {
            pr_number: 43,
            head_branch: "main.feature-codex".to_string(),
            base_branch: "main".to_string(),
            head_sha: "head-sha".to_string(),
            author_agent: Some("leaf-codex".to_string()),
            author_role: Some("dev".to_string()),
            provenance: PublicationProvenance::LedgerOwned,
            slice_id: slice_id.map(str::to_owned),
            invocation_id: Some("invocation-1".to_string()),
            invocation_trigger: None,
            invocation_runtime: None,
            invocation_succession: Vec::new(),
        }
    }

    #[tokio::test]
    async fn publication_ownership_status_accepts_fanout_current_invocation() {
        let mut publication = ownership_publication(Some("slice-a"));
        for (recorded_at, to_invocation_id) in [
            (1, "invocation-2"),
            (2, "invocation-3"),
            (3, "invocation-4"),
            (4, "invocation-5"),
        ] {
            publication.invocation_succession.push(
                crate::services::pr_registry::InvocationSuccession {
                    from_invocation_id: "invocation-1".to_string(),
                    to_invocation_id: to_invocation_id.to_string(),
                    reason: crate::services::pr_registry::SuccessionReason::SessionRecreate,
                    recorded_at,
                },
            );
        }
        let (_temp_dir, services) =
            ownership_services(&publication, "invocation-5", Some("slice-a")).await;
        let verified = crate::services::pr_registry::verified_current_publication(
            services.project_dir(),
            services.agent_resolver(),
            publication.pr_number,
            &publication.head_branch,
            &publication.base_branch,
            &publication.head_sha,
        )
        .await
        .expect("fan-out succession reaches the current invocation");
        assert_eq!(verified.owner, "leaf-codex");
        assert_eq!(verified.publication.head_sha, publication.head_sha);
    }

    #[tokio::test]
    async fn publication_ownership_status_rejects_unrelated_successor_component() {
        let mut publication = ownership_publication(Some("slice-a"));
        publication.invocation_succession.push(
            crate::services::pr_registry::InvocationSuccession {
                from_invocation_id: "unrelated-root".to_string(),
                to_invocation_id: "invocation-unrelated".to_string(),
                reason: crate::services::pr_registry::SuccessionReason::SessionRecreate,
                recorded_at: 1,
            },
        );
        let (_temp_dir, services) =
            ownership_services(&publication, "invocation-unrelated", Some("slice-a")).await;
        let error = crate::services::pr_registry::verified_current_publication(
            services.project_dir(),
            services.agent_resolver(),
            publication.pr_number,
            &publication.head_branch,
            &publication.base_branch,
            &publication.head_sha,
        )
        .await
        .expect_err("an unrelated succession component must not verify");
        assert!(error.to_string().contains("no recorded succession"));
    }

    #[test]
    fn tl_spawn_preflight_excludes_runtime_state_but_blocks_source_changes() {
        let report = classify_spawn_preflight_entries(
            vec![
                ".chainlink/issues.db".to_string(),
                ".exo/tl-loop/root/run.json".to_string(),
                "src/lib.rs".to_string(),
            ],
            vec![".chainlink/".to_string(), ".exo/".to_string()],
        );

        assert_eq!(
            report.excluded,
            vec![
                ".chainlink/issues.db".to_string(),
                ".exo/tl-loop/root/run.json".to_string()
            ]
        );
        assert_eq!(report.blocking, vec!["src/lib.rs"]);
        let message = dirty_worktree_message(&report.blocking);
        assert!(message.contains("src/lib.rs"));
        assert!(!message.contains("issues.db"));
    }

    #[test]
    fn tl_spawn_preflight_runtime_paths_are_normalized_and_fail_closed() {
        assert_eq!(
            crate::services::normalize_tl_preflight_runtime_path(" ./runtime/state/ "),
            Ok("runtime/state/".to_string())
        );
        assert!(crate::services::normalize_tl_preflight_runtime_path("/absolute/path").is_err());
        assert!(crate::services::normalize_tl_preflight_runtime_path("runtime/../source").is_err());
        assert!(runtime_path_is_excluded(
            "./runtime/state/record.json",
            &["runtime/state/".to_string()]
        ));
    }

    #[tokio::test]
    #[serial]
    async fn spawn_worker_effect_persists_intent_before_tmux_and_emits_ledger_event() {
        let tmux_available = Command::new("tmux")
            .arg("-V")
            .output()
            .await
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !tmux_available {
            return;
        }

        let temp_dir = tempfile::tempdir().expect("temporary project directory");
        let project_dir = temp_dir.path().join("project");
        std::fs::create_dir_all(&project_dir).expect("create fixture project directory");
        init_fixture_git_repository(&project_dir).expect("initialize fixture repository");
        std::fs::write(project_dir.join(".gitignore"), ".exo/\n").expect("write fixture gitignore");
        let git_status = Command::new("git")
            .args(["-C", project_dir.to_str().unwrap(), "add", ".gitignore"])
            .output()
            .await
            .expect("stage fixture gitignore");
        assert!(git_status.status.success());
        let git_commit = Command::new("git")
            .args([
                "-C",
                project_dir.to_str().unwrap(),
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=ExoMonad Test",
                "commit",
                "-m",
                "fixture",
            ])
            .output()
            .await
            .expect("commit fixture gitignore");
        assert!(git_commit.status.success());

        let fake_bin = temp_dir.path().join("fake-bin");
        std::fs::create_dir_all(&fake_bin).expect("create fake runtime directory");
        let marker = project_dir.join("dispatch-marker");
        let fake_codex = fake_bin.join("codex");
        std::fs::write(
            &fake_codex,
            format!(
                "#!/bin/sh\nproject_dir=$(dirname \"$CHAINLINK_DB\")\nintent=\"$project_dir/.exo/agents/worker-codex/dispatch_intent\"\nif [ -f \"$intent\" ]; then printf '%s' \"$intent\" > \"{}\"; else printf '%s' missing > \"{}\"; fi\nsleep 30\n",
                marker.display(),
                marker.display()
            ),
        )
        .expect("write fake runtime");
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755))
            .expect("make fake runtime executable");
        let fake_shell = temp_dir.path().join("fake-shell");
        std::fs::write(
            &fake_shell,
            "#!/bin/sh\nif [ \"$1\" = \"-l\" ]; then shift; fi\nif [ \"$1\" = \"-c\" ]; then exec /bin/sh -c \"$2\"; fi\nexec /bin/sh \"$@\"\n",
        )
        .expect("write fake shell");
        std::fs::set_permissions(&fake_shell, std::fs::Permissions::from_mode(0o755))
            .expect("make fake shell executable");

        let old_path = std::env::var_os("PATH");
        let old_shell = std::env::var_os("SHELL");
        std::env::set_var("SHELL", &fake_shell);
        let mut path = std::ffi::OsString::from(&fake_bin);
        path.push(":");
        path.push(old_path.as_deref().unwrap_or_default());
        std::env::set_var("PATH", path);

        let server = TmuxTestServer::new();
        let session = format!("exo-dispatch-handler-{}", std::process::id());
        let session_status = server
            .command()
            .args([
                "new-session",
                "-d",
                "-s",
                &session,
                "-n",
                "TL",
                "sh",
                "-c",
                "sleep 300",
            ])
            .status()
            .expect("create test tmux session");
        assert!(session_status.success());
        let path_for_tmux = std::env::var("PATH").expect("test PATH");
        let tmux_path_status = server
            .command()
            .args(["set-environment", "-g", "PATH", &path_for_tmux])
            .status()
            .expect("set test tmux PATH");
        assert!(tmux_path_status.success());

        let event_log = Arc::new(
            crate::services::event_log::EventLog::open(project_dir.join(".exo/logs"))
                .expect("open event log"),
        );
        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.to_path_buf();
        services.git_wt = Arc::new(crate::services::git_worktree::GitWorktreeService::new(
            project_dir.to_path_buf(),
        ));
        services.event_log = Some(event_log.clone());
        let services = Arc::new(services);
        let service = Arc::new(
            AgentControlService::new(services.clone())
                .with_tmux_session(session.clone())
                .with_birth_branch(BirthBranch::try_from_str("main").expect("main branch"))
                .with_spawn_agent_type(ServiceAgentType::Codex),
        );
        let handler = AgentHandler::new(service, services);
        let ctx = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root").expect("root identity"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project_dir.to_path_buf(),
        };
        let request = SpawnWorkerRequest {
            name: "worker".to_string(),
            prompt: "exercise correlated dispatch".to_string(),
            permission_mode: String::new(),
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            agent_type: AgentType::Codex as i32,
            intent_id: "intent-live-handler".to_string(),
            model: String::new(),
            role_route: None,
        };

        let response = handler
            .handle("agent.spawn_worker", &request.encode_to_vec(), &ctx)
            .await
            .expect("spawn effect succeeds");
        let response = SpawnWorkerResponse::decode(response.as_slice()).expect("decode response");
        assert_eq!(
            response.agent.as_ref().map(|agent| agent.id.as_str()),
            Some("worker-codex")
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "fake runtime did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read dispatch marker"),
            project_dir
                .join(".exo/agents/worker-codex/dispatch_intent")
                .display()
                .to_string()
        );

        let events = event_log.ledger().read_events().expect("read event ledger");
        let spawned = events
            .iter()
            .find(|entry| entry.event.event_type == "agent.spawned")
            .expect("handler emits authoritative spawn event");
        assert_eq!(spawned.event.data["child_agent"], "worker-codex");
        assert_eq!(spawned.event.data["intent_id"], "intent-live-handler");
        // The dispatch confirmation boundary has to name the durable invocation
        // it proves: the controller records that identity on the slice, and
        // every publication the slice files is bound back to it. A spawn row
        // without it confirms a dispatch whose publications can never bind.
        let invocation_record =
            std::fs::read_to_string(project_dir.join(".exo/agents/worker-codex/invocation.json"))
                .expect("spawn persists a durable invocation record");
        let record: serde_json::Value =
            serde_json::from_str(&invocation_record).expect("invocation record is JSON");
        let invocation_id = record
            .get("invocation_id")
            .and_then(serde_json::Value::as_str)
            .expect("invocation record names its invocation");
        assert_eq!(
            spawned.event.data["invocation_id"].as_str(),
            Some(invocation_id),
            "agent.spawned must carry the invocation that owns this dispatch"
        );

        if let Some(old_path) = old_path {
            std::env::set_var("PATH", old_path);
        } else {
            std::env::remove_var("PATH");
        }
        if let Some(old_shell) = old_shell {
            std::env::set_var("SHELL", old_shell);
        } else {
            std::env::remove_var("SHELL");
        }
    }

    #[test]
    fn test_namespace() {
        let handler = test_handler();
        assert_eq!(handler.namespace(), "agent");
    }

    #[test]
    fn test_convert_agent_type() {
        assert_eq!(
            convert_agent_type(AgentType::Claude).unwrap(),
            ServiceAgentType::Claude
        );
        assert_eq!(
            convert_agent_type(AgentType::Codex).unwrap(),
            ServiceAgentType::Codex
        );
        assert_eq!(
            convert_agent_type(AgentType::Codex).unwrap(),
            ServiceAgentType::Codex
        );
        assert!(convert_agent_type(AgentType::Unspecified).is_err());
    }

    #[test]
    fn referenced_pr_number_requires_an_explicit_pr_marker() {
        assert_eq!(
            referenced_pr_number("Fix PR #104 review comments"),
            Some(104)
        );
        assert_eq!(referenced_pr_number("Repair pull request #7"), Some(7));
        assert_eq!(referenced_pr_number("resume PR#56 after review"), Some(56));
        assert_eq!(referenced_pr_number("Implement issue #104"), None);
        assert_eq!(referenced_pr_number("Fix PR #"), None);
        assert_eq!(referenced_pr_number("Fix PR #104foo"), None);
    }

    #[test]
    fn concise_task_summary_skips_blank_lines_and_bounds_length() {
        assert_eq!(
            concise_task_summary("\n\n  fix the flaky test\nmore"),
            "fix the flaky test"
        );
        assert_eq!(concise_task_summary(""), "");
        let long_line = "x".repeat(500);
        assert_eq!(concise_task_summary(&long_line).chars().count(), 160);
    }

    #[test]
    fn spawned_child_capture_reports_branch_when_present() {
        let capture = spawned_child_capture(
            "leaf-1-codex",
            "codex",
            "main.leaf-1",
            "leaf_subtree",
            Some("gpt-5.6-luna"),
            Some("xhigh"),
            "worktree_per_agent",
        );
        assert_eq!(capture.kind, MemoryKind::SpawnedChild);
        assert!(capture.summary.contains("leaf-1-codex"));
        assert!(capture.summary.contains("main.leaf-1"));
        let metadata = capture.metadata.expect("metadata present");
        assert_eq!(metadata["agent_id"], "leaf-1-codex");
        assert_eq!(metadata["agent_type"], "codex");
        assert_eq!(metadata["branch"], "main.leaf-1");
        assert_eq!(metadata["spawn_type"], "leaf_subtree");
        assert_eq!(metadata["model"], "gpt-5.6-luna");
        assert_eq!(metadata["effort"], "xhigh");
        assert_eq!(metadata["topology"], "worktree_per_agent");
    }

    #[test]
    fn spawned_child_capture_omits_branch_for_workers() {
        let capture = spawned_child_capture(
            "worker-1-codex",
            "codex",
            "",
            "worker",
            None,
            None,
            "shared_dir",
        );
        assert!(capture.summary.contains("worker-1-codex"));
        assert!(!capture.summary.contains("branch"));
        let metadata = capture.metadata.expect("metadata present");
        assert_eq!(metadata["branch"], "");
        assert_eq!(metadata["spawn_type"], "worker");
        assert!(metadata["model"].is_null());
        assert!(metadata["effort"].is_null());
        assert_eq!(metadata["topology"], "shared_dir");
    }

    #[test]
    fn resume_fix_direction_capture_bounds_task_text_and_carries_references() {
        let capture = resume_fix_direction_capture(
            104,
            "abc123",
            "leaf-1-codex",
            "main.leaf-1",
            "address review feedback\nwith extra detail",
            Some("gpt-5.6-luna"),
            Some("xhigh"),
            "worktree_per_agent",
        );
        assert_eq!(capture.kind, MemoryKind::FixDirection);
        assert!(capture.summary.contains("PR #104"));
        assert!(capture.summary.contains("leaf-1-codex"));
        assert!(capture.summary.contains("address review feedback"));
        assert!(!capture.summary.contains("with extra detail"));
        let metadata = capture.metadata.expect("metadata present");
        assert_eq!(metadata["pr_number"], 104);
        assert_eq!(metadata["head_sha"], "abc123");
        assert_eq!(metadata["owner"], "leaf-1-codex");
        assert_eq!(metadata["branch"], "main.leaf-1");
        assert_eq!(metadata["model"], "gpt-5.6-luna");
        assert_eq!(metadata["effort"], "xhigh");
        assert_eq!(metadata["topology"], "worktree_per_agent");
    }

    fn memory_test_context() -> crate::effects::EffectContext {
        crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("leaf-1-codex").expect("literal is valid"),
            birth_branch: BirthBranch::try_from_str("main.leaf-1").expect("literal is valid"),
            working_dir: std::path::PathBuf::from("."),
        }
    }

    #[test]
    fn spawn_and_resume_captures_append_bounded_records_on_success() {
        let handler = test_handler();
        let ctx = memory_test_context();

        let spawned_id = capture_memory(
            &ctx,
            handler.ctx.as_ref(),
            spawned_child_capture(
                "leaf-1-codex",
                "codex",
                "main.leaf-1",
                "leaf_subtree",
                Some("gpt-5.6-luna"),
                Some("xhigh"),
                "worktree_per_agent",
            ),
        );
        assert!(spawned_id.is_some());

        let fix_id = capture_memory(
            &ctx,
            handler.ctx.as_ref(),
            resume_fix_direction_capture(
                104,
                "abc123",
                "leaf-1-codex",
                "main.leaf-1",
                "address review feedback",
                Some("gpt-5.6-luna"),
                Some("xhigh"),
                "worktree_per_agent",
            ),
        );
        assert!(fix_id.is_some());

        let records = handler
            .ctx
            .session_memory()
            .list(crate::services::MemoryFilter::default())
            .expect("list succeeds");
        assert_eq!(records.len(), 2);
        assert!(records.iter().any(|r| r.kind == MemoryKind::SpawnedChild));
        assert!(records.iter().any(|r| r.kind == MemoryKind::FixDirection));
    }

    #[test]
    fn spawn_and_resume_captures_are_fail_open_on_append_failure() {
        let handler = test_handler();
        let ctx = memory_test_context();

        // An out-of-range importance is rejected by the ledger's append
        // validation; capture_memory must swallow that failure and return
        // None rather than surface it to the caller.
        let mut invalid_spawned = spawned_child_capture(
            "leaf-1-codex",
            "codex",
            "main.leaf-1",
            "leaf_subtree",
            Some("gpt-5.6-luna"),
            Some("xhigh"),
            "worktree_per_agent",
        );
        invalid_spawned.importance = 101;
        assert_eq!(
            capture_memory(&ctx, handler.ctx.as_ref(), invalid_spawned),
            None
        );

        let mut invalid_fix = resume_fix_direction_capture(
            104,
            "abc123",
            "leaf-1-codex",
            "main.leaf-1",
            "address review feedback",
            None,
            None,
            "worktree_per_agent",
        );
        invalid_fix.importance = 101;
        assert_eq!(
            capture_memory(&ctx, handler.ctx.as_ref(), invalid_fix),
            None
        );

        let records = handler
            .ctx
            .session_memory()
            .list(crate::services::MemoryFilter::default())
            .expect("list succeeds");
        assert!(records.is_empty());
    }

    fn resume_request() -> SpawnLeafSubtreeRequest {
        SpawnLeafSubtreeRequest {
            task: "address review feedback".to_string(),
            resume_pr_number: 104,
            expected_head_sha: "abc123".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn resume_request_requires_host_resolved_identity() {
        assert!(validate_resume_request(&resume_request()).is_ok());

        let mut missing_sha = resume_request();
        missing_sha.expected_head_sha.clear();
        assert!(validate_resume_request(&missing_sha).is_err());

        let mut caller_named_branch = resume_request();
        caller_named_branch.branch_name = "invented-fix-opencode".to_string();
        let error = validate_resume_request(&caller_named_branch)
            .unwrap_err()
            .to_string();
        assert!(error.contains("branch_name must be omitted"));

        let mut caller_selected_runtime = resume_request();
        caller_selected_runtime.agent_type = AgentType::Codex as i32;
        assert!(validate_resume_request(&caller_selected_runtime).is_err());
    }

    fn blocked_resume_request() -> SpawnLeafSubtreeRequest {
        SpawnLeafSubtreeRequest {
            task: "continue the blocked task".to_string(),
            blocked_issue_id: 949,
            expected_invocation_id: "invocation-1".to_string(),
            expected_branch: "main.leaf".to_string(),
            expected_worktree_fingerprint: "sha256:abc".to_string(),
            human_approved: true,
            ..Default::default()
        }
    }

    fn blocked_resume_launch_fixture() -> (AgentIdentityRecord, InvocationRecord) {
        let owner = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("issue-814-opencode").unwrap(),
            slug: Slug::try_from_str("issue-814").unwrap(),
            agent_type: ServiceAgentType::Codex,
            birth_branch: BirthBranch::try_from_str("main.kani.issue-814-opencode").unwrap(),
            parent_branch: BirthBranch::try_from_str("main.kani").unwrap(),
            working_dir: PathBuf::from(".exo/worktrees/issue-814-opencode"),
            display_name: "🤖 issue-814".to_string(),
            topology: Topology::WorktreePerAgent,
            model: Some("gpt-6-luna".to_string()),
            effort: Some("xhigh".to_string()),
            role_route: None,
            ledger_owned: true,
            slice_id: Some("issue-814-substitution-model-kani".to_string()),
        };
        let invocation = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: "resumed-invocation".to_string(),
            runtime: ServiceAgentType::Codex,
            trigger: InvocationTrigger::ResumeBlocked,
            mode: crate::services::agent_control::InvocationMode::OneShot,
            routing: crate::domain::RoutingInfo {
                window_id: None,
                pane_id: None,
                parent_tab: None,
                owner_agent_id: None,
                owner_invocation_id: None,
                owner_generation: None,
            },
            started_at: 10,
            ended_at: None,
            status: InvocationStatus::Running,
            exit_code: None,
            pr_number: None,
            head_sha: None,
            model: Some("gpt-6-luna".to_string()),
            effort: Some("xhigh".to_string()),
            prior_invocation_id: Some("prior-invocation".to_string()),
            recovery_round: 1,
            authorization_source: Some(
                crate::services::agent_control::RecoveryAuthorization::HumanApproved,
            ),
            generation: 3,
            controller_epoch: None,
            runtime_agent_id: Some("issue-814-opencode".to_string()),
            slice_id: Some("issue-814-substitution-model-kani".to_string()),
            branch: Some("main.kani.issue-814-opencode".to_string()),
            worktree: Some(".exo/worktrees/issue-814-opencode".to_string()),
            exit_reason: None,
            exit_classification: None,
            stderr_tail: None,
            role_route: None,
            usage: None,
        };
        (owner, invocation)
    }

    #[test]
    fn blocked_resume_records_one_authoritative_spawn_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let log = crate::services::EventLog::open(temp.path().join(".exo/logs")).unwrap();
        let (owner, invocation) = blocked_resume_launch_fixture();
        record_blocked_resume_launch(
            &log,
            "kani",
            &owner,
            &invocation,
            "blocked-resume:intent",
            "main.kani.issue-814-opencode",
        )
        .unwrap();
        record_blocked_resume_launch(
            &log,
            "kani",
            &owner,
            &invocation,
            "blocked-resume:intent",
            "main.kani.issue-814-opencode",
        )
        .unwrap();

        let rows = log.ledger().read_events().unwrap();
        let launches = rows
            .iter()
            .filter(|record| {
                record.event.event_type == "agent.spawned"
                    && record
                        .event
                        .data
                        .get("invocation_id")
                        .and_then(|value| value.as_str())
                        == Some("resumed-invocation")
            })
            .collect::<Vec<_>>();
        assert_eq!(launches.len(), 1, "adoption must not repeat the launch row");
        let launch = &launches[0].event;
        assert_eq!(launch.agent_id.as_deref(), Some("kani"));
        assert_eq!(launch.invocation_id.as_deref(), Some("resumed-invocation"));
        assert_eq!(
            launch
                .data
                .get("intent_id")
                .and_then(|value| value.as_str()),
            Some("blocked-resume:intent")
        );
        assert_eq!(
            launch
                .data
                .get("child_agent")
                .and_then(|value| value.as_str()),
            Some("issue-814-opencode")
        );
        assert_eq!(
            launch.data.get("branch").and_then(|value| value.as_str()),
            Some("main.kani.issue-814-opencode")
        );
        assert_eq!(
            launch
                .data
                .get("agent_type")
                .and_then(|value| value.as_str()),
            Some("codex")
        );
        assert_eq!(
            launch.data.get("model").and_then(|value| value.as_str()),
            Some("gpt-6-luna")
        );
        assert_eq!(
            launch.data.get("effort").and_then(|value| value.as_str()),
            Some("xhigh")
        );
    }

    #[test]
    fn blocked_resume_refuses_to_append_when_the_ledger_is_unreadable() {
        let temp = tempfile::tempdir().unwrap();
        let log = crate::services::EventLog::open(temp.path().join(".exo/logs")).unwrap();
        let (owner, invocation) = blocked_resume_launch_fixture();
        let segment = log
            .ledger()
            .segments_dir()
            .join("segment-000000000000.jsonl");
        std::fs::write(&segment, b"{not valid json\n").unwrap();

        let error = record_blocked_resume_launch(
            &log,
            "kani",
            &owner,
            &invocation,
            "blocked-resume:intent",
            "main.kani.issue-814-opencode",
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("ledger is unreadable"));
        assert_eq!(
            std::fs::read(&segment).unwrap(),
            b"{not valid json\n",
            "an unreadable ledger must not gain a second launch row"
        );
    }

    #[test]
    fn blocked_resume_reports_a_failed_launch_append() {
        let temp = tempfile::tempdir().unwrap();
        let log = crate::services::EventLog::open(temp.path().join(".exo/logs")).unwrap();
        let (owner, invocation) = blocked_resume_launch_fixture();
        std::fs::create_dir(log.ledger().segments_dir().join(".append.lock")).unwrap();

        let error = record_blocked_resume_launch(
            &log,
            "kani",
            &owner,
            &invocation,
            "blocked-resume:intent",
            "main.kani.issue-814-opencode",
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("launch confirmation could not be recorded"));
        let appended = std::fs::read_dir(log.ledger().segments_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
            .count();
        assert_eq!(appended, 0, "a failed append must not report a launch row");
    }

    #[test]
    fn blocked_resume_requires_all_host_proofs_and_human_approval() {
        assert!(validate_blocked_resume_request(&blocked_resume_request()).is_ok());

        let mut missing_issue = blocked_resume_request();
        missing_issue.blocked_issue_id = 0;
        assert!(validate_blocked_resume_request(&missing_issue).is_err());

        let mut missing_invocation = blocked_resume_request();
        missing_invocation.expected_invocation_id.clear();
        assert!(validate_blocked_resume_request(&missing_invocation).is_err());

        let mut unapproved = blocked_resume_request();
        unapproved.human_approved = false;
        assert!(validate_blocked_resume_request(&unapproved).is_err());

        let mut caller_selected_identity = blocked_resume_request();
        caller_selected_identity.branch_name = "invented-branch".to_string();
        assert!(validate_blocked_resume_request(&caller_selected_identity).is_err());

        let mut caller_selected_intent = blocked_resume_request();
        caller_selected_intent.intent_id = "caller-intent".to_string();
        let error = validate_blocked_resume_request(&caller_selected_intent)
            .unwrap_err()
            .to_string();
        assert!(error.contains("intent is host-owned"));
    }

    /// The adoption receipt is host audit evidence. When a later dispatch intent
    /// adopts the same already-launched successor, the handler's adoption
    /// receipt step must succeed instead of mapping the receipt to
    /// `invalid_input`, while a receipt owned by another invocation stays a
    /// conflict.
    #[tokio::test]
    async fn blocked_resume_adoption_accepts_a_second_dispatch_intent() {
        let temp = tempfile::tempdir().expect("temp dir");
        let agent_dir = temp.path().join("owner");
        tokio::fs::create_dir_all(&agent_dir)
            .await
            .expect("agent dir");
        let record = crate::services::agent_control::start_invocation(
            &agent_dir,
            ServiceAgentType::OpenCode,
            InvocationTrigger::ResumeBlocked,
            RoutingInfo::window(
                crate::services::tmux_ipc::WindowId::parse("@42").expect("window id"),
            ),
            None,
            None,
        )
        .await
        .expect("start invocation");

        record_blocked_resume_adoption_receipt(
            &agent_dir,
            &record.invocation_id,
            "blocked-resume:first",
        )
        .await
        .expect("the first adoption receipt is recorded");
        record_blocked_resume_adoption_receipt(
            &agent_dir,
            &record.invocation_id,
            "blocked-resume:second",
        )
        .await
        .expect("a second intent adopting the same successor must not become invalid_input");

        let conflict = record_blocked_resume_adoption_receipt(
            &agent_dir,
            "another-invocation",
            "blocked-resume:second",
        )
        .await
        .expect_err("a receipt owned by another invocation remains a conflict");
        assert!(
            conflict.to_string().contains(&record.invocation_id),
            "the conflict still names the owning invocation: {conflict}"
        );
    }

    #[test]
    fn resume_identity_accepts_canonical_and_bare_metadata() {
        assert!(leaf_identity_matches(
            "m7-3a-fixture-oracle-opencode",
            "m7-3a-fixture-oracle-opencode"
        ));
        assert!(leaf_identity_matches(
            "m7-3a-fixture-oracle",
            "m7-3a-fixture-oracle-opencode"
        ));
        assert!(!leaf_identity_matches(
            "unrelated-fix-opencode",
            "m7-3a-fixture-oracle-opencode"
        ));
    }

    #[test]
    fn resume_task_composition_preserves_spawn_options_fields() {
        let options = SpawnLeafOptions {
            task: "original task".to_string(),
            branch_name: "owner-slug".to_string(),
            role: Some(crate::domain::Role::dev()),
            agent_type: ServiceAgentType::Codex,
            claude_flags: ClaudeSpawnFlags {
                permission_mode: Some(crate::domain::PermissionMode::Default),
                allowed_tools: vec!["Read".to_string()],
                disallowed_tools: vec!["Bash".to_string()],
            },
            standalone_repo: false,
            allowed_dirs: vec!["docs".to_string()],
            start_point: Some("head-sha".to_string()),
            base_branch: Some("main".to_string()),
            expected_agent_name: Some(
                AgentName::try_from_str("owner-slug-codex").expect("literal is a valid agent name"),
            ),
            invocation_pr_number: Some(104),
            recovery_lineage: None,
            model: None,
            effort: None,
            role_route: None,
        };
        let composed = with_resume_task(options.clone(), Some("continuation"));

        assert_eq!(composed.task, "continuation\n\noriginal task");
        assert_eq!(composed.branch_name, options.branch_name);
        assert_eq!(composed.role, options.role);
        assert_eq!(composed.agent_type, options.agent_type);
        assert_eq!(
            composed.claude_flags.permission_mode,
            options.claude_flags.permission_mode
        );
        assert_eq!(
            composed.claude_flags.allowed_tools,
            options.claude_flags.allowed_tools
        );
        assert_eq!(
            composed.claude_flags.disallowed_tools,
            options.claude_flags.disallowed_tools
        );
        assert_eq!(composed.standalone_repo, options.standalone_repo);
        assert_eq!(composed.allowed_dirs, options.allowed_dirs);
        assert_eq!(composed.start_point, options.start_point);
        assert_eq!(composed.base_branch, options.base_branch);
        assert_eq!(composed.expected_agent_name, options.expected_agent_name);
        assert_eq!(composed.invocation_pr_number, options.invocation_pr_number);
    }

    #[test]
    fn repeated_resume_requires_a_new_invocation_generation() {
        let current = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: "invocation-2".to_string(),
            runtime: ServiceAgentType::Codex,
            trigger: InvocationTrigger::ResumePr,
            mode: crate::services::agent_control::InvocationMode::Interactive,
            routing: RoutingInfo::window(
                crate::services::tmux_ipc::WindowId::parse("@43").unwrap(),
            ),
            started_at: 2,
            ended_at: None,
            status: InvocationStatus::Running,
            exit_code: None,
            pr_number: Some(7),
            head_sha: Some("abc123".to_string()),
            model: Some("gpt-5.6-luna".to_string()),
            effort: Some("xhigh".to_string()),
            role_route: None,
            generation: 2,
            controller_epoch: None,
            runtime_agent_id: None,
            slice_id: None,
            branch: None,
            worktree: None,
            exit_reason: None,
            exit_classification: None,
            stderr_tail: None,
            prior_invocation_id: None,
            recovery_round: 0,
            authorization_source: None,
            usage: None,
        };
        let same_generation = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: current.invocation_id.clone(),
            ..current.clone()
        };
        let previous = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: "invocation-1".to_string(),
            ..current.clone()
        };

        assert!(!invocation_is_fresh(Some(&same_generation), &current));
        assert!(invocation_is_fresh(Some(&previous), &current));
        assert!(invocation_is_fresh(None, &current));
    }

    #[test]
    fn configured_route_change_tracks_harness_model_effort_and_noop() {
        let owner = AgentIdentityRecord {
            agent_name: AgentName::try_from_str("issue-814-opencode").unwrap(),
            slug: Slug::try_from_str("issue-814").unwrap(),
            agent_type: ServiceAgentType::OpenCode,
            birth_branch: BirthBranch::try_from_str("main.kani.issue-814-opencode").unwrap(),
            parent_branch: BirthBranch::try_from_str("main.kani").unwrap(),
            working_dir: PathBuf::from(".exo/worktrees/issue-814-opencode"),
            display_name: "issue-814".to_string(),
            topology: Topology::WorktreePerAgent,
            model: Some("opencode-go/deepseek-v4.1-flash".to_string()),
            effort: Some("high".to_string()),
            role_route: None,
            ledger_owned: true,
            slice_id: Some("issue-814".to_string()),
        };
        let invocation = InvocationRecord {
            process: None,
            build: crate::services::agent_control::invocation::BUILD_IDENTITY.to_string(),
            launch_command: None,
            launch_command_source: None,
            config_sources: None,
            invocation_id: "old-invocation".to_string(),
            runtime: ServiceAgentType::OpenCode,
            trigger: InvocationTrigger::Spawn,
            mode: crate::services::agent_control::InvocationMode::OneShot,
            routing: RoutingInfo::window(
                crate::services::tmux_ipc::WindowId::parse("@42").unwrap(),
            ),
            started_at: 1,
            ended_at: Some(2),
            status: InvocationStatus::Failed,
            exit_code: Some(1),
            pr_number: None,
            head_sha: None,
            model: owner.model.clone(),
            effort: owner.effort.clone(),
            prior_invocation_id: None,
            recovery_round: 0,
            authorization_source: None,
            generation: 1,
            controller_epoch: None,
            runtime_agent_id: Some(owner.agent_name.to_string()),
            slice_id: owner.slice_id.clone(),
            branch: Some(owner.birth_branch.to_string()),
            worktree: Some(owner.working_dir.display().to_string()),
            exit_reason: None,
            exit_classification: None,
            stderr_tail: None,
            role_route: None,
            usage: None,
        };

        assert!(configured_route_changed(
            &invocation,
            &owner,
            ServiceAgentType::Codex,
            Some("gpt-6-luna"),
            Some("xhigh"),
        ));
        assert!(configured_route_changed(
            &invocation,
            &owner,
            ServiceAgentType::OpenCode,
            Some("opencode-go/deepseek-v4.1-flash"),
            Some("medium"),
        ));
        let mut current = owner.clone();
        current.agent_type = ServiceAgentType::Codex;
        current.model = Some("gpt-6-luna".to_string());
        current.effort = Some("xhigh".to_string());
        let mut current_invocation = invocation;
        current_invocation.runtime = ServiceAgentType::Codex;
        current_invocation.model = current.model.clone();
        current_invocation.effort = current.effort.clone();
        assert!(!configured_route_changed(
            &current_invocation,
            &current,
            ServiceAgentType::Codex,
            Some("gpt-6-luna"),
            Some("xhigh"),
        ));
    }

    #[test]
    fn configured_route_transition_audit_is_idempotent_and_conflict_checked() {
        let temp = tempfile::tempdir().unwrap();
        let log = crate::services::EventLog::open(temp.path().join(".exo/logs")).unwrap();
        let data = serde_json::json!({
            "operation": "resume_blocked_leaf",
            "transition_id": "runtime-route:stable",
            "prior_invocation_id": "old-invocation",
            "from_harness": "opencode",
            "to_harness": "codex",
            "to_model": "gpt-6-luna",
            "to_effort": "xhigh",
            "authorization_source": "accepted_operator_role_configuration"
        });

        record_configured_route_transition(&log, "root", "runtime-route:stable", &data).unwrap();
        record_configured_route_transition(&log, "root", "runtime-route:stable", &data).unwrap();
        assert_eq!(
            log.ledger()
                .read_events()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "agent.harness_switch")
                .count(),
            1
        );

        let conflicting = serde_json::json!({
            "operation": "resume_blocked_leaf",
            "transition_id": "runtime-route:stable",
            "prior_invocation_id": "foreign-invocation",
            "from_harness": "opencode",
            "to_harness": "codex",
            "to_model": "gpt-6-luna",
            "to_effort": "xhigh",
            "authorization_source": "accepted_operator_role_configuration"
        });
        assert!(record_configured_route_transition(
            &log,
            "root",
            "runtime-route:stable",
            &conflicting
        )
        .is_err());
    }

    struct ConfiguredResumeFixture {
        _temp: tempfile::TempDir,
        _forgejo: wiremock::MockServer,
        _http_remote: DumbHttpRemote,
        project: PathBuf,
        owner_dir: PathBuf,
        slice: String,
        head_sha: String,
        prior_invocation_id: String,
        launch_log: PathBuf,
        handler: std::sync::Arc<AgentHandler<crate::services::Services>>,
        context: crate::effects::EffectContext,
        _server: TmuxTestServer,
        previous_path: std::ffi::OsString,
    }

    impl Drop for ConfiguredResumeFixture {
        fn drop(&mut self) {
            std::env::set_var("PATH", &self.previous_path);
        }
    }

    struct DumbHttpRemote {
        child: std::process::Child,
    }

    impl Drop for DumbHttpRemote {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn fixture_git(directory: &std::path::Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run fixture Git command");
        assert!(
            output.status.success(),
            "Git {arguments:?} failed in {}: {}",
            directory.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn start_dumb_http_remote(
        root: &std::path::Path,
        repository: &str,
    ) -> (String, DumbHttpRemote) {
        use std::net::{TcpListener, TcpStream};
        use std::process::Stdio;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("reserve fixture HTTP port");
        let port = listener.local_addr().expect("reserved address").port();
        drop(listener);
        let child = std::process::Command::new("python3")
            .args([
                "-m",
                "http.server",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--directory",
                root.to_str().expect("HTTP root is UTF-8"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start fixture dumb HTTP remote");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "fixture dumb HTTP remote did not start"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        (
            format!("http://127.0.0.1:{port}/{repository}"),
            DumbHttpRemote { child },
        )
    }

    fn ledger_rows(project: &std::path::Path) -> Vec<serde_json::Value> {
        crate::services::immutable_ledger::LedgerWriter::open_project(project)
            .expect("open project ledger")
            .read_resolved_events()
            .expect("read project ledger")
            .into_iter()
            .map(|record| {
                serde_json::json!({
                    "event_type": record.event.event_type,
                    "agent_id": record.event.agent_id,
                    "data": record.event.data
                })
            })
            .collect()
    }

    async fn configured_resume_pr_fixture(
        prior: ServiceAgentType,
        desired: ServiceAgentType,
    ) -> ConfiguredResumeFixture {
        use std::os::unix::fs::PermissionsExt;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let (owner_name, desired_model, desired_effort) = match prior {
            ServiceAgentType::Codex => ("issue-814-codex", "deepseek-v4.1-flash", "high"),
            ServiceAgentType::OpenCode => ("issue-814-opencode", "gpt-6-luna", "xhigh"),
            other => panic!("unsupported configured-resume fixture harness {other:?}"),
        };
        assert_ne!(prior, desired);
        const PR_NUMBER: u64 = 46;
        const SLICE: &str = "issue-814";
        let temp = tempfile::tempdir().expect("temporary configured-resume fixture");
        let project = temp.path().join("repo");
        let remote_root = temp.path().join("remote-root");
        let remote = remote_root.join("acme").join("repo.git");
        std::fs::create_dir_all(remote.parent().expect("remote parent"))
            .expect("create remote parent");
        std::fs::create_dir_all(&project).expect("create project");
        fixture_git(&project, &["init", "--quiet", "--initial-branch=main"]);
        fixture_git(
            &project,
            &["config", "user.name", "Configured resume fixture"],
        );
        fixture_git(
            &project,
            &["config", "user.email", "configured-resume@example.invalid"],
        );
        std::fs::write(project.join(".gitignore"), ".exo/\n").expect("write ignore rules");
        std::fs::write(project.join("README.md"), "configured resume fixture\n")
            .expect("write fixture readme");
        fixture_git(&project, &["add", ".gitignore", "README.md"]);
        fixture_git(&project, &["commit", "--quiet", "-m", "fixture baseline"]);
        fixture_git(
            &project,
            &[
                "init",
                "--bare",
                "--quiet",
                remote.to_str().expect("remote path"),
            ],
        );
        fixture_git(
            &project,
            &[
                "remote",
                "add",
                "origin",
                "https://forgejo.local/acme/repo.git",
            ],
        );
        fixture_git(
            &project,
            &[
                "remote",
                "add",
                "fixture",
                remote.to_str().expect("remote path"),
            ],
        );
        fixture_git(&project, &["push", "fixture", "main"]);

        let branch = format!("main.{owner_name}");
        let worktree = project.join(".exo/worktrees").join(owner_name);
        std::fs::create_dir_all(worktree.parent().expect("worktree parent"))
            .expect("create worktree parent");
        fixture_git(
            &project,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                &branch,
                worktree.to_str().expect("worktree path"),
            ],
        );
        std::fs::write(worktree.join("review-fix.txt"), "published owner change\n")
            .expect("write PR commit");
        fixture_git(&worktree, &["add", "review-fix.txt"]);
        fixture_git(&worktree, &["commit", "--quiet", "-m", "owner PR head"]);
        let head_sha = {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&worktree)
                .output()
                .expect("read fixture head");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        fixture_git(&project, &["push", "fixture", &branch]);
        fixture_git(&remote, &["update-server-info"]);
        let (origin_url, http_remote) = start_dumb_http_remote(&remote_root, "acme/repo.git");
        fixture_git(&project, &["remote", "set-url", "origin", &origin_url]);
        fixture_git(&project, &["config", "exomonad.remote", "origin"]);

        let prior_invocation_id = match prior {
            ServiceAgentType::OpenCode => "opencode-invocation-1",
            _ => "parked-invocation-1",
        };
        let owner_dir = project.join(".exo/agents").join(owner_name);
        std::fs::create_dir_all(&owner_dir).expect("create owner directory");
        std::fs::write(
            owner_dir.join("identity.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "agent_name": owner_name,
                "slug": SLICE,
                "agent_type": prior.suffix(),
                "birth_branch": branch,
                "parent_branch": "main",
                "working_dir": worktree,
                "display_name": format!("🤖 {owner_name}"),
                "topology": "worktree_per_agent",
                "ledger_owned": true,
                "slice_id": SLICE
            }))
            .expect("serialize prior identity"),
        )
        .expect("write prior identity");
        std::fs::write(
            owner_dir.join("invocation.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "invocation_id": prior_invocation_id,
                "runtime": prior.suffix(),
                "trigger": "spawn",
                "mode": "one_shot",
                "routing": { "window_id": null, "pane_id": null, "parent_tab": null },
                "started_at": 1,
                "ended_at": 2,
                "status": "exited",
                "exit_code": 1,
                "generation": 1,
                "slice_id": SLICE,
                "branch": branch,
                "worktree": worktree
            }))
            .expect("serialize prior invocation"),
        )
        .expect("write prior invocation");
        std::fs::create_dir_all(project.join(".exo")).expect("create Exo directory");
        crate::services::EventLog::open(project.join(".exo/logs"))
            .expect("open event log")
            .append(
                "agent.invocation.finished",
                owner_name,
                &serde_json::json!({
                    "invocation_id": prior_invocation_id,
                    "status": "exited"
                }),
            )
            .expect("retain terminal prior lifecycle");
        std::fs::write(
            project.join(".exo/published-heads.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 2,
                "heads": [{
                    "pr_number": PR_NUMBER,
                    "head_branch": branch,
                    "base_branch": "main",
                    "head_sha": head_sha,
                    "author_agent": owner_name,
                    "author_role": "dev",
                    "provenance": "ledger_owned",
                    "slice_id": SLICE,
                    "invocation_id": prior_invocation_id,
                    "invocation_trigger": "spawn",
                    "invocation_runtime": prior.suffix()
                }]
            }))
            .expect("serialize prior publication"),
        )
        .expect("write prior publication");

        let fake_bin = temp.path().join("fake-bin");
        std::fs::create_dir_all(&fake_bin).expect("create fake harness bin");
        let launch_log = project.join(".exo/harness-launches.log");
        for harness in ["codex", "opencode"] {
            let script = fake_bin.join(harness);
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nsleep 30\n",
                    launch_log.display()
                ),
            )
            .expect("write fake harness");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("make fake harness executable");
        }
        let previous_path = std::env::var_os("PATH").unwrap_or_default();
        let mut shim_path = std::ffi::OsString::from(&fake_bin);
        shim_path.push(":");
        shim_path.push(&previous_path);
        std::env::set_var("PATH", shim_path);
        let server = TmuxTestServer::new();
        let session_name = format!("exo-configured-resume-{}-{owner_name}", std::process::id());
        let session = server
            .command()
            .args([
                "new-session",
                "-d",
                "-s",
                &session_name,
                "-n",
                "TL",
                "sleep",
                "300",
            ])
            .status()
            .expect("start isolated tmux session");
        assert!(session.success(), "isolated tmux session starts");
        let path_text = std::env::var_os("PATH")
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let set_path = server
            .command()
            .args(["set-environment", "-g", "PATH", &path_text])
            .status()
            .expect("set isolated tmux PATH");
        assert!(
            set_path.success(),
            "isolated tmux server receives shim PATH"
        );

        let forgejo = MockServer::start().await;
        let pr_body = serde_json::json!({
            "number": PR_NUMBER,
            "title": "Configured route resume",
            "body": "",
            "state": "open",
            "merged": false,
            "html_url": "http://forgejo.local/acme/repo/pulls/46",
            "head": { "ref": branch, "sha": head_sha },
            "base": { "ref": "main", "sha": "fixture-base-sha" }
        });
        for route in [
            format!("/api/v1/repos/acme/repo/pulls/{PR_NUMBER}"),
            "/api/v1/repos/acme/repo/pulls".to_string(),
        ] {
            let is_list = route.ends_with("/pulls");
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(if is_list {
                    serde_json::json!([pr_body.clone()])
                } else {
                    pr_body.clone()
                }))
                .mount(&forgejo)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/repos/acme/repo/pulls/{PR_NUMBER}/reviews"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&forgejo)
            .await;
        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/repos/acme/repo/commits/{head_sha}/status"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "state": "pending",
                "statuses": []
            })))
            .mount(&forgejo)
            .await;

        let mut services =
            crate::services::Services::benchmark(project.clone()).expect("construct services");
        services.forgejo_client = Some(
            crate::services::forgejo::ForgejoClient::new(&forgejo.uri(), "fixture-token")
                .expect("construct isolated Forgejo client"),
        );
        services.agent_resolver =
            Arc::new(crate::services::AgentResolver::load(project.clone()).await);
        services.event_log = Some(Arc::new(
            crate::services::EventLog::open(project.join(".exo/logs")).expect("open event log"),
        ));
        let services = Arc::new(services);
        let service = Arc::new(
            AgentControlService::new(services.clone())
                .with_tmux_session(session_name)
                .with_birth_branch(BirthBranch::try_from_str("main").expect("main branch"))
                .with_spawn_agent_type(desired)
                .with_spawn_agent_model(Some(desired_model.to_string()))
                .with_spawn_agent_effort(Some(desired_effort.to_string())),
        );
        let handler = AgentHandler::new(service, services);
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project.clone(),
        };
        ConfiguredResumeFixture {
            _temp: temp,
            _forgejo: forgejo,
            _http_remote: http_remote,
            project,
            owner_dir,
            slice: SLICE.to_string(),
            head_sha,
            prior_invocation_id: prior_invocation_id.to_string(),
            launch_log,
            handler: std::sync::Arc::new(handler),
            context,
            _server: server,
            previous_path,
        }
    }

    impl ConfiguredResumeFixture {
        fn request(&self) -> SpawnLeafSubtreeRequest {
            SpawnLeafSubtreeRequest {
                task: "Resume the existing owner after review".to_string(),
                resume_pr_number: 46,
                expected_head_sha: self.head_sha.clone(),
                ..Default::default()
            }
        }
    }

    const BLOCKED_RESUME_ISSUE: u64 = 814;

    /// Turn the configured PR-resume fixture into the parked-leaf shape the
    /// live incident used: an open human gate issue, an authoritative parked
    /// event, and a dormant Codex owner that the configured route moves to
    /// OpenCode. No Forgejo PR is involved.
    async fn blocked_resume_fixture() -> (ConfiguredResumeFixture, SpawnLeafSubtreeRequest, String)
    {
        use std::os::unix::fs::PermissionsExt;
        let fixture =
            configured_resume_pr_fixture(ServiceAgentType::Codex, ServiceAgentType::OpenCode).await;
        let fake_bin = fixture._temp.path().join("fake-bin");
        let chainlink = fake_bin.join("chainlink");
        std::fs::write(&chainlink, "#!/bin/sh\nprintf 'Status: open\\n'\n")
            .expect("write chainlink shim");
        std::fs::set_permissions(&chainlink, std::fs::Permissions::from_mode(0o755))
            .expect("make chainlink shim executable");
        std::fs::write(
            fixture.owner_dir.join("active_issue"),
            BLOCKED_RESUME_ISSUE.to_string(),
        )
        .expect("write the owner's active issue");
        crate::services::EventLog::open(fixture.project.join(".exo/logs"))
            .expect("open fixture event log")
            .append(
                "tl.slice_parked",
                "root-controller",
                &serde_json::json!({
                    "slice_id": fixture.slice,
                    "park_cause": "base_ci_unstable",
                }),
            )
            .expect("record the authoritative parked event");

        let identity: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("identity.json")).expect("read fixture identity"),
        )
        .expect("fixture identity is JSON");
        let agent_name = AgentName::try_from_str(
            identity["agent_name"]
                .as_str()
                .expect("identity agent name"),
        )
        .expect("valid fixture agent name");
        let branch = identity["birth_branch"]
            .as_str()
            .expect("identity birth branch")
            .to_string();
        let worktree = PathBuf::from(
            identity["working_dir"]
                .as_str()
                .expect("identity working dir"),
        );
        let fingerprint = worktree_fingerprint(&worktree)
            .await
            .expect("fingerprint fixture worktree");
        let owner = fixture
            .handler
            .ctx
            .agent_resolver()
            .get(&agent_name)
            .await
            .expect("fixture owner is registered");
        let intent = blocked_resume_intent_id(
            &owner,
            BLOCKED_RESUME_ISSUE,
            &fixture.prior_invocation_id,
            &branch,
            &fingerprint,
        );
        let request = SpawnLeafSubtreeRequest {
            task: "Resume the parked leaf after the operator fixed base CI".to_string(),
            blocked_issue_id: BLOCKED_RESUME_ISSUE,
            expected_invocation_id: fixture.prior_invocation_id.clone(),
            expected_branch: branch,
            expected_worktree_fingerprint: fingerprint,
            human_approved: true,
            ..Default::default()
        };
        (fixture, request, intent)
    }

    struct InterruptEnvironment {
        keys: Vec<&'static str>,
    }

    impl InterruptEnvironment {
        fn arm(intent: &str, directory: &Path) -> Self {
            std::env::set_var("EXOMONAD_E2E_INTERRUPT_AT", "blocked_resume_before_launch");
            std::env::set_var("EXOMONAD_E2E_INTERRUPT_SCOPE", intent);
            std::env::set_var(
                "EXOMONAD_E2E_INTERRUPT_DIR",
                directory.to_string_lossy().as_ref(),
            );
            std::env::set_var("EXOMONAD_E2E_INTERRUPT_ACTION", "pause");
            Self {
                keys: vec![
                    "EXOMONAD_E2E_INTERRUPT_AT",
                    "EXOMONAD_E2E_INTERRUPT_SCOPE",
                    "EXOMONAD_E2E_INTERRUPT_DIR",
                    "EXOMONAD_E2E_INTERRUPT_ACTION",
                ],
            }
        }
    }

    impl Drop for InterruptEnvironment {
        fn drop(&mut self) {
            for key in &self.keys {
                std::env::remove_var(key);
            }
        }
    }

    async fn wait_for_file(path: &Path, description: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {description} at {}",
                path.display()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_ledger_event(
        project: &Path,
        event_type: &str,
        predicate: impl Fn(&serde_json::Value) -> bool,
        description: &str,
    ) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(row) = ledger_rows(project)
                .into_iter()
                .find(|row| row["event_type"] == event_type && predicate(row))
            {
                return row;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {description}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
    }

    fn blocked_resume_rows(project: &Path, event_type: &str, intent: &str) -> usize {
        ledger_rows(project)
            .into_iter()
            .filter(|row| {
                row["event_type"] == event_type && row["data"]["intent_id"].as_str() == Some(intent)
            })
            .count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial]
    async fn blocked_resume_launch_survives_request_cancellation_after_transition() {
        let (fixture, request, intent) = blocked_resume_fixture().await;
        let interrupt_dir = fixture._temp.path().join("interrupt");
        std::fs::create_dir_all(&interrupt_dir).expect("create interrupt directory");
        let _environment = InterruptEnvironment::arm(&intent, &interrupt_dir);

        let handler = std::sync::Arc::clone(&fixture.handler);
        let context = fixture.context.clone();
        let request_for_task = request.clone();
        let call = tokio::spawn(async move {
            handler
                .resume_blocked_leaf(&request_for_task, &context)
                .await
        });
        wait_for_file(
            &interrupt_dir.join("blocked_resume_before_launch.json"),
            "the blocked resume to reach its durable transition boundary",
        )
        .await;

        // The controller's HTTP client is gone. Dropping the request handler is
        // exactly what the live server did after recording the transition.
        call.abort();
        std::fs::write(
            interrupt_dir.join("blocked_resume_before_launch.release"),
            b"released",
        )
        .expect("release the interrupted handler");

        let launched = wait_for_ledger_event(
            &fixture.project,
            "agent.spawned",
            |row| row["data"]["intent_id"].as_str() == Some(intent.as_str()),
            "the detached blocked resume to launch",
        )
        .await;
        assert_eq!(launched["data"]["spawn_type"], "resume_blocked");

        let transitions = ledger_rows(&fixture.project)
            .into_iter()
            .filter(|row| row["event_type"] == "agent.harness_switch")
            .count();
        assert_eq!(transitions, 1, "the route transition stays auditable once");
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            1,
            "a cancelled request must still launch exactly once"
        );
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawn_failed", &intent),
            0,
            "a completed launch must not also record a terminal failure"
        );

        // Criterion G: the stale Codex identity is refreshed to the configured
        // route in the same resume.
        let identity: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("identity.json"))
                .expect("read refreshed identity"),
        )
        .expect("refreshed identity is JSON");
        assert_eq!(identity["agent_type"], "opencode");
        assert_eq!(identity["model"], "deepseek-v4.1-flash");
        assert_eq!(identity["effort"], "high");

        // Criterion C: the controller retries the same logical resume after its
        // request was cut off. The completed launch is adopted, not repeated.
        let replay = fixture
            .handler
            .resume_blocked_leaf(&request, &fixture.context)
            .await
            .expect("a repeat request adopts the launched successor");
        assert!(
            !replay.invocation.expect("replay handoff").fresh,
            "the repeat must adopt rather than launch"
        );
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            1,
            "a retried request must not duplicate the invocation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial]
    async fn blocked_resume_concurrent_requests_launch_exactly_once() {
        let (fixture, request, intent) = blocked_resume_fixture().await;
        let first = {
            let handler = std::sync::Arc::clone(&fixture.handler);
            let context = fixture.context.clone();
            let request = request.clone();
            tokio::spawn(async move { handler.resume_blocked_leaf(&request, &context).await })
        };
        let second = {
            let handler = std::sync::Arc::clone(&fixture.handler);
            let context = fixture.context.clone();
            let request = request.clone();
            tokio::spawn(async move { handler.resume_blocked_leaf(&request, &context).await })
        };
        first
            .await
            .expect("first concurrent request runs")
            .expect("first concurrent request launches");
        second
            .await
            .expect("second concurrent request runs")
            .expect("second concurrent request adopts");

        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            1,
            "concurrent dial-a-resume requests share one launch"
        );
        assert_eq!(
            ledger_rows(&fixture.project)
                .into_iter()
                .filter(|row| row["event_type"] == "agent.harness_switch")
                .count(),
            1,
            "the route transition is recorded once"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial]
    async fn blocked_resume_recovery_finishes_a_journal_left_by_a_dead_server() {
        let (fixture, request, intent) = blocked_resume_fixture().await;
        let identity: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("identity.json")).expect("read fixture identity"),
        )
        .expect("identity is JSON");
        let journal = BlockedResumeJournal {
            schema_version: BLOCKED_RESUME_JOURNAL_SCHEMA,
            intent_id: intent.clone(),
            transition_id: configured_route_transition_id(
                &intent,
                ServiceAgentType::OpenCode,
                Some("deepseek-v4.1-flash"),
                Some("high"),
            ),
            owner_agent: identity["agent_name"]
                .as_str()
                .expect("identity agent name")
                .to_string(),
            caller_agent: fixture.context.agent_name.to_string(),
            birth_branch: fixture.context.birth_branch.to_string(),
            working_dir: fixture.context.working_dir.display().to_string(),
            phase: BLOCKED_RESUME_PHASE_PENDING.to_string(),
            owner_pid: 0,
            updated_at: 0,
            request: BlockedResumeJournalRequest::from_request(&request),
        };
        write_blocked_resume_journal(&fixture.owner_dir, &journal)
            .await
            .expect("write the crashed server's journal");

        let recovered = fixture
            .handler
            .reconcile_blocked_resume_journals()
            .await
            .expect("recovery tick succeeds");
        assert_eq!(recovered, 1, "one pending journal is recovered");

        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            1,
            "recovery launches the interrupted resume exactly once"
        );
        let completed = read_blocked_resume_journal(&fixture.owner_dir)
            .await
            .expect("recovered journal remains readable");
        assert_eq!(completed.phase, BLOCKED_RESUME_PHASE_LAUNCHED);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial]
    async fn blocked_resume_recovery_defers_a_controller_startup_handoff_refusal() {
        let (fixture, request, intent) = blocked_resume_fixture().await;
        let identity: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("identity.json")).expect("read fixture identity"),
        )
        .expect("identity is JSON");
        let journal = BlockedResumeJournal {
            schema_version: BLOCKED_RESUME_JOURNAL_SCHEMA,
            intent_id: intent.clone(),
            transition_id: configured_route_transition_id(
                &intent,
                ServiceAgentType::OpenCode,
                Some("deepseek-v4.1-flash"),
                Some("high"),
            ),
            owner_agent: identity["agent_name"]
                .as_str()
                .expect("identity agent name")
                .to_string(),
            caller_agent: fixture.context.agent_name.to_string(),
            birth_branch: fixture.context.birth_branch.to_string(),
            working_dir: fixture.context.working_dir.display().to_string(),
            phase: BLOCKED_RESUME_PHASE_PENDING.to_string(),
            owner_pid: 0,
            updated_at: 0,
            request: BlockedResumeJournalRequest::from_request(&request),
        };
        write_blocked_resume_journal(&fixture.owner_dir, &journal)
            .await
            .expect("write the crashed server's journal");
        // init --continue persists this fence before it reconciles the
        // controller. A re-drive that lands inside that window must not
        // terminalize the resume.
        let fence = fixture
            .project
            .join(crate::services::agent_control::CONTROLLER_STARTUP_INTENT_RELATIVE_PATH);
        std::fs::create_dir_all(fence.parent().expect("fence parent")).expect("create fence dir");
        std::fs::write(
            &fence,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "controller_epoch": "epoch-startup",
                "previous_controller_epoch": null,
                "tmux_session": "workspace",
                "tmux_server_pid": 1,
                "tmux_server_start_ticks": 1,
                "continue_mode": false,
                "root_run_id": null,
                "target": null,
                "phase": "requested"
            }))
            .expect("serialize fence"),
        )
        .expect("write startup fence");

        let deferred = fixture
            .handler
            .reconcile_blocked_resume_journals()
            .await
            .expect("the recovery tick defers instead of failing");
        assert_eq!(deferred, 1, "the pending journal is still evaluated");
        let pending = read_blocked_resume_journal(&fixture.owner_dir)
            .await
            .expect("the deferred journal remains readable");
        assert_eq!(
            pending.phase, BLOCKED_RESUME_PHASE_PENDING,
            "a startup-handoff refusal must leave the journal pending"
        );
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawn_failed", &intent),
            0,
            "a transient startup refusal must not write a terminal row"
        );
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            0,
            "a transient startup refusal must not launch"
        );

        std::fs::remove_file(&fence).expect("remove the startup fence");
        let recovered = fixture
            .handler
            .reconcile_blocked_resume_journals()
            .await
            .expect("the tick after startup handoff launches");
        assert_eq!(recovered, 1, "the pending journal is recovered");
        let after_handoff = read_blocked_resume_journal(&fixture.owner_dir)
            .await
            .expect("journal after handoff");
        let failures: Vec<_> = ledger_rows(&fixture.project)
            .into_iter()
            .filter(|row| {
                row["event_type"] == "agent.spawn_failed"
                    && row["data"]["intent_id"].as_str() == Some(intent.as_str())
            })
            .collect();
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            1,
            "the deferred resume launches exactly once after the handoff: phase={:?} failures={failures:?}",
            after_handoff.phase
        );
        assert_eq!(
            read_blocked_resume_journal(&fixture.owner_dir)
                .await
                .expect("recovered journal")
                .phase,
            BLOCKED_RESUME_PHASE_LAUNCHED
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial]
    async fn blocked_resume_records_a_terminal_failure_when_the_launch_fails() {
        let (fixture, request, intent) = blocked_resume_fixture().await;
        let identity: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("identity.json")).expect("read fixture identity"),
        )
        .expect("fixture identity is JSON");
        let worktree = PathBuf::from(identity["working_dir"].as_str().expect("worktree"));
        let reset = std::process::Command::new("git")
            .args(["reset", "--hard", "HEAD~1"])
            .current_dir(&worktree)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("rewind the owner branch");
        assert!(reset.status.success(), "rewind the fixture owner branch");
        let mut request = request;
        request.expected_worktree_fingerprint = worktree_fingerprint(&worktree)
            .await
            .expect("fingerprint rewritten worktree");

        let result = fixture
            .handler
            .resume_blocked_leaf(&request, &fixture.context)
            .await;
        assert!(
            result.is_err(),
            "a rewritten owner branch must refuse launch"
        );

        let transitions = ledger_rows(&fixture.project)
            .into_iter()
            .filter(|row| row["event_type"] == "agent.harness_switch")
            .count();
        assert_eq!(transitions, 1, "the transition row is retained");
        let failure = wait_for_ledger_event(
            &fixture.project,
            "agent.spawn_failed",
            |row| row["data"]["intent_id"].as_str() == Some(intent.as_str()),
            "the refused launch to record a terminal failure",
        )
        .await;
        assert_eq!(failure["data"]["operation"], "resume_blocked_leaf");
        assert_eq!(
            blocked_resume_rows(&fixture.project, "agent.spawned", &intent),
            0,
            "a failed launch records no spawn confirmation"
        );
    }

    async fn run_configured_resume_pr(
        prior: ServiceAgentType,
        desired: ServiceAgentType,
    ) -> (
        ConfiguredResumeFixture,
        SpawnLeafSubtreeResponse,
        SpawnLeafSubtreeResponse,
    ) {
        let fixture = configured_resume_pr_fixture(prior, desired).await;
        let first = fixture
            .handler
            .spawn_leaf_subtree(fixture.request(), &fixture.context)
            .await
            .expect("configured resume succeeds through the handler");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::read_to_string(&fixture.launch_log)
            .map(|contents| contents.lines().count() < 1)
            .unwrap_or(true)
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let replay = fixture
            .handler
            .spawn_leaf_subtree(fixture.request(), &fixture.context)
            .await
            .expect("a live successor is adopted on replay");
        (fixture, first, replay)
    }

    #[tokio::test]
    #[serial]
    async fn configured_codex_to_opencode_resume_pr_records_a_routing_transition() {
        let (fixture, _first, replay) =
            run_configured_resume_pr(ServiceAgentType::Codex, ServiceAgentType::OpenCode).await;
        let invocation: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("invocation.json"))
                .expect("read successor invocation"),
        )
        .expect("successor invocation is JSON");
        let identity: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("identity.json"))
                .expect("read successor identity"),
        )
        .expect("successor identity is JSON");
        let launches = std::fs::read_to_string(&fixture.launch_log)
            .map(|contents| contents.lines().count())
            .unwrap_or_default();
        let events = ledger_rows(&fixture.project);
        let transitions: Vec<&serde_json::Value> = events
            .iter()
            .filter(|event| event["event_type"] == "agent.harness_switch")
            .collect();
        let starts = events
            .iter()
            .filter(|event| {
                event["event_type"] == "agent.invocation.started"
                    && event["data"]["invocation_id"] == invocation["invocation_id"]
            })
            .count();
        let resumed = events
            .iter()
            .filter(|event| event["event_type"] == "agent.resumed")
            .count();

        assert!(fixture.launch_log.exists(), "the fake harness ran");
        assert_eq!(invocation["runtime"], "opencode");
        assert_eq!(invocation["model"], "deepseek-v4.1-flash");
        assert_eq!(invocation["effort"], "high");
        assert_eq!(
            invocation["prior_invocation_id"],
            fixture.prior_invocation_id
        );
        assert_eq!(invocation["generation"], 2);
        assert_eq!(identity["agent_type"], "opencode");
        assert_eq!(identity["model"], "deepseek-v4.1-flash");
        assert_eq!(identity["effort"], "high");
        assert_eq!(replay.invocation.expect("replay handoff").fresh, false);
        assert_eq!(transitions.len(), 1, "one transition row");
        assert_eq!(starts, 1, "one invocation start");
        assert_eq!(resumed, 1, "one agent.resumed row");
        assert_eq!(launches, launches.max(1), "the fake harness ran");
        let transition = &transitions[0]["data"];
        assert_eq!(transition["operation"], "resume_pr");
        assert_eq!(transition["from_harness"], "codex");
        assert_eq!(transition["to_harness"], "opencode");
        assert_eq!(transition["to_model"], "deepseek-v4.1-flash");
        assert_eq!(transition["to_effort"], "high");
        assert_eq!(transition["scope"], fixture.slice);
        assert_eq!(transition["pr_number"], 46);
        assert_eq!(transition["head_sha"], fixture.head_sha);
        assert_eq!(
            transition["authorization_source"],
            "accepted_operator_role_configuration"
        );
        assert!(transition["transition_id"]
            .as_str()
            .is_some_and(|value| value.starts_with("runtime-route:")));
    }

    #[tokio::test]
    #[serial]
    async fn configured_opencode_to_codex_resume_pr_records_a_routing_transition() {
        let (fixture, _first, _replay) =
            run_configured_resume_pr(ServiceAgentType::OpenCode, ServiceAgentType::Codex).await;
        let invocation: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("invocation.json"))
                .expect("read successor invocation"),
        )
        .expect("successor invocation is JSON");
        let launches = std::fs::read_to_string(&fixture.launch_log)
            .map(|contents| contents.lines().count())
            .unwrap_or_default();
        let events = ledger_rows(&fixture.project);
        let transitions: Vec<&serde_json::Value> = events
            .iter()
            .filter(|event| event["event_type"] == "agent.harness_switch")
            .collect();

        assert!(fixture.launch_log.exists(), "the fake harness ran");
        assert_eq!(invocation["runtime"], "codex");
        assert_eq!(invocation["model"], "gpt-6-luna");
        assert_eq!(invocation["effort"], "xhigh");
        assert_eq!(
            invocation["prior_invocation_id"],
            fixture.prior_invocation_id
        );
        assert_eq!(invocation["generation"], 2);
        assert_eq!(transitions.len(), 1);
        assert_eq!(launches, launches.max(1), "the fake harness ran");
        let transition = &transitions[0]["data"];
        assert_eq!(transition["from_harness"], "opencode");
        assert_eq!(transition["to_harness"], "codex");
        assert_eq!(transition["to_model"], "gpt-6-luna");
        assert_eq!(transition["to_effort"], "xhigh");
        assert_eq!(transition["scope"], fixture.slice);
        assert_eq!(transition["head_sha"], fixture.head_sha);
    }

    #[tokio::test]
    #[serial]
    async fn configured_worker_route_change_keeps_one_publication_owner_and_generation() {
        let (fixture, _first, _replay) =
            run_configured_resume_pr(ServiceAgentType::Codex, ServiceAgentType::OpenCode).await;

        let heads = read_published_heads(&fixture.project)
            .await
            .expect("read publication registry after the route change");
        let publication = heads
            .iter()
            .find(|head| head.pr_number == 46)
            .expect("the exact PR stays published");
        assert_eq!(
            publication.author_agent.as_deref(),
            Some("issue-814-codex"),
            "the successor runs in the same issue-owned directory, so the watcher still attributes one owner"
        );
        assert!(
            heads
                .iter()
                .all(|head| head.author_agent.as_deref() != Some("issue-814-opencode")),
            "the new harness is not a second owner"
        );
        assert_eq!(
            crate::services::pr_registry::publication_owner_matches(
                publication,
                Some("issue-814-codex")
            )
            .expect("the watcher's owner match resolves the live owner"),
            "issue-814-codex"
        );

        let invocation: serde_json::Value = serde_json::from_slice(
            &std::fs::read(fixture.owner_dir.join("invocation.json"))
                .expect("read successor invocation"),
        )
        .expect("successor invocation is JSON");
        assert_eq!(invocation["generation"], 2);
        assert_eq!(invocation["runtime"], "opencode");

        let resolver = crate::services::AgentResolver::load(fixture.project.clone()).await;
        let owner_name =
            AgentName::try_from_str("issue-814-codex").expect("fixture owner name is valid");
        let identity = resolver
            .get(&owner_name)
            .await
            .expect("the live owner resolves from its identity record");
        assert_eq!(identity.agent_name.as_str(), "issue-814-codex");
        assert_eq!(identity.agent_type, ServiceAgentType::OpenCode);

        let mut slice_owners = Vec::new();
        for entry in
            std::fs::read_dir(fixture.project.join(".exo/agents")).expect("read agent directories")
        {
            let path = entry.expect("read agent directory").path();
            if !path.is_dir() {
                continue;
            }
            let Ok(contents) = std::fs::read_to_string(path.join("identity.json")) else {
                continue;
            };
            let Ok(identity) = serde_json::from_str::<serde_json::Value>(&contents) else {
                continue;
            };
            if identity["slice_id"] == "issue-814" {
                slice_owners.push(
                    identity["agent_name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
        }
        assert_eq!(
            slice_owners,
            vec!["issue-814-codex".to_string()],
            "the successor must not appear as a second owner of the slice"
        );
    }

    #[test]
    fn unspecified_agent_type_uses_configured_spawn_default() {
        assert_eq!(
            convert_agent_type_or_default(AgentType::Unspecified, ServiceAgentType::OpenCode)
                .unwrap(),
            ServiceAgentType::OpenCode
        );
        assert_eq!(
            convert_agent_type_or_default(AgentType::Unspecified, ServiceAgentType::Codex).unwrap(),
            ServiceAgentType::Codex
        );
    }

    #[test]
    fn explicit_agent_type_overrides_configured_spawn_default() {
        assert_eq!(
            convert_agent_type_or_default(AgentType::Claude, ServiceAgentType::OpenCode).unwrap(),
            ServiceAgentType::Claude
        );
    }

    #[test]
    fn same_harness_retry_is_allowed_without_switch_approval() {
        assert_eq!(
            harness_switch_decision(
                ServiceAgentType::OpenCode,
                AgentType::Opencode,
                ServiceAgentType::OpenCode,
                false,
            )
            .expect("same harness should be allowed"),
            None
        );
        assert_eq!(
            harness_switch_decision(
                ServiceAgentType::OpenCode,
                AgentType::Unspecified,
                ServiceAgentType::OpenCode,
                false,
            )
            .expect("configured default should be allowed"),
            None
        );
    }

    #[test]
    fn cross_harness_switch_requires_explicit_approval() {
        let error = harness_switch_decision(
            ServiceAgentType::OpenCode,
            AgentType::Claude,
            ServiceAgentType::Claude,
            false,
        )
        .expect_err("unapproved cross-harness switch must be blocked");
        assert!(error.contains("[STUCK: harness-switch]"));
        assert!(error.contains(HARNESS_SWITCH_APPROVAL_ENV));
    }

    #[test]
    fn explicit_unconfigured_cross_harness_request_uses_only_the_approval_seam() {
        let refused = harness_switch_decision(
            ServiceAgentType::Codex,
            AgentType::Claude,
            ServiceAgentType::Claude,
            false,
        )
        .expect_err("an unconfigured harness is still refused without approval");
        assert!(refused.contains("[STUCK: harness-switch]"));

        let approved = harness_switch_decision(
            ServiceAgentType::Codex,
            AgentType::Claude,
            ServiceAgentType::Claude,
            true,
        )
        .expect("the operator approval seam authorizes the explicit request");
        assert_eq!(approved, Some(HARNESS_SWITCH_APPROVAL_ENV));
    }

    fn policy_route_handler(project: &std::path::Path) -> AgentHandler<crate::services::Services> {
        let mut services = crate::services::Services::test();
        services.project_dir = project.to_path_buf();
        services.event_log = Some(Arc::new(
            crate::services::EventLog::open(project.join(".exo/logs")).expect("open event log"),
        ));
        let services = Arc::new(services);
        let blocked_base = project
            .parent()
            .expect("policy project has a parent")
            .join("blocked-worktree-base");
        std::fs::write(&blocked_base, "blocks worktree creation").expect("write worktree blocker");
        let service = Arc::new(
            AgentControlService::new(services.clone())
                .with_spawn_agent_type(ServiceAgentType::Codex)
                .with_spawn_agent_model(Some("gpt-6.1-sol".to_string()))
                .with_spawn_agent_effort(Some("medium".to_string()))
                .with_worktree_base(blocked_base),
        );
        AgentHandler::new(service, services)
    }

    fn policy_text(worker_allow: &str) -> String {
        format!(
            "[roles.tl]\nallow = [\"codex/gpt-5.6-luna\"]\ncost_rank = {{ \"codex/gpt-5.6-luna\" = 1 }}\ntoken_budget = 120000\nescalate_after_attempts = 1\n\n[roles.worker]\nallow = [{worker_allow}]\ncost_rank = {{ \"codex/gpt-5.6-luna\" = 1, \"opencode/deepseek-v4.1-flash\" = 2 }}\ntoken_budget = 120000\nescalate_after_attempts = 1\n\n[roles.reviewer]\nallow = [\"codex/gpt-5.6-luna\"]\ncost_rank = {{ \"codex/gpt-5.6-luna\" = 1 }}\ntoken_budget = 60000\nescalate_after_attempts = 1\n"
        )
    }

    #[tokio::test]
    #[serial]
    async fn allowlisted_worker_harness_is_not_refused_as_a_cross_harness_switch() {
        let temp = tempfile::tempdir().expect("temporary policy project");
        let project = temp.path();
        exomonad_test_support::init_fixture_git_repository(project)
            .expect("initialize fixture repository");
        std::fs::create_dir_all(project.join(".exo")).expect("create Exo directory");
        std::fs::write(
            project.join(".exo/harness_policy.toml"),
            policy_text("\"codex/gpt-5.6-luna\", \"opencode/deepseek-v4.1-flash\""),
        )
        .expect("write operator harness policy");
        let handler = policy_route_handler(project);
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project.to_path_buf(),
        };

        let refused = handler
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    task: "Run the policy-selected OpenCode leaf".to_string(),
                    branch_name: "policy-route-leaf".to_string(),
                    agent_type: AgentType::Opencode.into(),
                    model: "opencode/deepseek-v4.1-flash".to_string(),
                    intent_id: "policy-route-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await
            .expect_err("the blocked worktree base stops the fixture after the guard");

        assert!(
            !refused.to_string().contains("[STUCK: harness-switch]"),
            "an operator-allowlisted harness must be a configured route, not an explicit switch: {refused}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn unlisted_worker_harness_is_still_refused_with_stuck_guidance() {
        let temp = tempfile::tempdir().expect("temporary policy project");
        let project = temp.path();
        exomonad_test_support::init_fixture_git_repository(project)
            .expect("initialize fixture repository");
        std::fs::create_dir_all(project.join(".exo")).expect("create Exo directory");
        std::fs::write(
            project.join(".exo/harness_policy.toml"),
            policy_text("\"codex/gpt-5.6-luna\""),
        )
        .expect("write operator harness policy");
        let handler = policy_route_handler(project);
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project.to_path_buf(),
        };

        let refused = handler
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    task: "Request a harness the operator did not allow".to_string(),
                    branch_name: "unlisted-route-leaf".to_string(),
                    agent_type: AgentType::Opencode.into(),
                    model: "opencode/deepseek-v4.1-flash".to_string(),
                    intent_id: "unlisted-route-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await
            .expect_err("an unlisted harness remains an explicit cross-harness request");

        assert!(
            refused.to_string().contains("[STUCK: harness-switch]"),
            "unconfigured request must retain the human-approval refusal: {refused}"
        );
        assert!(refused.to_string().contains(HARNESS_SWITCH_APPROVAL_ENV));
        let events = ledger_rows(project);
        let stuck: Vec<&serde_json::Value> = events
            .iter()
            .filter(|event| event["event_type"] == "agent.stuck")
            .collect();
        assert_eq!(stuck.len(), 1, "one durable stuck row is recorded");
        assert_eq!(stuck[0]["data"]["kind"], "harness_switch_disallowed");
        assert_eq!(stuck[0]["data"]["requested_harness"], "opencode");
        assert_eq!(stuck[0]["data"]["guidance_required"], true);
    }

    #[tokio::test]
    #[serial]
    async fn harness_policy_is_read_once_at_service_start_and_a_restart_reloads_it() {
        let temp = tempfile::tempdir().expect("temporary policy project");
        let project = temp.path();
        exomonad_test_support::init_fixture_git_repository(project)
            .expect("initialize fixture repository");
        std::fs::create_dir_all(project.join(".exo")).expect("create Exo directory");
        std::fs::write(
            project.join(".exo/harness_policy.toml"),
            policy_text("\"codex/gpt-5.6-luna\", \"opencode/deepseek-v4.1-flash\""),
        )
        .expect("write the startup policy");
        let handler = policy_route_handler(project);
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project.to_path_buf(),
        };

        // Edit after the server-equivalent construction. The running guard keeps
        // the policy snapshot it loaded at start.
        std::fs::write(
            project.join(".exo/harness_policy.toml"),
            policy_text("\"codex/gpt-5.6-luna\""),
        )
        .expect("narrow the policy while the guard is running");
        let still_allowed = handler
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    task: "The startup snapshot still allows OpenCode".to_string(),
                    branch_name: "startup-policy-leaf".to_string(),
                    agent_type: AgentType::Opencode.into(),
                    model: "opencode/deepseek-v4.1-flash".to_string(),
                    intent_id: "startup-policy-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await
            .expect_err("the blocked worktree base stops the fixture after the guard");
        assert!(
            !still_allowed
                .to_string()
                .contains("[STUCK: harness-switch]"),
            "a mid-run policy edit must not reach the already-running guard: {still_allowed}"
        );

        // A fresh construction is the server restart boundary; it reads the
        // edited file and refuses the no-longer-allowlisted harness.
        let restarted = policy_route_handler(project);
        let refused = restarted
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    task: "A restarted guard reads the edited policy".to_string(),
                    branch_name: "restart-policy-leaf".to_string(),
                    agent_type: AgentType::Opencode.into(),
                    model: "opencode/deepseek-v4.1-flash".to_string(),
                    intent_id: "restart-policy-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await
            .expect_err("the blocked worktree base stops the fixture after the guard");
        assert!(
            refused.to_string().contains("[STUCK: harness-switch]"),
            "a server restart must reload the operator policy: {refused}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn reviewer_allowlist_does_not_authorize_a_worker_harness() {
        let temp = tempfile::tempdir().expect("temporary policy project");
        let project = temp.path();
        exomonad_test_support::init_fixture_git_repository(project)
            .expect("initialize fixture repository");
        std::fs::create_dir_all(project.join(".exo")).expect("create Exo directory");
        let policy = policy_text("\"codex/gpt-5.6-luna\"").replace(
            "[roles.reviewer]\nallow = [\"codex/gpt-5.6-luna\"]",
            "[roles.reviewer]\nallow = [\"claude/sonnet\"]",
        );
        std::fs::write(project.join(".exo/harness_policy.toml"), policy)
            .expect("write role-scoped harness policy");
        let handler = policy_route_handler(project);
        let context = crate::effects::EffectContext {
            agent_name: AgentName::try_from_str("root-controller").expect("controller name"),
            birth_branch: BirthBranch::try_from_str("main").expect("main branch"),
            working_dir: project.to_path_buf(),
        };

        let refused = handler
            .spawn_leaf_subtree(
                SpawnLeafSubtreeRequest {
                    task: "A worker cannot borrow the reviewer allowlist".to_string(),
                    branch_name: "role-scoped-leaf".to_string(),
                    agent_type: AgentType::Claude.into(),
                    intent_id: "role-scoped-intent".to_string(),
                    ..Default::default()
                },
                &context,
            )
            .await
            .expect_err("the allowlist is scoped to the dispatch role");

        assert!(
            refused.to_string().contains("[STUCK: harness-switch]"),
            "a harness allowlisted only for the reviewer is not configured for the worker: {refused}"
        );
    }

    #[test]
    fn approved_cross_harness_switch_has_auditable_policy_source() {
        assert_eq!(
            harness_switch_decision(
                ServiceAgentType::OpenCode,
                AgentType::Claude,
                ServiceAgentType::Claude,
                true,
            )
            .expect("approved switch should be allowed"),
            Some(HARNESS_SWITCH_APPROVAL_ENV)
        );
        let capture = harness_switch_stuck_capture(
            "spawn_worker",
            ServiceAgentType::OpenCode,
            ServiceAgentType::Claude,
            Some("gpt-5.6-luna"),
            Some("xhigh"),
        );
        let metadata = capture.metadata.expect("stuck metadata");
        assert_eq!(metadata["guidance_required"], true);
        assert_eq!(metadata["model"], "gpt-5.6-luna");
        assert_eq!(metadata["effort"], "xhigh");
    }

    #[test]
    fn list_metadata_reports_live_resume_activity_separately_from_inbox_check() {
        let internal_name = AgentName::try_from_str("resume-owner-codex").unwrap();
        let info = AgentInfo {
            internal_name,
            has_tab: true,
            topology: Topology::WorktreePerAgent,
            agent_dir: None,
            worktree_path: None,
            slug: None,
            agent_type: Some(ServiceAgentType::Codex),
            pr: None,
            last_activity_at: Some(1_700_000_000),
        };
        let proto = service_info_to_proto(
            &info,
            AgentListMetadata {
                birth_branch: "main.resume-owner-codex".to_string(),
                has_unread: false,
                last_check_inbox_at: 0,
                last_activity_at: 1_700_000_000,
                is_alive: agent_is_alive(&info),
                last_known_routing: None,
                routing_retired: false,
                routing_exit_code: None,
            },
        );

        assert!(proto.is_alive);
        assert_eq!(proto.last_check_inbox_at, 0);
        assert_eq!(proto.last_activity_at, 1_700_000_000);
    }

    #[tokio::test]
    async fn list_metadata_reports_retired_last_known_routing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let routing =
            RoutingInfo::window(crate::services::tmux_ipc::WindowId::parse("@17").unwrap());
        let agent_dir = temp_dir.path().join("agent");
        let worktree_path = temp_dir.path().join("worktree");
        tokio::fs::create_dir_all(&agent_dir).await.unwrap();
        tokio::fs::create_dir_all(&worktree_path).await.unwrap();
        tokio::fs::write(agent_dir.join("dispatch_intent"), "intent-715\n")
            .await
            .unwrap();
        routing.write_to_dir(&agent_dir).await.unwrap();
        crate::services::agent_control::start_invocation(
            &agent_dir,
            ServiceAgentType::OpenCode,
            InvocationTrigger::ResumePr,
            routing.clone(),
            Some(715),
            Some("abc123".to_string()),
        )
        .await
        .unwrap();
        tokio::fs::remove_file(agent_dir.join("routing.json"))
            .await
            .unwrap();
        finish_invocation_and_tombstone(&agent_dir, &routing, InvocationStatus::Exited, Some(0))
            .await
            .unwrap();

        let snapshot = read_agent_routing_snapshot(Some(&agent_dir)).await;
        assert_eq!(
            snapshot
                .routing
                .as_ref()
                .and_then(|routing| routing.window_id.as_ref())
                .map(ToString::to_string),
            Some("@17".to_string())
        );
        assert!(snapshot.retired);
        assert_eq!(snapshot.exit_code, Some(0));

        let info = AgentInfo {
            internal_name: AgentName::try_from_str("issue-715-opencode").unwrap(),
            has_tab: true,
            topology: Topology::WorktreePerAgent,
            agent_dir: Some(agent_dir),
            worktree_path: Some(worktree_path.clone()),
            slug: None,
            agent_type: Some(ServiceAgentType::OpenCode),
            pr: None,
            last_activity_at: None,
        };
        let (is_alive, _) = resolve_agent_liveness(&info).await;
        assert!(!is_alive);
        let proto = service_info_to_proto(
            &info,
            AgentListMetadata {
                birth_branch: "main.issue-715-opencode".to_string(),
                has_unread: false,
                last_check_inbox_at: 0,
                last_activity_at: 0,
                is_alive: false,
                last_known_routing: snapshot.routing,
                routing_retired: snapshot.retired,
                routing_exit_code: snapshot.exit_code,
            },
        );

        assert_eq!(proto.mux_window, "@17");
        assert_eq!(proto.error, "retired routing (exit_code=0)");
        assert_eq!(proto.intent_id, "intent-715");
        assert_eq!(proto.worktree_path, worktree_path.display().to_string());
        assert!(!proto.is_alive);
    }

    #[tokio::test]
    async fn resolve_agent_liveness_rejects_retired_routing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let routing =
            RoutingInfo::window(crate::services::tmux_ipc::WindowId::parse("@23").unwrap());
        let agent_dir = temp_dir.path().join("retired-agent");
        tokio::fs::create_dir_all(&agent_dir).await.unwrap();
        routing.write_to_dir(&agent_dir).await.unwrap();
        tokio::fs::write(agent_dir.join("exited_at"), "1")
            .await
            .unwrap();

        let info = AgentInfo {
            internal_name: AgentName::try_from_str("retired-opencode").unwrap(),
            has_tab: true,
            topology: Topology::WorktreePerAgent,
            agent_dir: Some(agent_dir),
            worktree_path: None,
            slug: None,
            agent_type: Some(ServiceAgentType::OpenCode),
            pr: None,
            last_activity_at: None,
        };

        let (is_alive, snapshot) = resolve_agent_liveness(&info).await;

        assert!(snapshot.retired);
        assert!(!is_alive);
    }

    #[tokio::test]
    async fn list_metadata_distinguishes_agents_without_routing_history() {
        let temp_dir = tempfile::tempdir().unwrap();
        let snapshot = read_agent_routing_snapshot(Some(temp_dir.path())).await;
        assert!(snapshot.routing.is_none());
        assert!(!snapshot.retired);
        assert_eq!(snapshot.exit_code, None);

        let info = AgentInfo {
            internal_name: AgentName::try_from_str("legacy-opencode").unwrap(),
            has_tab: false,
            topology: Topology::WorktreePerAgent,
            agent_dir: Some(temp_dir.path().to_path_buf()),
            worktree_path: None,
            slug: None,
            agent_type: Some(ServiceAgentType::OpenCode),
            pr: None,
            last_activity_at: None,
        };
        let proto = service_info_to_proto(
            &info,
            AgentListMetadata {
                birth_branch: String::new(),
                has_unread: false,
                last_check_inbox_at: 0,
                last_activity_at: 0,
                is_alive: false,
                last_known_routing: snapshot.routing,
                routing_retired: snapshot.retired,
                routing_exit_code: snapshot.exit_code,
            },
        );

        assert!(proto.mux_window.is_empty());
        assert!(proto.pane_id.is_empty());
        assert_eq!(proto.error, "no routing recorded");
    }

    #[tokio::test]
    async fn test_tombstone_agent_by_pane_retires_routing_and_writes_exited_at() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path();
        let agent_dir = project_dir.join(".exo/agents/worker-opencode");
        tokio::fs::create_dir_all(&agent_dir).await.unwrap();
        let pane_id = crate::services::tmux_ipc::PaneId::parse("%42").unwrap();
        RoutingInfo::pane(pane_id, "TL")
            .write_to_dir(&agent_dir)
            .await
            .unwrap();

        assert!(tombstone_agent_by_pane(project_dir, "%42").await);
        assert!(agent_dir.join("exited_at").exists());
        assert!(agent_dir.join("routing.json").exists());
    }

    fn test_review(state: &str, commit_id: Option<&str>) -> ForgejoPullRequestReview {
        ForgejoPullRequestReview {
            id: None,
            state: state.to_string(),
            body: String::new(),
            commit_id: commit_id.map(str::to_string),
            submitted_at: None,
            author_login: None,
            dismissed: false,
            stale: false,
        }
    }

    #[test]
    fn review_authorization_rejects_owner_login() {
        assert!(!review_author_matches_reviewer_login(
            Some("pr-owner"),
            Some("exomonad-reviewer"),
        ));
    }

    #[test]
    fn review_authorization_rejects_unrelated_registered_login() {
        assert!(!review_author_matches_reviewer_login(
            Some("other-registered-agent"),
            Some("exomonad-reviewer"),
        ));
    }

    #[test]
    fn review_authorization_rejects_unregistered_login() {
        assert!(!review_author_matches_reviewer_login(
            Some("unknown-forgejo-login"),
            Some("exomonad-reviewer"),
        ));
    }

    #[test]
    fn review_authorization_accepts_the_reviewer_service_account_login() {
        assert!(review_author_matches_reviewer_login(
            Some("Exomonad-Reviewer"),
            Some("exomonad-reviewer"),
        ));
    }

    #[test]
    fn watcher_pr_review_state_prefers_current_head_changes_requested() {
        let reviews = vec![
            test_review("APPROVED", Some("abc123")),
            test_review("REQUEST_CHANGES", Some("abc123")),
            test_review("APPROVED", Some("oldsha")),
        ];

        let (state, count) = review_state_from_forgejo_reviews(&reviews, "abc123");

        assert_eq!(state, "changes_requested");
        assert_eq!(count, 2);
    }

    #[test]
    fn watcher_pr_review_state_uses_latest_active_current_head_verdict() {
        let reviews = vec![
            test_review("REQUEST_CHANGES", Some("abc123")),
            test_review("APPROVED", Some("abc123")),
        ];

        let (state, count) = review_state_from_forgejo_reviews(&reviews, "abc123");

        assert_eq!(state, "approved");
        assert_eq!(count, 2);
    }

    #[test]
    fn dismissed_current_head_approval_is_not_review_evidence() {
        let mut dismissed = test_review("APPROVED", Some("abc123"));
        dismissed.dismissed = true;
        let active = test_review("APPROVED", Some("abc123"));

        let (state, count) = review_state_from_forgejo_reviews(&[dismissed, active], "abc123");

        assert_eq!(state, "approved");
        assert_eq!(count, 1);
    }

    #[test]
    fn watcher_review_evidence_requires_full_current_head() {
        let reviews = vec![
            test_review("APPROVED", None),
            test_review("APPROVED", Some("oldsha")),
            test_review("APPROVED", Some("abc123")),
            test_review("DISMISSED", Some("abc123")),
        ];

        let latest = latest_exact_forgejo_review(&reviews, "abc123")
            .expect("current-head review should be selected");
        assert_eq!(latest.commit_id.as_deref(), Some("abc123"));
        assert_eq!(latest.state, "APPROVED");
        assert!(latest_exact_forgejo_review(&reviews, "missing").is_none());
        assert_eq!(
            review_state_from_forgejo_reviews(&reviews, "abc123").0,
            "approved"
        );
    }

    #[tokio::test]
    async fn clear_reviewer_review_artifacts_removes_legacy_review_file_and_watcher_state() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = dir.path().join(".exo/reviews");
        std::fs::create_dir_all(&reviews).unwrap();
        std::fs::write(reviews.join("pr_7.json"), "{}").unwrap();

        let state_path = dir.path().join(".exo/watcher-state.json");
        std::fs::write(
            &state_path,
            r#"{"prs":{"7":{"phase":"stuck"},"8":{"phase":"ok"}},"other":true}"#,
        )
        .unwrap();

        clear_reviewer_review_artifacts(dir.path(), 7)
            .await
            .unwrap();

        assert!(!reviews.join("pr_7.json").exists());
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        assert!(state["prs"].get("7").is_none());
        assert!(state["prs"].get("8").is_some());
    }

    #[test]
    fn cleanup_reviewer_leaf_response_fails_when_no_reviewer_window_was_killed() {
        let response = cleanup_reviewer_leaf_response(7, Vec::new(), Ok(()));

        assert!(!response.success);
        assert_eq!(response.pr_number, 7);
        assert!(response.cleaned_reviewers.is_empty());
        assert_eq!(
            response.error,
            "No reviewer tmux windows matched pattern review-pr-7-"
        );
    }

    #[test]
    fn cleanup_reviewer_leaf_response_succeeds_when_reviewer_window_was_killed() {
        let response =
            cleanup_reviewer_leaf_response(7, vec!["review-pr-7-codex".to_string()], Ok(()));

        assert!(response.success);
        assert_eq!(response.error, "");
        assert_eq!(response.cleaned_reviewers, vec!["review-pr-7-codex"]);
    }

    #[tokio::test]
    async fn tombstone_reviewer_agent_dirs_matches_only_requested_pr() {
        let dir = tempfile::tempdir().unwrap();
        let agents_dir = dir.path().join(".exo/agents");
        let matching_agent = agents_dir.join("review-pr-7-codex");
        let forced_matching_agent = agents_dir.join("review-pr-7-123-opencode");
        let other_pr_agent = agents_dir.join("review-pr-70-codex");
        let other_agent = agents_dir.join("feature-codex");

        for agent_dir in [
            &matching_agent,
            &forced_matching_agent,
            &other_pr_agent,
            &other_agent,
        ] {
            tokio::fs::create_dir_all(agent_dir).await.unwrap();
            tokio::fs::write(agent_dir.join("routing.json"), "{}")
                .await
                .unwrap();
        }

        tombstone_reviewer_agent_dirs(dir.path(), 7).await;

        assert!(matching_agent.join("exited_at").exists());
        assert!(matching_agent.join("routing.json").exists());
        assert!(forced_matching_agent.join("exited_at").exists());
        assert!(forced_matching_agent.join("routing.json").exists());
        assert!(!other_pr_agent.join("exited_at").exists());
        assert!(other_pr_agent.join("routing.json").exists());
        assert!(!other_agent.join("exited_at").exists());
        assert!(other_agent.join("routing.json").exists());
    }

    #[tokio::test]
    async fn reset_reviewer_restart_artifacts_resets_persisted_flags() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = dir.path().join(".exo/reviews");
        std::fs::create_dir_all(&reviews).unwrap();
        std::fs::write(reviews.join("pr_7.json"), "{}").unwrap();

        let state_path = dir.path().join(".exo/watcher-state.json");
        std::fs::write(
            &state_path,
            r#"{"prs":{"7":{"rounds":3,"stuck":true,"needs_human_review":true,"last_head_sha":"abc123","last_review_fingerprint":"old"},"8":{"rounds":2,"stuck":true,"needs_human_review":true}}}"#,
        )
        .unwrap();

        let reset = reset_reviewer_restart_artifacts(dir.path(), 7)
            .await
            .unwrap();

        assert_eq!(
            reset,
            RestartReviewArtifactReset {
                watcher_state_found: true,
                legacy_review_file_removed: true,
            }
        );
        assert!(!reviews.join("pr_7.json").exists());
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(state["prs"]["7"]["rounds"], 0);
        assert_eq!(state["prs"]["7"]["stuck"], false);
        assert_eq!(state["prs"]["7"]["needs_human_review"], false);
        assert_eq!(state["prs"]["7"]["last_head_sha"], "abc123");
        assert!(state["prs"]["7"].get("last_review_fingerprint").is_none());
        assert_eq!(state["prs"]["8"]["rounds"], 2);
    }

    #[test]
    fn restart_review_requires_open_unmerged_pr() {
        let mut closed = restart_test_pr();
        closed.state = "closed".to_string();
        let error = ensure_open_unmerged_pr(&closed, 7).unwrap_err().to_string();
        assert!(error.contains("not open and unmerged"));
        assert!(error.contains("replace_close_pr"));

        let mut merged = restart_test_pr();
        merged.merged = true;
        let error = ensure_open_unmerged_pr(&merged, 7).unwrap_err().to_string();
        assert!(error.contains("not open and unmerged"));

        let open = restart_test_pr();
        assert!(ensure_open_unmerged_pr(&open, 7).is_ok());
    }

    #[test]
    fn replace_pr_accepts_open_and_closed_unmerged_targets() {
        let open = restart_test_pr();
        assert!(ensure_replaceable_unmerged_pr(&open, 7).is_ok());

        let mut merged = restart_test_pr();
        merged.state = "closed".to_string();
        merged.merged = true;
        let error = ensure_replaceable_unmerged_pr(&merged, 7)
            .unwrap_err()
            .to_string();
        assert!(error.contains("merged"));

        let mut closed = restart_test_pr();
        closed.state = "closed".to_string();
        assert!(ensure_replaceable_unmerged_pr(&closed, 7).is_ok());

        let mut unknown = restart_test_pr();
        unknown.state = "draft".to_string();
        let error = ensure_replaceable_unmerged_pr(&unknown, 7)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unsupported state"));
    }

    #[test]
    fn replace_closed_pr_enforces_leaf_identity_and_source_base_separation() {
        assert!(leaf_identity_matches("old-leaf-codex", "old-leaf-codex"));
        assert!(leaf_identity_matches("old-leaf", "old-leaf-codex"));
        assert!(!leaf_identity_matches("other-leaf-codex", "old-leaf-codex"));

        let identity = AgentIdentity::new("fresh-leaf".to_string(), ServiceAgentType::Codex);
        let branch = BirthBranch::try_from_str("release/2026")
            .unwrap()
            .child(identity.internal_name().as_ref());
        assert_eq!(branch.to_string(), "release/2026.fresh-leaf-codex");
        assert_ne!(branch.to_string(), "old-pr-head");
    }

    #[test]
    fn leaf_subtree_response_reports_actual_branch_for_new_and_resumed_leaves() {
        let result = crate::services::agent_control::SpawnResult {
            agent_dir: PathBuf::from(".exo/agents/fix-pr97-ci-codex"),
            worktree_path: PathBuf::from(".exo/worktrees/fix-pr97-ci-codex"),
            branch_name: "main.fix-pr97-ci".to_string(),
            agent_name: AgentName::try_from_str("fix-pr97-ci-codex").unwrap(),
            issue_title: "fix CI".to_string(),
            agent_type: ServiceAgentType::Codex,
            pane_id: None,
        };
        let response = leaf_subtree_result_to_proto("fix-pr97-ci", &result).unwrap();
        assert_eq!(response.branch_name, "main.fix-pr97-ci");
        assert_eq!(response.worktree_path, ".exo/worktrees/fix-pr97-ci-codex");
        let response = subtree_result_to_proto("fix-pr97-ci", &result).unwrap();
        assert_eq!(response.branch_name, "main.fix-pr97-ci");
        assert_eq!(response.worktree_path, ".exo/worktrees/fix-pr97-ci-codex");

        let resumed = crate::services::agent_control::SpawnResult {
            branch_name: "main.rebase-pr95-main-conflicts-opencode".to_string(),
            ..result
        };
        let response =
            leaf_subtree_result_to_proto("rebase-pr95-main-conflicts-opencode", &resumed).unwrap();
        assert_eq!(
            response.branch_name,
            "main.rebase-pr95-main-conflicts-opencode"
        );
    }

    #[test]
    fn branch_response_rejects_missing_actual_branch() {
        let result = crate::services::agent_control::SpawnResult {
            agent_dir: PathBuf::new(),
            worktree_path: PathBuf::new(),
            branch_name: String::new(),
            agent_name: AgentName::try_from_str("missing-branch-codex").unwrap(),
            issue_title: String::new(),
            agent_type: ServiceAgentType::Codex,
            pane_id: None,
        };
        let error = leaf_subtree_result_to_proto("missing-branch", &result).unwrap_err();
        assert!(error.to_string().contains("actual git branch"));
    }

    #[test]
    fn replacement_record_is_retry_safe_and_preserves_failure_details() {
        let mut record = ReplacementRecord::new(
            540,
            7,
            "closed",
            false,
            "main.old-leaf-codex",
            "abc123",
            "main",
            "old-leaf-codex",
            "fresh-leaf",
            "main.fresh-leaf-codex",
            Path::new(".exo/worktrees/fresh-leaf-codex"),
        );
        assert!(record.matches_request(540, 7, "old-leaf-codex", "fresh-leaf", "abc123", "main"));
        record.spawn_status = "spawn_failed".to_string();
        record.error = "tmux unavailable".to_string();
        let response = record.to_response(false);
        assert!(!response.success);
        assert_eq!(response.source_head_sha, "abc123");
        assert_eq!(response.original_base_branch, "main");
        assert!(response.next_action.contains("retry"));
    }

    #[test]
    fn reviewer_window_matches_pr_uses_tmux_reviewer_window_pattern() {
        assert!(reviewer_window_matches_pr("review-pr-7-codex", 7));
        assert!(reviewer_window_matches_pr("2:review-pr-7-123-codex", 7));
        assert!(!reviewer_window_matches_pr("review-pr-70-codex", 7));
        assert!(!reviewer_window_matches_pr("issue-7-codex", 7));
    }

    /// The reviewer route is operator configuration, never a caller request.
    ///
    /// `spawn_reviewer` is the only reviewer-spawn surface exposed to a TL or
    /// the WASM guest, and `restart_review` only resets a cycle. If a harness,
    /// model, effort or agent-type field is ever added to either request, this
    /// test fails so the change must go through the configured-route guard
    /// instead of becoming an unguarded per-call override.
    #[test]
    fn reviewer_effect_requests_cannot_override_the_configured_route() {
        let proto = include_str!("../../../../proto/effects/agent.proto");
        let spawn_reviewer = proto
            .split("message SpawnReviewerRequest {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("SpawnReviewerRequest is declared");
        let restart_review = proto
            .split("message RestartReviewRequest {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("RestartReviewRequest is declared");
        for (name, block) in [
            ("SpawnReviewerRequest", spawn_reviewer),
            ("RestartReviewRequest", restart_review),
        ] {
            for forbidden in ["harness", "model", "effort", "agent_type"] {
                assert!(
                    !block.contains(forbidden),
                    "{name} must not carry a `{forbidden}` override: {block}"
                );
            }
        }

        let haskell = include_str!(
            "../../../../haskell/wasm-guest/src/ExoMonad/Guest/Tools/SpawnReviewer.hs"
        );
        let args = haskell
            .split("data SpawnReviewerArgs = SpawnReviewerArgs")
            .nth(1)
            .and_then(|rest| rest.split("deriving").next())
            .expect("SpawnReviewerArgs is declared");
        for forbidden in ["Harness", "Model", "Effort", "AgentType"] {
            assert!(
                !args.contains(forbidden),
                "the spawn_reviewer tool arguments must not carry a {forbidden} override: {args}"
            );
        }

        let effects = include_str!("../../../../tl_loop/client/effects.py");
        let reviewer_call = effects
            .split("def spawn_reviewer(")
            .nth(1)
            .and_then(|rest| rest.split("return self._call").next())
            .expect("the Python effect client declares spawn_reviewer");
        for forbidden in ["harness", "model", "effort", "agent_type"] {
            assert!(
                !reviewer_call.contains(forbidden),
                "the tl_loop spawn_reviewer effect must not carry a {forbidden} override: {reviewer_call}"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_review_fixture(
        project_dir: &std::path::Path,
        agent: &str,
        runtime: &str,
        status: &str,
        pr_number: u64,
        head_sha: &str,
        invocation_id: &str,
        started_at: u64,
    ) {
        let agent_dir = project_dir.join(".exo/agents").join(agent);
        std::fs::create_dir_all(&agent_dir).expect("create reviewer agent directory");
        let mut invocation = serde_json::json!({
            "invocation_id": invocation_id,
            "runtime": runtime,
            "trigger": "review",
            "routing": {"window_id": null, "pane_id": null, "parent_tab": null},
            "started_at": started_at,
            "status": status,
            "pr_number": pr_number,
            "head_sha": head_sha,
            "generation": 1,
            "runtime_agent_id": agent,
        });
        if status != "running" {
            invocation["ended_at"] = serde_json::json!(started_at + 1);
            invocation["exit_code"] = serde_json::json!(0);
        }
        std::fs::write(
            agent_dir.join("invocation.json"),
            serde_json::to_vec(&invocation).expect("serialize reviewer invocation"),
        )
        .expect("write reviewer invocation");
    }

    /// A review submitted after the operator changes the reviewer harness must
    /// be attributed to the replacement reviewer, and the owner self-review
    /// refusal must survive the identity change.
    #[tokio::test]
    async fn durable_review_author_after_a_reviewer_harness_change_is_the_replacement() {
        let temp = tempfile::tempdir().expect("temporary reviewer state");
        let project_dir = temp.path().to_path_buf();
        write_review_fixture(
            &project_dir,
            "review-pr-7-codex",
            "codex",
            "exited",
            7,
            "head-7",
            "invocation-old",
            10,
        );
        write_review_fixture(
            &project_dir,
            "review-pr-7-opencode",
            "opencode",
            "running",
            7,
            "head-7",
            "invocation-replacement",
            20,
        );

        let mut services = crate::services::Services::test();
        services.project_dir = project_dir.clone();
        services.agent_resolver =
            Arc::new(crate::services::AgentResolver::load(project_dir.clone()).await);

        assert_eq!(
            resolve_durable_review_author(
                &services,
                7,
                "head-7",
                Some("reviewer-bot"),
                Some("reviewer-bot"),
                None,
            )
            .await
            .as_deref(),
            Some("review-pr-7-opencode"),
            "the durable author lookup follows the replacement reviewer identity"
        );
        assert_eq!(
            resolve_durable_review_author(
                &services,
                7,
                "head-7",
                Some("reviewer-bot"),
                Some("reviewer-bot"),
                Some("review-pr-7-opencode"),
            )
            .await,
            None,
            "the owner self-review refusal survives the identity change"
        );
        assert_eq!(
            resolve_durable_review_author(
                &services,
                7,
                "head-7",
                Some("author-bot"),
                Some("reviewer-bot"),
                None,
            )
            .await,
            None,
            "a login other than the configured reviewer account is never attributed"
        );
        assert_eq!(
            resolve_durable_review_author(
                &services,
                8,
                "head-7",
                Some("reviewer-bot"),
                Some("reviewer-bot"),
                None,
            )
            .await,
            None,
            "another pull request is never attributed"
        );
    }

    #[test]
    #[cfg(test)]
    fn cleanup_prs_for_leaf_matches_issue_and_leaf_identity() {
        let mut registry = PrRegistry::default();
        registry.prs.insert(
            3,
            PrEntry {
                number: 3,
                head_branch: "main.feature-codex".to_string(),
                base_branch: "main".to_string(),
                title: String::new(),
                body: String::new(),
                author_agent: "feature-codex".to_string(),
                author_role: "dev".to_string(),
                created_at: chrono::Utc::now(),
                state: PrState::Merged,
                last_review_at: None,
                last_head_sha: None,
                approved_at_sha: None,
                reviewer_agent: None,
                reviewer_birth_branch: None,
                rounds: 0,
                stuck: false,
                needs_human_review: false,
                merge_blocked_on_ci: false,
                chainlink_issue_id: Some(335),
            },
        );

        let prs = cleanup_prs_for_leaf(&registry, 335, "feature-codex");

        assert_eq!(
            prs.iter().map(|(number, _)| *number).collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    #[cfg(test)]
    fn cleanup_prs_for_leaf_ignores_other_leaf_prs() {
        let mut registry = PrRegistry::default();
        registry.prs.insert(
            4,
            PrEntry {
                number: 4,
                head_branch: "main.other-codex".to_string(),
                base_branch: "main".to_string(),
                title: String::new(),
                body: String::new(),
                author_agent: "other-codex".to_string(),
                author_role: "dev".to_string(),
                created_at: chrono::Utc::now(),
                state: PrState::Open,
                last_review_at: None,
                last_head_sha: None,
                approved_at_sha: None,
                reviewer_agent: None,
                reviewer_birth_branch: None,
                rounds: 0,
                stuck: false,
                needs_human_review: false,
                merge_blocked_on_ci: false,
                chainlink_issue_id: Some(444),
            },
        );

        assert!(cleanup_prs_for_leaf(&registry, 335, "feature-codex").is_empty());
    }
}
