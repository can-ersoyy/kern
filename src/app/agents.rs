//! Parallel agents: starting, following up, stopping, merging and discarding them.

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::agents::{pick_least_busy, AgentEntry, AgentState, AgentTask};
use crate::app::controller::BgMsg;
use crate::app::state::AppState;
use crate::config::{EffortLevel, ModelTarget, PermissionMode};
use crate::git::{
    merge_worktree, remove_worktree, worktree_cwd, worktree_diff, DiffFile, MergeOutcome,
};
use crate::providers::control::Delivery;
use crate::providers::{ProviderRegistry, ProviderRequest, StreamEvent, TurnOutcome};
use crate::quota::QuotaManager;
use crate::storage::Storage;

pub enum AgentMsg {
    Prepared {
        base: String,
    },
    Stream(StreamEvent),
    Done {
        result: Result<Box<TurnOutcome>, String>,
        diff: Vec<DiffFile>,
    },
    Diff(Vec<DiffFile>),
    Merged(Result<MergeOutcome, String>),
}

/// Everything an agent turn needs from the outside world.
pub struct Services<'a> {
    pub storage: &'a Storage,
    pub registry: &'a Arc<ProviderRegistry>,
    pub quota: &'a Arc<QuotaManager>,
    pub bg_tx: &'a mpsc::UnboundedSender<BgMsg>,
}

fn save(app: &mut AppState, id: &str) {
    let Some(root) = app.agent_root.as_deref() else {
        return;
    };
    if let Some(Err(e)) = app.agent(id).map(|a| a.save(root)) {
        app.status_message = format!("Could not save agent state: {e}");
    }
}

pub fn refresh_diff(app: &AppState, id: &str, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let (Some(root), Some(task)) = (app.agent_root.as_deref(), app.agent(id)) else {
        return;
    };
    if task.base.is_empty() || task.state == AgentState::Merged {
        return;
    }
    let (tree, base, id) = (task.worktree(root), task.base.clone(), id.to_string());
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        if let Ok(diff) = worktree_diff(&tree, &base).await {
            let _ = tx.send(BgMsg::Agent {
                id,
                msg: AgentMsg::Diff(diff),
            });
        }
    });
}

/// The model a new agent gets when the user names none: a medium-tier one from the provider
/// that is running the fewest turns right now.
fn auto_target(app: &AppState, registry: &ProviderRegistry) -> Option<ModelTarget> {
    let cfg = app.config.scoped(&app.discovered_models).ok()?;
    let candidates: Vec<ModelTarget> = cfg
        .tiers
        .medium
        .iter()
        .filter(|t| {
            registry.get(&t.provider).is_some_and(|a| a.is_available())
                && !app
                    .quotas
                    .iter()
                    .any(|q| q.provider == t.provider && !q.eligible)
        })
        .cloned()
        .collect();
    let mut busy: Vec<String> = app
        .agents
        .iter()
        .filter(|a| a.state == AgentState::Running)
        .map(|a| a.provider.clone())
        .collect();
    if app.busy {
        busy.extend(app.live_streams.iter().map(|s| s.provider.clone()));
    }
    pick_least_busy(&candidates, |t| &t.provider, &busy).cloned()
}

/// Splits `[provider[:model]] prompt`.
fn parse_task(
    app: &AppState,
    registry: &ProviderRegistry,
    args: &str,
) -> (Option<ModelTarget>, String) {
    let args = args.trim();
    let (first, tail) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let provider = first.split(':').next().unwrap_or_default();
    if registry.get(provider).is_some() {
        let effort = app.forced_effort.unwrap_or(EffortLevel::Medium);
        let target = app.config.parse_target_spec(first, effort);
        (Some(target), tail.trim().to_string())
    } else {
        (None, args.to_string())
    }
}

