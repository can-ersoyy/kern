use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode};
use crate::git::{
    apply_worktree_changes, capture_git_snapshot, capture_worktree_changes, create_worktree,
    is_git_repo_with_head, remove_worktree,
};
use crate::orchestrator::context::{prepare_handoff_prompt, prepare_prompt_for_provider};
use crate::orchestrator::router::{RouteDecision, Subtask};
use crate::providers::{
    PermissionTx, ProviderRegistry, ProviderRequest, StreamEvent, TurnOutcome,
};
use crate::quota::{ProviderQuotaStatus, QuotaManager};
use crate::storage::{Storage, UsageStats};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerState {
    Queued,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
pub struct WorkerUpdate {
    pub worker_id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub read_only: bool,
    pub state: WorkerState,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ExecEvent {
    Routed(RouteDecision),
    Worker(WorkerUpdate),
    Stream(StreamEvent),
    Failover {
        from: String,
        to: String,
        reason: String,
    },
    Finished {
        final_text: String,
        provider: String,
        model: String,
        usage: UsageStats,
        duration_ms: u64,
    },
    Error(String),
}

pub struct Executor {
    config: Config,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
    permission_tx: Option<PermissionTx>,
}

impl Executor {
    pub fn new(
        config: Config,
        storage: Storage,
        registry: Arc<ProviderRegistry>,
        quota: Arc<QuotaManager>,
    ) -> Self {
        Self {
            config,
            storage,
            registry,
            quota,
            permission_tx: None,
        }
    }

    pub fn with_permission_tx(mut self, permission_tx: Option<PermissionTx>) -> Self {
        self.permission_tx = permission_tx;
        self
    }

    fn make_request(
        &self,
        prompt: String,
        model: String,
        effort: EffortLevel,
        permission_mode: PermissionMode,
        workspace: PathBuf,
        native_session_id: Option<String>,
    ) -> ProviderRequest {
        ProviderRequest {
            prompt,
            model,
            effort,
            permission_mode,
            workspace,
            native_session_id,
            allowed_tools: self.config.allowed_tools.clone(),
            sandbox: self.config.sandbox,
            permission_tx: self.permission_tx.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision(
        &self,
        decision: RouteDecision,
        session_id: &str,
        user_prompt: &str,
        permission_mode: PermissionMode,
        workspace: PathBuf,
        changed_files: &[String],
        quotas: &[ProviderQuotaStatus],
        tx: mpsc::UnboundedSender<ExecEvent>,
    ) -> Result<()> {
        let _ = tx.send(ExecEvent::Routed(decision.clone()));

        match decision {
            RouteDecision::Single {
                effort,
                target,
                reason: _,
                routed_by,
            } => {
                let allow_failover = !matches!(
                    routed_by.as_str(),
                    "manual" | "single-mode" | "user-alt"
                );
                self.execute_single_with_failover(
                    session_id,
                    user_prompt,
                    effort,
                    target,
                    permission_mode,
                    workspace,
                    changed_files,
                    quotas,
                    allow_failover,
                    tx,
                )
                .await
            }
            RouteDecision::Decomposed {
                reason: _,
                subtasks,
                routed_by: _,
            } => {
                self.execute_decomposed(
                    session_id,
                    subtasks,
                    permission_mode,
                    workspace,
                    changed_files,
                    tx,
                )
                .await
            }
            RouteDecision::Council {
                reason: _,
                members,
                synthesizer,
            } => {
                self.execute_council(
                    session_id,
                    user_prompt,
                    members,
                    synthesizer,
                    workspace,
                    changed_files,
                    tx,
                )
                .await
            }
            RouteDecision::Pipeline {
                reason: _,
                builder,
                reviewer,
            } => {
                self.execute_pipeline(
                    session_id,
                    user_prompt,
                    builder,
                    reviewer,
                    permission_mode,
                    workspace,
                    changed_files,
                    tx,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_with_failover(
        &self,
        session_id: &str,
        user_prompt: &str,
        effort: EffortLevel,
        initial_target: ModelTarget,
        permission_mode: PermissionMode,
        workspace: PathBuf,
        changed_files: &[String],
        quotas: &[ProviderQuotaStatus],
        allow_failover: bool,
        tx: mpsc::UnboundedSender<ExecEvent>,
    ) -> Result<()> {
        let mut candidates = vec![initial_target.clone()];
        if allow_failover {
            let mut push_unique = |t: &ModelTarget| {
                if !candidates
                    .iter()
                    .any(|c| c.provider == t.provider && c.model == t.model)
                    && quotas.iter().any(|q| q.provider == t.provider && q.eligible)
                {
                    candidates.push(t.clone());
                }
            };
            for t in self.config.tiers.targets_for(effort) {
                push_unique(t);
            }
            // Capability escalation ladder: if a Low-tier model fails or is incapable,
            // automatically escalate to Medium-tier models (without silently jumping to expensive Opus/Deep).
            if effort == EffortLevel::Low {
                for t in self.config.tiers.targets_for(EffortLevel::Medium) {
                    push_unique(t);
                }
            }
        }

        let mut last_error = String::from("No eligible provider available");
        for (idx, target) in candidates.iter().enumerate() {
            let Some(adapter) = self.registry.get(&target.provider) else {
                continue;
            };

            let worker_id = format!("main-{}", target.provider);
            let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                worker_id: worker_id.clone(),
                title: "Primary turn".to_string(),
                provider: target.provider.clone(),
                model: target.model.clone(),
                read_only: permission_mode == PermissionMode::Ask,
                state: WorkerState::Running,
                detail: None,
            }));

            let prepared = prepare_prompt_for_provider(
                &self.storage,
                session_id,
                &target.provider,
                user_prompt,
                changed_files,
                self.config.handoff_recent_turns,
            );

            let (stx, mut srx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd_handle = tokio::spawn(async move {
                while let Some(ev) = srx.recv().await {
                    let _ = fwd_tx.send(ExecEvent::Stream(ev));
                }
            });

            let used_native_resume = prepared.native_session_id.is_some();
            let req = self.make_request(
                prepared.prompt,
                target.model.clone(),
                target.effort,
                permission_mode,
                workspace.clone(),
                prepared.native_session_id,
            );

            let mut outcome = adapter.run_turn(&worker_id, req, stx).await;
            let _ = fwd_handle.await;

            // If a native --resume session failed (e.g. expired/deleted by the provider CLI),
            // clear the stale native session ID and retry once with kern's unified SQLite handoff.
            let resume_failed = used_native_resume
                && match &outcome {
                    Ok(out) => !out.rate_limited && out.error_message.is_some(),
                    Err(_) => true,
                };
            if resume_failed {
                let _ = self
                    .storage
                    .clear_native_session_id(session_id, &target.provider);
                let handoff = prepare_handoff_prompt(
                    &self.storage,
                    session_id,
                    user_prompt,
                    changed_files,
                    self.config.handoff_recent_turns,
                );
                let (stx2, mut srx2) = mpsc::unbounded_channel();
                let fwd_tx2 = tx.clone();
                let fwd_handle2 = tokio::spawn(async move {
                    while let Some(ev) = srx2.recv().await {
                        let _ = fwd_tx2.send(ExecEvent::Stream(ev));
                    }
                });
                let retry_req = self.make_request(
                    handoff.prompt,
                    target.model.clone(),
                    target.effort,
                    permission_mode,
                    workspace.clone(),
                    None,
                );
                outcome = adapter.run_turn(&worker_id, retry_req, stx2).await;
                let _ = fwd_handle2.await;
            }

            match outcome {
                Ok(out) if !out.rate_limited && out.error_message.is_none() => {
                    if let Some(incapable_reason) = looks_incapable_or_empty(&out) {
                        if let Some(next) = candidates.get(idx + 1) {
                            let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                                worker_id,
                                title: "Primary turn".to_string(),
                                provider: target.provider.clone(),
                                model: target.model.clone(),
                                read_only: permission_mode == PermissionMode::Ask,
                                state: WorkerState::Failed,
                                detail: Some(format!("escalating: {incapable_reason}")),
                            }));
                            let _ = tx.send(ExecEvent::Failover {
                                from: target.display_id(),
                                to: next.display_id(),
                                reason: format!("auto-escalated ({incapable_reason})"),
                            });
                            last_error = incapable_reason.to_string();
                            continue;
                        }
                    }

                    if let Some(ref sid) = out.native_session_id {
                        let _ = self
                            .storage
                            .set_native_session_id(session_id, &target.provider, sid);
                    }
                    let _ = self.storage.append_turn(
                        session_id,
                        "assistant",
                        &out.final_text,
                        Some(&target.provider),
                        Some(&target.model),
                        Some(target.effort),
                        &out.usage,
                        out.duration_ms,
                    );
                    let _ = self.storage.record_usage(
                        &target.provider,
                        &target.model,
                        Some(session_id),
                        &out.usage,
                    );
                    let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                        worker_id,
                        title: "Primary turn".to_string(),
                        provider: target.provider.clone(),
                        model: target.model.clone(),
                        read_only: permission_mode == PermissionMode::Ask,
                        state: WorkerState::Done,
                        detail: Some(format!("{}ms", out.duration_ms)),
                    }));
                    let _ = tx.send(ExecEvent::Finished {
                        final_text: out.final_text,
                        provider: target.provider.clone(),
                        model: target.model.clone(),
                        usage: out.usage,
                        duration_ms: out.duration_ms,
                    });
                    return Ok(());
                }
                Ok(out) if out.rate_limited => {
                    let reason = out
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "rate limited".to_string());
                    self.quota.record_rate_limit(
                        &target.provider,
                        &reason,
                        out.rate_limit_retry_after_secs,
                    );
                    let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                        worker_id,
                        title: "Primary turn".to_string(),
                        provider: target.provider.clone(),
                        model: target.model.clone(),
                        read_only: permission_mode == PermissionMode::Ask,
                        state: WorkerState::Failed,
                        detail: Some("rate limited".to_string()),
                    }));
                    if let Some(next) = candidates.get(idx + 1) {
                        let _ = tx.send(ExecEvent::Failover {
                            from: target.display_id(),
                            to: next.display_id(),
                            reason: reason.clone(),
                        });
                    }
                    last_error = reason;
                }
                Ok(out) => {
                    let reason = out
                        .error_message
                        .unwrap_or_else(|| "provider execution failed".to_string());
                    let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                        worker_id,
                        title: "Primary turn".to_string(),
                        provider: target.provider.clone(),
                        model: target.model.clone(),
                        read_only: permission_mode == PermissionMode::Ask,
                        state: WorkerState::Failed,
                        detail: Some(reason.clone()),
                    }));
                    if let Some(next) = candidates.get(idx + 1) {
                        let _ = tx.send(ExecEvent::Failover {
                            from: target.display_id(),
                            to: next.display_id(),
                            reason: format!("auto-escalated after error: {reason}"),
                        });
                        last_error = reason;
                        continue;
                    }
                    last_error = reason;
                    break;
                }
                Err(e) => {
                    last_error = e.to_string();
                    let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                        worker_id,
                        title: "Primary turn".to_string(),
                        provider: target.provider.clone(),
                        model: target.model.clone(),
                        read_only: permission_mode == PermissionMode::Ask,
                        state: WorkerState::Failed,
                        detail: Some(last_error.clone()),
                    }));
                    if let Some(next) = candidates.get(idx + 1) {
                        let _ = tx.send(ExecEvent::Failover {
                            from: target.display_id(),
                            to: next.display_id(),
                            reason: format!("auto-escalated after spawn error: {last_error}"),
                        });
                        continue;
                    }
                    break;
                }
            }
        }

        let _ = tx.send(ExecEvent::Error(last_error));
        Ok(())
    }

    async fn execute_decomposed(
        &self,
        session_id: &str,
        subtasks: Vec<Subtask>,
        permission_mode: PermissionMode,
        workspace: PathBuf,
        changed_files: &[String],
        tx: mpsc::UnboundedSender<ExecEvent>,
    ) -> Result<()> {
        for st in &subtasks {
            let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                worker_id: st.id.clone(),
                title: st.title.clone(),
                provider: st.provider.clone(),
                model: st.model.clone(),
                read_only: st.read_only,
                state: WorkerState::Queued,
                detail: None,
            }));
        }

        let mut completed_outputs: HashMap<String, String> = HashMap::new();
        let mut completed_ids: HashSet<String> = HashSet::new();
        let mut remaining: Vec<Subtask> = subtasks;
        let mut total_usage = UsageStats::default();
        let mut total_duration_ms = 0u64;
        let mut combined_sections: Vec<String> = Vec::new();

        while !remaining.is_empty() {
            // Find all subtasks whose dependencies are satisfied.
            let (ready, pending): (Vec<Subtask>, Vec<Subtask>) = remaining
                .into_iter()
                .partition(|st| st.depends_on.iter().all(|d| completed_ids.contains(d)));

            if ready.is_empty() {
                // Break dependency cycle defensively by running the first pending task.
                let mut rest = pending;
                let first = rest.remove(0);
                remaining = rest;
                let (out, sec) = self
                    .run_subtask(
                        session_id,
                        &first,
                        permission_mode,
                        &workspace,
                        changed_files,
                        &completed_outputs,
                        tx.clone(),
                    )
                    .await?;
                total_usage.add_assign(&out.usage);
                total_duration_ms += out.duration_ms;
                completed_ids.insert(first.id.clone());
                completed_outputs.insert(first.id.clone(), out.final_text);
                combined_sections.push(sec);
                continue;
            }

            remaining = pending;

            let (read_only_tasks, edit_tasks): (Vec<Subtask>, Vec<Subtask>) =
                ready.into_iter().partition(|st| st.read_only);

            // 1. Run all ready read-only subtasks in parallel!
            if !read_only_tasks.is_empty() {
                let mut join_set = JoinSet::new();
                for st in read_only_tasks {
                    let adapter = self.registry.get(&st.provider);
                    let storage = self.storage.clone();
                    let sid = session_id.to_string();
                    let ws = workspace.clone();
                    let tx_c = tx.clone();
                    let upstream = build_upstream_context(&st, &completed_outputs);
                    let changed = changed_files.to_vec();
                    let handoff_turns = self.config.handoff_recent_turns;

                    join_set.spawn(async move {
                        let _ = tx_c.send(ExecEvent::Worker(WorkerUpdate {
                            worker_id: st.id.clone(),
                            title: st.title.clone(),
                            provider: st.provider.clone(),
                            model: st.model.clone(),
                            read_only: true,
                            state: WorkerState::Running,
                            detail: None,
                        }));

                        let Some(adapter) = adapter else {
                            return (
                                st,
                                TurnOutcome {
                                    error_message: Some("Provider not found".into()),
                                    ..Default::default()
                                },
                            );
                        };

                        let full_prompt = if upstream.is_empty() {
                            st.prompt.clone()
                        } else {
                            format!("{upstream}\n\nSubtask:\n{}", st.prompt)
                        };
                        let prepared = prepare_prompt_for_provider(
                            &storage,
                            &sid,
                            &st.provider,
                            &full_prompt,
                            &changed,
                            handoff_turns,
                        );

                        let (stx, mut srx) = mpsc::unbounded_channel();
                        let fwd = tx_c.clone();
                        let fwd_handle = tokio::spawn(async move {
                            while let Some(ev) = srx.recv().await {
                                let _ = fwd.send(ExecEvent::Stream(ev));
                            }
                        });

                        let req = ProviderRequest {
                            prompt: prepared.prompt,
                            model: st.model.clone(),
                            effort: st.effort,
                            permission_mode: PermissionMode::Ask,
                            workspace: ws,
                            native_session_id: None,
                            allowed_tools: Vec::new(),
                            sandbox: false,
                            permission_tx: None,
                        };
                        let out = adapter
                            .run_turn(&st.id, req, stx)
                            .await
                            .unwrap_or_else(|e| TurnOutcome {
                                error_message: Some(e.to_string()),
                                ..Default::default()
                            });
                        let _ = fwd_handle.await;

                        let _ = storage.record_usage(&st.provider, &st.model, Some(&sid), &out.usage);
                        let _ = tx_c.send(ExecEvent::Worker(WorkerUpdate {
                            worker_id: st.id.clone(),
                            title: st.title.clone(),
                            provider: st.provider.clone(),
                            model: st.model.clone(),
                            read_only: true,
                            state: if out.error_message.is_none() {
                                WorkerState::Done
                            } else {
                                WorkerState::Failed
                            },
                            detail: out
                                .error_message
                                .clone()
                                .or_else(|| Some(format!("{}ms", out.duration_ms))),
                        }));
                        (st, out)
                    });
                }

                while let Some(Ok((st, out))) = join_set.join_next().await {
                    total_usage.add_assign(&out.usage);
                    total_duration_ms += out.duration_ms;
                    combined_sections.push(format!(
                        "### {} ({}:{})\n{}",
                        st.title, st.provider, st.model, out.final_text
                    ));
                    completed_ids.insert(st.id.clone());
                    completed_outputs.insert(st.id.clone(), out.final_text);
                }
            }

            // 2. Run ready file-editing subtasks: in parallel via isolated git worktrees when
            //    multiple independent edit tasks are ready, or directly when only one is ready.
            if edit_tasks.len() > 1
                && self.config.parallel_worktrees
                && is_git_repo_with_head(&workspace).await
            {
                let mut join_set = JoinSet::new();
                for st in edit_tasks {
                    let adapter = self.registry.get(&st.provider);
                    let storage = self.storage.clone();
                    let sid = session_id.to_string();
                    let ws = workspace.clone();
                    let tx_c = tx.clone();
                    let upstream = build_upstream_context(&st, &completed_outputs);
                    let changed = changed_files.to_vec();
                    let handoff_turns = self.config.handoff_recent_turns;
                    let allowed_tools = self.config.allowed_tools.clone();
                    let sandbox = self.config.sandbox;
                    let perm_tx = self.permission_tx.clone();

                    join_set.spawn(async move {
                        let _ = tx_c.send(ExecEvent::Worker(WorkerUpdate {
                            worker_id: st.id.clone(),
                            title: format!("{} [worktree]", st.title),
                            provider: st.provider.clone(),
                            model: st.model.clone(),
                            read_only: false,
                            state: WorkerState::Running,
                            detail: Some("creating worktree".into()),
                        }));

                        let Some(adapter) = adapter else {
                            return (
                                st,
                                TurnOutcome {
                                    error_message: Some("Provider not found".into()),
                                    ..Default::default()
                                },
                                None,
                            );
                        };

                        let wt_path = match create_worktree(&ws, &st.id).await {
                            Ok(p) => p,
                            Err(e) => {
                                return (
                                    st,
                                    TurnOutcome {
                                        error_message: Some(format!("Worktree setup failed: {e}")),
                                        ..Default::default()
                                    },
                                    None,
                                );
                            }
                        };

                        let full_prompt = if upstream.is_empty() {
                            st.prompt.clone()
                        } else {
                            format!("{upstream}\n\nSubtask:\n{}", st.prompt)
                        };
                        let prepared = prepare_prompt_for_provider(
                            &storage,
                            &sid,
                            &st.provider,
                            &full_prompt,
                            &changed,
                            handoff_turns,
                        );

                        let (stx, mut srx) = mpsc::unbounded_channel();
                        let fwd = tx_c.clone();
                        let fwd_handle = tokio::spawn(async move {
                            while let Some(ev) = srx.recv().await {
                                let _ = fwd.send(ExecEvent::Stream(ev));
                            }
                        });

                        let req = ProviderRequest {
                            prompt: prepared.prompt,
                            model: st.model.clone(),
                            effort: st.effort,
                            permission_mode,
                            workspace: wt_path.clone(),
                            native_session_id: None,
                            allowed_tools,
                            sandbox,
                            permission_tx: perm_tx,
                        };
                        let out = adapter
                            .run_turn(&st.id, req, stx)
                            .await
                            .unwrap_or_else(|e| TurnOutcome {
                                error_message: Some(e.to_string()),
                                ..Default::default()
                            });
                        let _ = fwd_handle.await;

                        let changes = capture_worktree_changes(&wt_path).await.ok();
                        remove_worktree(&ws, &wt_path).await;

                        let _ = storage.record_usage(&st.provider, &st.model, Some(&sid), &out.usage);
                        let _ = tx_c.send(ExecEvent::Worker(WorkerUpdate {
                            worker_id: st.id.clone(),
                            title: format!("{} [worktree]", st.title),
                            provider: st.provider.clone(),
                            model: st.model.clone(),
                            read_only: false,
                            state: if out.error_message.is_none() {
                                WorkerState::Done
                            } else {
                                WorkerState::Failed
                            },
                            detail: out
                                .error_message
                                .clone()
                                .or_else(|| Some(format!("{}ms", out.duration_ms))),
                        }));
                        (st, out, changes)
                    });
                }

                while let Some(Ok((st, out, changes))) = join_set.join_next().await {
                    total_usage.add_assign(&out.usage);
                    total_duration_ms = total_duration_ms.max(out.duration_ms);
                    let mut merge_note = String::new();
                    if let Some(ch) = changes {
                        if let Err(e) = apply_worktree_changes(&workspace, &ch).await {
                            merge_note = format!("\n\n[worktree merge warning: {e}]");
                        }
                    }
                    combined_sections.push(format!(
                        "### {} ({}:{} [worktree])\n{}{merge_note}",
                        st.title, st.provider, st.model, out.final_text
                    ));
                    completed_ids.insert(st.id.clone());
                    completed_outputs.insert(st.id.clone(), out.final_text);
                }
            } else {
                for st in edit_tasks {
                    let (out, sec) = self
                        .run_subtask(
                            session_id,
                            &st,
                            permission_mode,
                            &workspace,
                            changed_files,
                            &completed_outputs,
                            tx.clone(),
                        )
                        .await?;
                    total_usage.add_assign(&out.usage);
                    total_duration_ms += out.duration_ms;
                    completed_ids.insert(st.id.clone());
                    completed_outputs.insert(st.id.clone(), out.final_text);
                    combined_sections.push(sec);
                }
            }
        }

        let final_text = combined_sections.join("\n\n");
        let _ = self.storage.append_turn(
            session_id,
            "assistant",
            &final_text,
            Some("multi"),
            Some("decomposed"),
            None,
            &total_usage,
            total_duration_ms,
        );
        let _ = tx.send(ExecEvent::Finished {
            final_text,
            provider: "multi".to_string(),
            model: "decomposed".to_string(),
            usage: total_usage,
            duration_ms: total_duration_ms,
        });

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_subtask(
        &self,
        session_id: &str,
        st: &Subtask,
        permission_mode: PermissionMode,
        workspace: &Path,
        changed_files: &[String],
        completed_outputs: &HashMap<String, String>,
        tx: mpsc::UnboundedSender<ExecEvent>,
    ) -> Result<(TurnOutcome, String)> {
        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
            worker_id: st.id.clone(),
            title: st.title.clone(),
            provider: st.provider.clone(),
            model: st.model.clone(),
            read_only: st.read_only,
            state: WorkerState::Running,
            detail: None,
        }));

        let Some(adapter) = self.registry.get(&st.provider) else {
            let err = format!("Provider '{}' not registered", st.provider);
            let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                worker_id: st.id.clone(),
                title: st.title.clone(),
                provider: st.provider.clone(),
                model: st.model.clone(),
                read_only: st.read_only,
                state: WorkerState::Failed,
                detail: Some(err.clone()),
            }));
            return Ok((
                TurnOutcome {
                    error_message: Some(err.clone()),
                    ..Default::default()
                },
                format!("### {} (FAILED)\n{err}", st.title),
            ));
        };

        let upstream = build_upstream_context(st, completed_outputs);
        let full_prompt = if upstream.is_empty() {
            st.prompt.clone()
        } else {
            format!("{upstream}\n\nSubtask:\n{}", st.prompt)
        };
        let prepared = prepare_prompt_for_provider(
            &self.storage,
            session_id,
            &st.provider,
            &full_prompt,
            changed_files,
            self.config.handoff_recent_turns,
        );

        let (stx, mut srx) = mpsc::unbounded_channel();
        let fwd = tx.clone();
        let fwd_handle = tokio::spawn(async move {
            while let Some(ev) = srx.recv().await {
                let _ = fwd.send(ExecEvent::Stream(ev));
            }
        });

        let eff_mode = if st.read_only {
            PermissionMode::Ask
        } else {
            permission_mode
        };

        let req = self.make_request(
            prepared.prompt,
            st.model.clone(),
            st.effort,
            eff_mode,
            workspace.to_path_buf(),
            None,
        );

        let out = adapter
            .run_turn(&st.id, req, stx)
            .await
            .unwrap_or_else(|e| TurnOutcome {
                error_message: Some(e.to_string()),
                ..Default::default()
            });
        let _ = fwd_handle.await;

        let _ = self
            .storage
            .record_usage(&st.provider, &st.model, Some(session_id), &out.usage);

        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
            worker_id: st.id.clone(),
            title: st.title.clone(),
            provider: st.provider.clone(),
            model: st.model.clone(),
            read_only: st.read_only,
            state: if out.error_message.is_none() {
                WorkerState::Done
            } else {
                WorkerState::Failed
            },
            detail: out
                .error_message
                .clone()
                .or_else(|| Some(format!("{}ms", out.duration_ms))),
        }));

        let section = format!(
            "### {} ({}:{})\n{}",
            st.title, st.provider, st.model, out.final_text
        );
        Ok((out, section))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_council(
        &self,
        session_id: &str,
        user_prompt: &str,
        members: Vec<ModelTarget>,
        synthesizer: Option<ModelTarget>,
        workspace: PathBuf,
        changed_files: &[String],
        tx: mpsc::UnboundedSender<ExecEvent>,
    ) -> Result<()> {
        let mut join_set = JoinSet::new();

        for target in &members {
            let worker_id = format!("council-{}", target.provider);
            let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                worker_id: worker_id.clone(),
                title: format!("Council: {}", target.provider),
                provider: target.provider.clone(),
                model: target.model.clone(),
                read_only: true,
                state: WorkerState::Running,
                detail: None,
            }));

            let adapter = self.registry.get(&target.provider);
            let storage = self.storage.clone();
            let sid = session_id.to_string();
            let ws = workspace.clone();
            let tx_c = tx.clone();
            let prompt = user_prompt.to_string();
            let changed = changed_files.to_vec();
            let handoff_turns = self.config.handoff_recent_turns;
            let target_c = target.clone();

            join_set.spawn(async move {
                let Some(adapter) = adapter else {
                    return (
                        worker_id,
                        target_c,
                        TurnOutcome {
                            error_message: Some("Provider not registered".into()),
                            ..Default::default()
                        },
                    );
                };

                let prepared = prepare_prompt_for_provider(
                    &storage,
                    &sid,
                    &target_c.provider,
                    &prompt,
                    &changed,
                    handoff_turns,
                );

                let (stx, mut srx) = mpsc::unbounded_channel();
                let fwd = tx_c.clone();
                let fwd_handle = tokio::spawn(async move {
                    while let Some(ev) = srx.recv().await {
                        let _ = fwd.send(ExecEvent::Stream(ev));
                    }
                });

                let req = ProviderRequest {
                    prompt: prepared.prompt,
                    model: target_c.model.clone(),
                    effort: target_c.effort,
                    permission_mode: PermissionMode::Ask,
                    workspace: ws,
                    native_session_id: None,
                    allowed_tools: Vec::new(),
                    sandbox: false,
                    permission_tx: None,
                };
                let out = adapter
                    .run_turn(&worker_id, req, stx)
                    .await
                    .unwrap_or_else(|e| TurnOutcome {
                        error_message: Some(e.to_string()),
                        ..Default::default()
                    });
                let _ = fwd_handle.await;

                let _ =
                    storage.record_usage(&target_c.provider, &target_c.model, Some(&sid), &out.usage);
                let _ = tx_c.send(ExecEvent::Worker(WorkerUpdate {
                    worker_id: worker_id.clone(),
                    title: format!("Council: {}", target_c.provider),
                    provider: target_c.provider.clone(),
                    model: target_c.model.clone(),
                    read_only: true,
                    state: if out.error_message.is_none() {
                        WorkerState::Done
                    } else {
                        WorkerState::Failed
                    },
                    detail: out
                        .error_message
                        .clone()
                        .or_else(|| Some(format!("{}ms", out.duration_ms))),
                }));

                (worker_id, target_c, out)
            });
        }

        let mut results: Vec<(ModelTarget, TurnOutcome)> = Vec::new();
        let mut total_usage = UsageStats::default();
        let mut max_duration_ms = 0u64;

        while let Some(Ok((_wid, target, out))) = join_set.join_next().await {
            total_usage.add_assign(&out.usage);
            max_duration_ms = max_duration_ms.max(out.duration_ms);
            results.push((target, out));
        }

        let mut sections = Vec::new();
        for (target, out) in &results {
            if let Some(ref err) = out.error_message {
                sections.push(format!("### {} (FAILED)\n{err}", target.display_id()));
            } else {
                sections.push(format!(
                    "### {} ({}ms)\n{}",
                    target.display_id(),
                    out.duration_ms,
                    out.final_text.trim()
                ));
            }
        }

        // Synthesize if >=2 providers succeeded and we have a synthesizer
        let succeeded: Vec<&(ModelTarget, TurnOutcome)> = results
            .iter()
            .filter(|(_, o)| o.error_message.is_none() && !o.final_text.trim().is_empty())
            .collect();

        if succeeded.len() >= 2 {
            if let Some(synth) = synthesizer {
                if let Some(adapter) = self.registry.get(&synth.provider) {
                    let wid = format!("council-synth-{}", synth.provider);
                    let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                        worker_id: wid.clone(),
                        title: "Council Synthesis".to_string(),
                        provider: synth.provider.clone(),
                        model: synth.model.clone(),
                        read_only: true,
                        state: WorkerState::Running,
                        detail: None,
                    }));

                    let synth_prompt = format!(
                        "You are synthesizing answers from multiple AI providers for the user's request.\n\
                         User request: {user_prompt}\n\n\
                         Provider responses:\n{}\n\n\
                         Write a concise synthesis highlighting: (1) key consensus, (2) notable differences or unique insights, and (3) the recommended best answer.",
                        sections.join("\n\n")
                    );

                    let (stx, mut srx) = mpsc::unbounded_channel();
                    let fwd = tx.clone();
                    let fwd_handle = tokio::spawn(async move {
                        while let Some(ev) = srx.recv().await {
                            let _ = fwd.send(ExecEvent::Stream(ev));
                        }
                    });
                    let req = self.make_request(
                        synth_prompt,
                        synth.model.clone(),
                        EffortLevel::Low,
                        PermissionMode::Ask,
                        workspace.clone(),
                        None,
                    );
                    if let Ok(out) = adapter.run_turn(&wid, req, stx).await {
                        let _ = fwd_handle.await;
                        total_usage.add_assign(&out.usage);
                        max_duration_ms += out.duration_ms;
                        let _ = self.storage.record_usage(
                            &synth.provider,
                            &synth.model,
                            Some(session_id),
                            &out.usage,
                        );
                        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                            worker_id: wid,
                            title: "Council Synthesis".to_string(),
                            provider: synth.provider.clone(),
                            model: synth.model.clone(),
                            read_only: true,
                            state: if out.error_message.is_none() {
                                WorkerState::Done
                            } else {
                                WorkerState::Failed
                            },
                            detail: Some(format!("{}ms", out.duration_ms)),
                        }));
                        if out.error_message.is_none() && !out.final_text.trim().is_empty() {
                            sections.push(format!(
                                "### Synthesis ({})\n{}",
                                synth.display_id(),
                                out.final_text.trim()
                            ));
                        }
                    } else {
                        let _ = fwd_handle.await;
                    }
                }
            }
        }

        let final_text = sections.join("\n\n");
        let _ = self.storage.append_turn(
            session_id,
            "assistant",
            &final_text,
            Some("council"),
            Some(&format!("{} providers", results.len())),
            None,
            &total_usage,
            max_duration_ms,
        );
        let _ = tx.send(ExecEvent::Finished {
            final_text,
            provider: "council".to_string(),
            model: format!("{} providers", results.len()),
            usage: total_usage,
            duration_ms: max_duration_ms,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_pipeline(
        &self,
        session_id: &str,
        user_prompt: &str,
        builder: ModelTarget,
        reviewer: ModelTarget,
        permission_mode: PermissionMode,
        workspace: PathBuf,
        changed_files: &[String],
        tx: mpsc::UnboundedSender<ExecEvent>,
    ) -> Result<()> {
        let mut total_usage = UsageStats::default();
        let mut total_ms = 0u64;

        // Stage 1: Builder implements / answers
        let build_wid = format!("pipe-build-{}", builder.provider);
        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
            worker_id: build_wid.clone(),
            title: "1. Build".to_string(),
            provider: builder.provider.clone(),
            model: builder.model.clone(),
            read_only: permission_mode == PermissionMode::Ask,
            state: WorkerState::Running,
            detail: None,
        }));
        let rev_wid = format!("pipe-review-{}", reviewer.provider);
        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
            worker_id: rev_wid.clone(),
            title: "2. Cross-Review".to_string(),
            provider: reviewer.provider.clone(),
            model: reviewer.model.clone(),
            read_only: true,
            state: WorkerState::Queued,
            detail: None,
        }));

        let build_adapter = self
            .registry
            .get(&builder.provider)
            .ok_or_else(|| anyhow::anyhow!("Builder provider '{}' not found", builder.provider))?;

        let prepared = prepare_prompt_for_provider(
            &self.storage,
            session_id,
            &builder.provider,
            user_prompt,
            changed_files,
            self.config.handoff_recent_turns,
        );

        let (stx, mut srx) = mpsc::unbounded_channel();
        let fwd = tx.clone();
        let fwd_handle = tokio::spawn(async move {
            while let Some(ev) = srx.recv().await {
                let _ = fwd.send(ExecEvent::Stream(ev));
            }
        });
        let build_out = build_adapter
            .run_turn(
                &build_wid,
                self.make_request(
                    prepared.prompt,
                    builder.model.clone(),
                    builder.effort,
                    permission_mode,
                    workspace.clone(),
                    prepared.native_session_id,
                ),
                stx,
            )
            .await?;
        let _ = fwd_handle.await;

        total_usage.add_assign(&build_out.usage);
        total_ms += build_out.duration_ms;
        if let Some(ref sid) = build_out.native_session_id {
            let _ = self
                .storage
                .set_native_session_id(session_id, &builder.provider, sid);
        }
        let _ = self.storage.record_usage(
            &builder.provider,
            &builder.model,
            Some(session_id),
            &build_out.usage,
        );
        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
            worker_id: build_wid,
            title: "1. Build".to_string(),
            provider: builder.provider.clone(),
            model: builder.model.clone(),
            read_only: permission_mode == PermissionMode::Ask,
            state: if build_out.error_message.is_none() {
                WorkerState::Done
            } else {
                WorkerState::Failed
            },
            detail: Some(format!("{}ms", build_out.duration_ms)),
        }));

        if let Some(err) = build_out.error_message {
            let _ = tx.send(ExecEvent::Error(format!("Builder failed: {err}")));
            return Ok(());
        }

        // Stage 2: Cross-provider review of the answer + live git diff
        let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
            worker_id: rev_wid.clone(),
            title: "2. Cross-Review".to_string(),
            provider: reviewer.provider.clone(),
            model: reviewer.model.clone(),
            read_only: true,
            state: WorkerState::Running,
            detail: None,
        }));

        let git_after = capture_git_snapshot(&workspace).await;
        let diff_excerpt: String = git_after
            .diff_lines
            .iter()
            .take(160)
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        let review_prompt = format!(
            "You are performing an independent cross-provider code & answer review.\n\
             Original user request:\n{user_prompt}\n\n\
             Builder ({}) response:\n{}\n\n\
             Current workspace git diff (truncated):\n{}\n\n\
             Provide a concise review: call out any bugs, missed edge cases, security/correctness risks, or confirm if it looks solid.",
            builder.display_id(),
            build_out.final_text.chars().take(3000).collect::<String>(),
            if diff_excerpt.is_empty() {
                "(no file changes)".to_string()
            } else {
                diff_excerpt
            }
        );

        let mut review_section = String::new();
        if let Some(rev_adapter) = self.registry.get(&reviewer.provider) {
            let (stx2, mut srx2) = mpsc::unbounded_channel();
            let fwd2 = tx.clone();
            let fwd_handle2 = tokio::spawn(async move {
                while let Some(ev) = srx2.recv().await {
                    let _ = fwd2.send(ExecEvent::Stream(ev));
                }
            });
            let rev_out = rev_adapter
                .run_turn(
                    &rev_wid,
                    self.make_request(
                        review_prompt,
                        reviewer.model.clone(),
                        EffortLevel::Medium,
                        PermissionMode::Ask,
                        workspace.clone(),
                        None,
                    ),
                    stx2,
                )
                .await
                .unwrap_or_else(|e| TurnOutcome {
                    error_message: Some(e.to_string()),
                    ..Default::default()
                });
            let _ = fwd_handle2.await;
            total_usage.add_assign(&rev_out.usage);
            total_ms += rev_out.duration_ms;
            let _ = self.storage.record_usage(
                &reviewer.provider,
                &reviewer.model,
                Some(session_id),
                &rev_out.usage,
            );
            let _ = tx.send(ExecEvent::Worker(WorkerUpdate {
                worker_id: rev_wid,
                title: "2. Cross-Review".to_string(),
                provider: reviewer.provider.clone(),
                model: reviewer.model.clone(),
                read_only: true,
                state: if rev_out.error_message.is_none() {
                    WorkerState::Done
                } else {
                    WorkerState::Failed
                },
                detail: Some(format!("{}ms", rev_out.duration_ms)),
            }));
            review_section = format!(
                "\n\n### Cross-Review ({})\n{}",
                reviewer.display_id(),
                rev_out
                    .error_message
                    .unwrap_or_else(|| rev_out.final_text.trim().to_string())
            );
        }

        let final_text = format!(
            "### Build ({})\n{}{}",
            builder.display_id(),
            build_out.final_text.trim(),
            review_section
        );
        let _ = self.storage.append_turn(
            session_id,
            "assistant",
            &final_text,
            Some("pipeline"),
            Some(&format!("{} -> {}", builder.provider, reviewer.provider)),
            None,
            &total_usage,
            total_ms,
        );
        let _ = tx.send(ExecEvent::Finished {
            final_text,
            provider: "pipeline".to_string(),
            model: format!("{} -> {}", builder.provider, reviewer.provider),
            usage: total_usage,
            duration_ms: total_ms,
        });
        Ok(())
    }
}