/// Starts `[provider[:model]] prompt` on its own agent, alongside whatever else is running.
pub fn start(app: &mut AppState, args: &str, sv: &Services) {
    let (target, prompt) = parse_task(app, sv.registry, args);
    let fail = |app: &mut AppState, why: String| {
        app.status_message = why;
        // Give the text back so it is not lost.
        if app.input.is_empty() && !args.trim().is_empty() {
            app.input.insert(args.trim());
        }
    };
    if prompt.is_empty() {
        return fail(
            app,
            "Type a task, then Ctrl+P (or /task [cli] <task>)".into(),
        );
    }
    let Some(target) = target.or_else(|| auto_target(app, sv.registry)) else {
        return fail(app, "No provider is available for a new agent".into());
    };
    if !sv
        .registry
        .get(&target.provider)
        .is_some_and(|a| a.is_available())
    {
        return fail(app, format!("{} is not installed", target.provider));
    }
    if !app.config.allows(&target.provider, &target.model) {
        return fail(
            app,
            format!("{} is outside the active model tier", target.display_id()),
        );
    }
    if app.agent_root.is_none() {
        return fail(app, "No data directory for agent worktrees".into());
    }
    let task = AgentTask {
        id: uuid::Uuid::new_v4().to_string()[..8].to_string(),
        title: prompt
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(48)
            .collect(),
        provider: target.provider,
        model: target.model,
        effort: app.forced_effort.unwrap_or(target.effort),
        workspace: app.workspace.clone(),
        base: String::new(),
        state: AgentState::Ready,
        entries: Vec::new(),
        native_session_id: None,
        tokens: 0,
        cost_usd: 0.0,
    };
    let id = task.id.clone();
    app.agents.push(task);
    app.view(Some(id.clone()));
    run_turn(app, &id, prompt, sv);
}

/// Sends `prompt` to an existing agent, resuming its session in the same worktree. While the
/// agent works, the prompt goes to it as a btw message instead.
pub fn follow_up(app: &mut AppState, id: &str, prompt: String, sv: &Services) {
    let why = match app.agent(id).map(|a| a.state) {
        None => return,
        Some(AgentState::Running) => return btw(app, id, prompt),
        Some(AgentState::Merged) => "This agent was merged. Ctrl+P starts a new one",
        Some(_) if app.merging.as_deref() == Some(id) => "Wait for the merge to finish",
        Some(_) => return run_turn(app, id, prompt, sv),
    };
    app.status_message = why.to_string();
    app.input.insert(&prompt);
}

fn run_turn(app: &mut AppState, id: &str, prompt: String, sv: &Services) {
    let Some(root) = app.agent_root.clone() else {
        return;
    };
    let Some(task) = app.agents.iter_mut().find(|a| a.id == id) else {
        return;
    };
    let Some(adapter) = sv.registry.get(&task.provider) else {
        task.state = AgentState::Failed;
        let why = format!("Unknown provider {}", task.provider);
        task.entries.push(AgentEntry::Error(why));
        return;
    };
    task.entries.push(AgentEntry::User(prompt.clone()));
    task.state = AgentState::Running;
    let mut job = task.clone();
    app.auto_scroll_chat = true;
    app.status_message = match app.permission_mode {
        PermissionMode::Ask => format!("{} started in PLAN mode (read-only)", job.provider),
        _ => format!("{} started in its own worktree", job.provider),
    };

    let tx = sv.bg_tx.clone();
    let storage = sv.storage.clone();
    let quota = sv.quota.clone();
    let mode = app.permission_mode;
    let allowed_tools = app.config.allowed_tools.clone();
    let sandbox = app.config.sandbox;
    let session = app.active_session_id.clone();
    let send_id = id.to_string();
    let control = app.control.clone();

    let handle = tokio::spawn(async move {
        let send = |msg: AgentMsg| {
            let _ = tx.send(BgMsg::Agent {
                id: send_id.clone(),
                msg,
            });
        };
        if job.base.is_empty() {
            if let Err(e) = job.prepare(&root).await {
                send(AgentMsg::Done {
                    result: Err(format!("{e:#}")),
                    diff: Vec::new(),
                });
                return;
            }
            send(AgentMsg::Prepared {
                base: job.base.clone(),
            });
        }
        let tree = job.worktree(&root);

        let (stx, mut srx) = mpsc::unbounded_channel();
        let stream_tx = tx.clone();
        let stream_id = send_id.clone();
        let streams = tokio::spawn(async move {
            while let Some(ev) = srx.recv().await {
                let _ = stream_tx.send(BgMsg::Agent {
                    id: stream_id.clone(),
                    msg: AgentMsg::Stream(ev),
                });
            }
        });
        let (ptx, mut prx) = mpsc::unbounded_channel();
        let perm_tx = tx.clone();
        let perm_id = send_id.clone();
        let perms = tokio::spawn(async move {
            while let Some(request) = prx.recv().await {
                let _ = perm_tx.send(BgMsg::PermissionRequest {
                    owner: Some(perm_id.clone()),
                    run_id: 0,
                    request,
                });
            }
        });

        let req = ProviderRequest {
            prompt,
            model: job.model.clone(),
            effort: job.effort,
            permission_mode: mode,
            workspace: worktree_cwd(&job.workspace, &tree).await,
            native_session_id: job.native_session_id.clone(),
            allowed_tools,
            sandbox,
            permission_tx: Some(ptx),
            control: Some(control),
        };
        let result = adapter.run_turn(&job.id, req, stx).await;
        let _ = streams.await;
        let _ = perms.await;

        let result = match result {
            Ok(out) => {
                let _ = storage.record_usage(&job.provider, &job.model, Some(&session), &out.usage);
                if out.rate_limited {
                    quota.record_rate_limit(
                        &job.provider,
                        out.error_message.as_deref().unwrap_or("rate limited"),
                        out.rate_limit_retry_after_secs,
                    );
                }
                Ok(Box::new(out))
            }
            Err(e) => Err(format!("{e:#}")),
        };
        let diff = worktree_diff(&tree, &job.base).await.unwrap_or_default();
        send(AgentMsg::Done { result, diff });
    });
    app.agent_aborts
        .insert(id.to_string(), handle.abort_handle());
    save(app, id);
}

/// Hands a btw message to a running agent: straight into its turn when its CLI can read one,
/// otherwise as a follow-up that starts as soon as the turn ends.
pub fn btw(app: &mut AppState, id: &str, text: String) {
    let text = text.trim().to_string();
    if text.is_empty() {
        return;
    }
    let delivery = app.control.steer(id, &text);
    let Some(task) = app.agents.iter_mut().find(|a| a.id == id) else {
        return;
    };
    if task.state != AgentState::Running {
        app.status_message = "This agent is not working; type to send a follow-up".to_string();
        return;
    }
    match delivery {
        Delivery::Live => {
            task.entries.push(AgentEntry::User(format!("btw: {text}")));
            app.status_message = format!("Sent to {} while it works", task.provider);
        }
        Delivery::NotSteerable | Delivery::NotRunning => {
            task.entries.push(AgentEntry::Note(format!(
                "Queued for when this turn ends ({} cannot read messages mid-turn): {text}",
                task.provider
            )));
            app.status_message = "Queued; it runs as soon as this turn ends".to_string();
            app.agent_followups
                .entry(id.to_string())
                .or_default()
                .push(text);
        }
    }
    save(app, id);
}

/// Runs the btw messages an agent could not read mid-turn, now that its turn is over.
pub fn flush_followups(app: &mut AppState, id: &str, sv: &Services) {
    if app.agent(id).map(|a| a.state) != Some(AgentState::Ready) {
        return;
    }
    let Some(pending) = app.agent_followups.remove(id).filter(|p| !p.is_empty()) else {
        return;
    };
    run_turn(app, id, pending.join("\n\n"), sv);
}

/// Stops an agent. The first request lets its CLI end the turn cleanly, keeping its session;
/// a second one, or a turn that cannot be stopped that way, ends it at once.
pub fn stop(app: &mut AppState, id: &str, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let running = app
        .agent(id)
        .is_some_and(|a| a.state == AgentState::Running);
    if running && !app.stopping.contains(id) && app.control.interrupt(id) {
        app.stopping.insert(id.to_string());
        app.status_message = "Stopping the agent... (stop again to end it at once)".to_string();
        return;
    }
    force_stop(app, id, bg_tx);
}

fn force_stop(app: &mut AppState, id: &str, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    app.stopping.remove(id);
    drop_followups(app, id);
    if let Some(abort) = app.agent_aborts.remove(id) {
        abort.abort();
    }
    app.deny_permissions(Some(id));
    let partial = app.agent_live.remove(id).unwrap_or_default();
    let Some(a) = app.agents.iter_mut().find(|a| a.id == id) else {
        return;
    };
    if a.state != AgentState::Running {
        return;
    }
    a.state = AgentState::Stopped;
    if !partial.trim().is_empty() {
        a.entries.push(AgentEntry::Reply(partial));
    }
    a.entries.push(AgentEntry::Note("Stopped".to_string()));
    app.status_message = "Agent stopped; its changes are kept".to_string();
    save(app, id);
    refresh_diff(app, id, bg_tx);
}