fn looks_incapable_or_empty(out: &TurnOutcome) -> Option<&'static str> {
    let trimmed = out.final_text.trim();
    if trimmed.is_empty() {
        return Some("empty response");
    }
    let lower = trimmed.to_ascii_lowercase();
    let incapability_phrases = [
        "i don't have access to your files",
        "i do not have access to your files",
        "i don't have access to local files",
        "i cannot access local files",
        "i cannot access your files",
        "i cannot edit files",
        "i am unable to access your workspace",
        "tool calling is not supported",
        "does not support tool",
        "as an ai language model, i cannot",
    ];
    if incapability_phrases.iter().any(|p| lower.contains(p)) {
        return Some("model reported it lacks file/tool capability");
    }
    None
}

fn build_upstream_context(st: &Subtask, completed: &HashMap<String, String>) -> String {
    if st.depends_on.is_empty() {
        return String::new();
    }
    let mut out = String::from("[Outputs from prerequisite subtasks]\n");
    for dep in &st.depends_on {
        if let Some(text) = completed.get(dep) {
            let snippet: String = text.chars().take(1200).collect();
            out.push_str(&format!("\n--- {dep} ---\n{snippet}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{LiveQuotaProbe, ProviderAdapter};
    use async_trait::async_trait;
    use chrono::Utc;

    struct MockAdapter {
        name: &'static str,
        rate_limit: bool,
        reply: String,
    }

    #[async_trait]
    impl ProviderAdapter for MockAdapter {
        fn name(&self) -> &'static str {
            self.name
        }
        fn binary(&self) -> &str {
            self.name
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn run_turn(
            &self,
            worker_id: &str,
            _req: ProviderRequest,
            tx: mpsc::UnboundedSender<StreamEvent>,
        ) -> Result<TurnOutcome> {
            if self.rate_limit {
                return Ok(TurnOutcome {
                    rate_limited: true,
                    error_message: Some("429 quota exceeded".into()),
                    ..Default::default()
                });
            }
            let _ = tx.send(StreamEvent::TextDelta {
                worker_id: worker_id.to_string(),
                delta: self.reply.clone(),
            });
            Ok(TurnOutcome {
                native_session_id: Some(format!("{}-sid-1", self.name)),
                final_text: self.reply.clone(),
                usage: UsageStats {
                    input_tokens: 100,
                    output_tokens: 20,
                    thinking_tokens: 0,
                    cache_read_tokens: 0,
                    cost_usd: 0.001,
                },
                duration_ms: 15,
                ..Default::default()
            })
        }
        async fn run_router_json(&self, _: &str, _: &str, _: &str) -> Result<String> {
            Ok("{}".into())
        }
        async fn probe_quota(&self) -> Result<Option<LiveQuotaProbe>> {
            Ok(None)
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn single_turn_fails_over_on_rate_limit_and_records_cooldown() {
        let cfg = Config::default();
        let db = Storage::open_in_memory().unwrap();
        let session = db
            .create_session("Failover test", "/tmp", PermissionMode::Code)
            .unwrap();

        let reg = Arc::new(ProviderRegistry::from_adapters(vec![
            Arc::new(MockAdapter {
                name: "agy",
                rate_limit: true,
                reply: String::new(),
            }),
            Arc::new(MockAdapter {
                name: "opencode",
                rate_limit: false,
                reply: "Recovered via opencode free tier".into(),
            }),
        ]));
        let qm = Arc::new(QuotaManager::new(cfg.clone(), db.clone(), reg.clone()));
        let exec = Executor::new(cfg, db.clone(), reg, qm);

        let quotas: Vec<ProviderQuotaStatus> = ["agy", "opencode"]
            .into_iter()
            .map(|p| ProviderQuotaStatus {
                provider: p.into(),
                installed: true,
                enabled: true,
                eligible: true,
                ineligible_reason: None,
                buckets: vec![],
                today_cost_usd: 0.0,
                today_tokens: 0,
                five_hour_tokens: 0,
                weekly_tokens: 0,
                daily_budget_usd: None,
                effective_remaining: Some(0.9),
                cooldown: None,
                note: None,
                refreshed_at: Utc::now(),
            })
            .collect();

        let decision = RouteDecision::Single {
            effort: EffortLevel::Low,
            target: ModelTarget::new("agy", "gemini-4-hydrogen-low", EffortLevel::Low),
            reason: "Low effort".into(),
            routed_by: "test".into(),
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        exec.execute_decision(
            decision,
            &session.id,
            "Say hi",
            PermissionMode::Code,
            PathBuf::from("/tmp"),
            &[],
            &quotas,
            tx,
        )
        .await
        .unwrap();

        let mut saw_failover = false;
        let mut finished_provider = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ExecEvent::Failover { from, to, .. } => {
                    assert!(from.starts_with("agy:"));
                    assert!(to.starts_with("opencode:"));
                    saw_failover = true;
                }
                ExecEvent::Finished { provider, .. } => {
                    finished_provider = Some(provider);
                }
                _ => {}
            }
        }
        assert!(saw_failover);
        assert_eq!(finished_provider.as_deref(), Some("opencode"));
        assert!(db.active_cooldown("agy").unwrap().is_some());
    }

    #[tokio::test]
    async fn single_turn_auto_escalates_when_model_is_incapable() {
        let cfg = Config::default();
        let db = Storage::open_in_memory().unwrap();
        let session = db
            .create_session("Escalation test", "/tmp", PermissionMode::Code)
            .unwrap();

        let reg = Arc::new(ProviderRegistry::from_adapters(vec![
            Arc::new(MockAdapter {
                name: "opencode",
                rate_limit: false,
                reply: "Sorry, I don't have access to your files to do that.".into(),
            }),
            Arc::new(MockAdapter {
                name: "agy",
                rate_limit: false,
                reply: "Checked src/main.rs and fixed the issue!".into(),
            }),
        ]));
        let qm = Arc::new(QuotaManager::new(cfg.clone(), db.clone(), reg.clone()));
        let exec = Executor::new(cfg, db, reg, qm);

        let quotas: Vec<ProviderQuotaStatus> = ["opencode", "agy"]
            .into_iter()
            .map(|p| ProviderQuotaStatus {
                provider: p.into(),
                installed: true,
                enabled: true,
                eligible: true,
                ineligible_reason: None,
                buckets: vec![],
                today_cost_usd: 0.0,
                today_tokens: 0,
                five_hour_tokens: 0,
                weekly_tokens: 0,
                daily_budget_usd: None,
                effective_remaining: Some(0.9),
                cooldown: None,
                note: None,
                refreshed_at: Utc::now(),
            })
            .collect();

        let decision = RouteDecision::Single {
            effort: EffortLevel::Low,
            target: ModelTarget::new("opencode", "opencode/muse-ember-1.1-free", EffortLevel::Low),
            reason: "Low effort".into(),
            routed_by: "test".into(),
        };

        let (tx, mut rx) = mpsc::unbounded_channel();
        exec.execute_decision(
            decision,
            &session.id,
            "Inspect main.rs",
            PermissionMode::Code,
            PathBuf::from("/tmp"),
            &[],
            &quotas,
            tx,
        )
        .await
        .unwrap();

        let mut saw_escalation = false;
        let mut finished_provider = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ExecEvent::Failover { reason, .. } if reason.contains("auto-escalated") => {
                    saw_escalation = true;
                }
                ExecEvent::Finished { provider, .. } => {
                    finished_provider = Some(provider);
                }
                _ => {}
            }
        }
        assert!(saw_escalation);
        assert_eq!(finished_provider.as_deref(), Some("agy"));
    }
}