pub fn merge(app: &mut AppState, id: &str, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let (Some(root), Some(task)) = (app.agent_root.as_deref(), app.agent(id)) else {
        return;
    };
    let why = if task.state == AgentState::Running {
        Some("Wait for the agent to finish (or Esc to stop it)")
    } else if task.state == AgentState::Merged {
        Some("Already merged")
    } else if task.base.is_empty() {
        Some("This agent never got a worktree; nothing to merge")
    } else if app.busy {
        Some("Wait for the main chat to finish before merging")
    } else if app.merging.is_some() {
        Some("Another merge is in progress")
    } else {
        None
    };
    if let Some(why) = why {
        app.status_message = why.to_string();
        return;
    }
    let (workspace, base, tree) = (
        task.workspace.clone(),
        task.base.clone(),
        task.worktree(root),
    );
    let id = id.to_string();
    app.merging = Some(id.clone());
    app.status_message = "Merging...".to_string();
    let tx = bg_tx.clone();
    tokio::spawn(async move {
        let result = merge_worktree(&workspace, &base, &tree)
            .await
            .map_err(|e| format!("{e:#}"));
        if matches!(result, Ok(MergeOutcome::Applied | MergeOutcome::NoChanges)) {
            remove_worktree(&workspace, &tree).await;
        }
        let _ = tx.send(BgMsg::Agent {
            id,
            msg: AgentMsg::Merged(result),
        });
    });
}

/// Deletes an agent. Unmerged changes need the command (or click) a second time.
pub fn discard(app: &mut AppState, id: &str, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    if app.merging.as_deref() == Some(id) {
        return;
    }
    let Some(state) = app.agent(id).map(|a| a.state) else {
        return;
    };
    let unmerged = state == AgentState::Running
        || (state != AgentState::Merged && app.agent_diffs.get(id).is_none_or(|d| !d.is_empty()));
    if unmerged && app.discard_armed.as_deref() != Some(id) {
        app.discard_armed = Some(id.to_string());
        app.status_message =
            "This deletes the agent's unmerged work. Discard again to confirm".to_string();
        return;
    }
    force_stop(app, id, bg_tx);
    app.agent_followups.remove(id);
    let Some(index) = app.agents.iter().position(|a| a.id == id) else {
        return;
    };
    let task = app.agents.remove(index);
    app.agent_diffs.remove(id);
    app.discard_armed = None;
    if app.selected_agent.as_deref() == Some(id) {
        app.view(None);
    }
    if let Some(root) = app.agent_root.clone() {
        tokio::spawn(async move { task.discard(&root).await });
    }
    app.status_message = "Agent discarded".to_string();
}

/// Applies a message from an agent task. Returns true if the workspace may have changed.
pub fn handle_msg(app: &mut AppState, id: String, msg: AgentMsg) -> bool {
    if matches!(msg, AgentMsg::Merged(_)) {
        app.merging = None;
    }
    // Messages from a stopped or discarded turn are stale.
    let live = app.agent_aborts.contains_key(&id);
    let Some(task) = app.agents.iter_mut().find(|a| a.id == id) else {
        return false;
    };
    match msg {
        AgentMsg::Prepared { base } => {
            task.base = base;
            save(app, &id);
        }
        AgentMsg::Stream(ev) if live => match ev {
            StreamEvent::TextDelta { delta, .. } => {
                app.agent_live.entry(id).or_default().push_str(&delta);
            }
            StreamEvent::ToolActivity {
                name, mut summary, ..
            } => {
                // Paths inside the agent's own tree read better relative to it.
                if let Some(root) = app.agent_root.as_deref() {
                    let tree = format!("{}/", task.worktree(root).display());
                    summary = summary.replace(&tree, "");
                }
                task.entries.push(AgentEntry::Tool { name, summary });
            }
            StreamEvent::RateLimited { message, .. } => {
                task.entries
                    .push(AgentEntry::Note(format!("Rate limit: {message}")));
            }
            StreamEvent::SteerUnsent { text, .. } => {
                task.entries.push(AgentEntry::Note(format!(
                    "Arrived as the turn ended; it runs next: {text}"
                )));
                app.agent_followups.entry(id).or_default().push(text);
            }
            _ => {}
        },
        AgentMsg::Stream(_) => {}
        AgentMsg::Done { result, diff } => {
            if !live {
                return false;
            }
            app.agent_aborts.remove(&id);
            app.stopping.remove(&id);
            let streamed = app.agent_live.remove(&id).unwrap_or_default();
            match result {
                Ok(out) if out.interrupted => {
                    task.tokens += out.usage.total_tokens();
                    task.cost_usd += out.usage.cost_usd;
                    if out.native_session_id.is_some() {
                        task.native_session_id = out.native_session_id.clone();
                    }
                    let text = if out.final_text.trim().is_empty() {
                        streamed
                    } else {
                        out.final_text.clone()
                    };
                    if !text.trim().is_empty() {
                        task.entries.push(AgentEntry::Reply(text));
                    }
                    task.entries
                        .push(AgentEntry::Note("Stopped; its session is kept".to_string()));
                    task.state = AgentState::Stopped;
                }
                Ok(out) => {
                    task.tokens += out.usage.total_tokens();
                    task.cost_usd += out.usage.cost_usd;
                    if out.native_session_id.is_some() {
                        task.native_session_id = out.native_session_id.clone();
                    }
                    let text = if out.final_text.trim().is_empty() {
                        streamed
                    } else {
                        out.final_text.clone()
                    };
                    if !text.trim().is_empty() {
                        task.entries.push(AgentEntry::Reply(text));
                    }
                    match out.error_message {
                        Some(e) => {
                            task.entries.push(AgentEntry::Error(e));
                            task.state = AgentState::Failed;
                        }
                        None => task.state = AgentState::Ready,
                    }
                }
                Err(e) => {
                    task.entries.push(AgentEntry::Error(e));
                    task.state = AgentState::Failed;
                }
            }
            app.status_message = format!(
                "Agent {}: {} ({} file{} changed)",
                task.title,
                task.state.label(),
                diff.len(),
                if diff.len() == 1 { "" } else { "s" }
            );
            app.agent_diffs.insert(id.clone(), diff);
            if task.state != AgentState::Ready {
                drop_followups(app, &id);
            }
            save(app, &id);
            return true;
        }
        AgentMsg::Diff(diff) => {
            app.agent_diffs.insert(id, diff);
        }
        AgentMsg::Merged(result) => {
            match result {
                Ok(outcome @ (MergeOutcome::Applied | MergeOutcome::NoChanges)) => {
                    let what = if outcome == MergeOutcome::Applied {
                        "Merged into the workspace (unstaged)"
                    } else {
                        "Nothing to merge"
                    };
                    task.state = AgentState::Merged;
                    task.entries.push(AgentEntry::Note(what.to_string()));
                    app.status_message = what.to_string();
                    app.agent_diffs.remove(&id);
                }
                Ok(MergeOutcome::Conflicts(files)) => {
                    task.entries.push(AgentEntry::Error(format!(
                        "Merge conflict in {}. Your files were not touched. Ask this agent to \
                         adapt its change, edit those files yourself, or /discard it.",
                        files.join(", ")
                    )));
                    app.status_message = "Merge conflict: nothing was changed".to_string();
                }
                Err(e) => {
                    task.entries
                        .push(AgentEntry::Error(format!("Merge failed: {e}")));
                    app.status_message = "Merge failed".to_string();
                }
            }
            app.diff_selected_file = None;
            save(app, &id);
            return true;
        }
    }
    false
}

/// Notes the btw messages that will not run because the agent's turn did not finish.
fn drop_followups(app: &mut AppState, id: &str) {
    let Some(pending) = app.agent_followups.remove(id).filter(|p| !p.is_empty()) else {
        return;
    };
    if let Some(task) = app.agents.iter_mut().find(|a| a.id == id) {
        for text in pending {
            task.entries.push(AgentEntry::Note(format!(
                "Not sent, the turn did not finish: {text}"
            )));
        }
    }
}
