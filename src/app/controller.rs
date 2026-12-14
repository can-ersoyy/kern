//! What the app does, independent of how it is drawn. Both the terminal UI and the desktop
//! window drive these functions and render the resulting `AppState`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;

use crate::agents::AgentState;
use crate::app::agents::{self, AgentMsg, Services};
use crate::app::plan_options::extract_plan_question;
use crate::app::state::{
    is_expensive_model, AppState, ChatEntry, ChatEntryKind, ConfigEditorState, ConsentKind,
    FocusPane, ModePickerState, PendingPermission, PendingPlan, PendingQuestion, QuestionSource,
    SetupWizardState,
};
use crate::app::steer;
use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode, RoutingMode};
use crate::git::{capture_git_snapshot, list_workspace_files, GitSnapshot};
use crate::orchestrator::executor::{ExecEvent, Executor};
use crate::orchestrator::router::{RouteDecision, Router};
use crate::providers::{
    discover_models, InteractionRequest, PermissionDecision, ProviderRegistry, QuestionRequest,
    StreamEvent, ToolPermissionRequest, TurnOutcome,
};
use crate::quota::{ProviderQuotaStatus, QuotaManager};
use crate::setup::inspect_providers;
use crate::storage::{Storage, UsageStats};

pub(crate) enum BgMsg {
    Quotas(Vec<ProviderQuotaStatus>),
    Git(GitSnapshot),
    WorkspaceFiles(Vec<String>),
    DiscoveredModels(Vec<ModelTarget>),
    PlanReady {
        run_id: u64,
        user_prompt: String,
        decision: RouteDecision,
    },
    Exec {
        run_id: u64,
        event: ExecEvent,
    },
    Agent {
        id: String,
        msg: AgentMsg,
    },
    /// A tool approval or a question from a running turn, for the main chat or an agent.
    Interaction {
        owner: Option<String>,
        run_id: u64,
        request: InteractionRequest,
    },
    Compacted {
        run_id: u64,
        summary: String,
        turn_count: usize,
        via: String,
    },
    Status(String),
    /// Live partial transcript while hands-free mode is listening.
    VoiceLiveTranscript {
        session_id: u64,
        text: String,
    },
    /// Hands-free mode finished a clip: the transcript, or why it failed.
    VoiceTranscript {
        session_id: u64,
        result: Result<String, String>,
    },
    /// Progress line from the hands-free setup installer/downloader.
    VoiceSetupProgress(String),
    /// Hands-free setup finished installing whisper-cli and/or a model.
    VoiceSetupDone(Result<crate::app::voice_setup::VoiceInstallOutcome, String>),
    /// The answer to `/help <question>`, or why there is none.
    HelpAnswered {
        run_id: u64,
        answer: Result<(ModelTarget, Box<TurnOutcome>), String>,
    },
}

/// Picks the session to open and builds the state either interface starts from.
pub(crate) fn load_state(
    workspace: &Path,
    config: &Config,
    first_run: bool,
    resume_query: Option<String>,
    storage: &Storage,
) -> Result<AppState> {
    let mut sessions = storage.list_sessions(50)?;
    let ws_str = workspace.to_string_lossy().to_string();

    let active_session = if let Some(ref q) = resume_query {
        if let Some(found) = storage.find_session(q)? {
            found
        } else {
            let s = storage.create_session("Main session", &ws_str, config.default_mode)?;
            sessions.insert(0, s.clone());
            s
        }
    } else if let Some(ws_sess) = storage.latest_session_for_workspace(&ws_str)? {
        ws_sess
    } else if let Some(first) = sessions.first() {
        first.clone()
    } else {
        let s = storage.create_session("Main session", &ws_str, config.default_mode)?;
        sessions.push(s.clone());
        s
    };

    let turns = storage.list_turns(&active_session.id)?;
    let session_cost = storage.session_cost(&active_session.id).unwrap_or(0.0);
    let setup_infos = inspect_providers(config);

    let mut app = AppState::new(
        workspace.to_path_buf(),
        config.clone(),
        sessions,
        active_session,
        turns,
        session_cost,
        setup_infos,
        first_run,
    );
    app.agent_root = crate::agents::root_dir().ok();
    if let Some(root) = app.agent_root.as_deref() {
        app.agents = crate::agents::load(root, workspace);
    }
    Ok(app)
}

pub(crate) fn spawn_model_discovery(
    registry: Arc<ProviderRegistry>,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
) {
    tokio::spawn(async move {
        let all = discover_models(&registry).await;
        let _ = bg_tx.send(BgMsg::DiscoveredModels(all));
    });
}

fn spawn_quota_snapshot(quota: Arc<QuotaManager>, bg_tx: mpsc::UnboundedSender<BgMsg>) {
    tokio::spawn(async move {
        let snap = quota.snapshot().await;
        let _ = bg_tx.send(BgMsg::Quotas(snap));
    });
}

/// How old the limits may get: sooner while work is spending them.
pub(crate) fn quota_max_age(app: &AppState) -> Duration {
    if app.busy || app.agents_running() {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(120)
    }
}

/// Asks for fresh limits if the last request is older than `max_age`.
pub(crate) fn refresh_quotas_if_older(
    app: &mut AppState,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
    max_age: Duration,
) {
    if app
        .quotas_requested_at
        .is_some_and(|t| t.elapsed() < max_age)
    {
        return;
    }
    app.quotas_requested_at = Some(Instant::now());
    spawn_quota_snapshot(quota.clone(), bg_tx.clone());
}

/// Limits a CLI reported mid-turn: shown at once, and kept for the next snapshot.
fn apply_reported_limits(
    app: &mut AppState,
    provider: &str,
    buckets: Vec<crate::providers::QuotaBucket>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    quota.record_observed(provider, &buckets);
    if let Some(q) = app.quotas.iter_mut().find(|q| q.provider == provider) {
        for b in buckets {
            crate::quota::merge_bucket(&mut q.buckets, b);
        }
        q.buckets.sort_by_key(|b| !b.window.starts_with("5h"));
    }
    // Routing goes by the combined figure, which the snapshot works out.
    refresh_quotas_if_older(app, quota, bg_tx, Duration::from_secs(20));
}

pub(crate) fn spawn_refresh(
    quota: Arc<QuotaManager>,
    workspace: PathBuf,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
) {
    spawn_quota_snapshot(quota, bg_tx.clone());
    let ws_files = workspace.clone();
    let tx_files = bg_tx.clone();
    tokio::spawn(async move {
        let git = capture_git_snapshot(&workspace).await;
        let _ = bg_tx.send(BgMsg::Git(git));
    });
    tokio::spawn(async move {
        let files = list_workspace_files(&ws_files, 2000).await;
        let _ = tx_files.send(BgMsg::WorkspaceFiles(files));
    });
}

pub(crate) fn apply_reloaded_config(
    app: &mut AppState,
    new_cfg: Config,
    storage: &Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    app.permission_mode = new_cfg.default_mode;
    let _ = storage.update_session_mode(&app.active_session_id, app.permission_mode);
    app.config = new_cfg.clone();
    *registry = Arc::new(ProviderRegistry::from_config(&new_cfg));
    *quota = Arc::new(QuotaManager::new(
        new_cfg.clone(),
        storage.clone(),
        registry.clone(),
    ));
    app.setup_infos = inspect_providers(&new_cfg);
    app.manual_override = None;
    spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
    spawn_model_discovery(registry.clone(), bg_tx.clone());

    let msg = format!(
        "Config saved & reloaded (mode: {}, perms: {}, tier: {})",
        app.config.routing_mode,
        app.permission_mode.short_label(),
        app.config.tier.as_deref().unwrap_or("off")
    );
    app.status_message = msg.clone();
    app.entries.push(ChatEntry {
        kind: ChatEntryKind::System,
        text: msg,
    });
}

pub(crate) fn handle_bg_msg(
    app: &mut AppState,
    msg: BgMsg,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    match msg {
        BgMsg::Quotas(q) => {
            app.quotas = q;
            app.quotas_requested_at = Some(Instant::now());
        }
        BgMsg::Agent {
            msg: AgentMsg::Stream(StreamEvent::Limits { provider, buckets }),
            ..
        } => apply_reported_limits(app, &provider, buckets, quota, bg_tx),
        BgMsg::Agent { id, msg } => {
            if agents::handle_msg(app, id.clone(), msg) {
                spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
                let sv = Services {
                    storage,
                    registry,
                    quota,
                    bg_tx,
                };
                agents::flush_followups(app, &id, &sv);
            }
        }
        BgMsg::Git(g) => {
            app.git = g;
        }
        BgMsg::WorkspaceFiles(files) => {
            app.workspace_files = files;
        }
        BgMsg::DiscoveredModels(models) => {
            app.setup_wizard.refresh_router_candidates(&models);
            app.discovered_models = models;
        }
        BgMsg::Status(msg) => {
            app.status_message = msg;
        }
        BgMsg::VoiceLiveTranscript { session_id, text } => {
            super::voice::apply_live_transcript(app, session_id, &text);
        }
        BgMsg::VoiceTranscript { session_id, result } => {
            super::voice::apply_final_transcript(app, session_id, result);
        }
        BgMsg::VoiceSetupProgress(line) => {
            app.voice_setup.push_progress(line);
        }
        BgMsg::VoiceSetupDone(result) => {
            app.voice_setup.installing = false;
            match result {
                Ok(outcome) => {
                    let mut persist_keys = Vec::new();
                    if let Some(bin) = outcome.whisper_bin {
                        app.config.voice.whisper_bin = bin.to_string_lossy().to_string();
                        persist_keys.push("voice.whisper_bin");
                    }
                    if let Some(model) = outcome.model {
                        app.config.voice.model = Some(model);
                        persist_keys.push("voice.model");
                    }
                    if !persist_keys.is_empty() {
                        let _ = app.config.persist(&persist_keys);
                    }
                    app.voice_setup.refresh(&app.config.voice);
                    app.voice_setup.error = None;
                    if app.voice_setup.diagnostics.is_ready() {
                        app.status_message =
                            "Hands free ready! Press [s] to start or [Esc] to close".to_string();
                    } else {
                        app.status_message =
                            "Model saved; install a recorder then press [r]".to_string();
                    }
                }
                Err(err) => {
                    app.voice_setup.refresh(&app.config.voice);
                    app.voice_setup.error = Some(err);
                }
            }
        }
        BgMsg::Compacted {
            run_id,
            summary,
            turn_count,
            via,
        } => {
            if run_id != app.current_run_id {
                return;
            }
            app.busy = false;
            app.busy_started_at = None;
            app.active_abort = None;
            app.status_message = format!("Compacted {turn_count} turns ({via})");
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: format!("[compacted {turn_count} turn(s) via {via}]\n{summary}"),
            });
            run_next_queued(app, storage, registry, quota, bg_tx);
        }
        BgMsg::HelpAnswered { run_id, answer } => {
            if run_id != app.current_run_id {
                return;
            }
            app.busy = false;
            app.busy_started_at = None;
            app.active_abort = None;
            match answer {
                Ok((target, out)) => {
                    // Kept with the session, so a follow-up question has it as context.
                    let _ = storage.append_turn(
                        &app.active_session_id,
                        "assistant",
                        &out.final_text,
                        Some(&target.provider),
                        Some(&target.model),
                        Some(EffortLevel::Low),
                        &out.usage,
                        out.duration_ms,
                    );
                    app.session_cost_usd = storage
                        .session_cost(&app.active_session_id)
                        .unwrap_or(app.session_cost_usd + out.usage.cost_usd);
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Assistant {
                            provider: target.provider,
                            model: target.model,
                            usage: Some(out.usage),
                        },
                        text: out.final_text,
                    });
                    app.status_message = "Ready".to_string();
                }
                Err(why) => {
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Error,
                        text: format!("Could not answer: {why}. /help alone lists the shortcuts."),
                    });
                    app.status_message = "Error occurred, see the transcript".to_string();
                }
            }
            run_next_queued(app, storage, registry, quota, bg_tx);
        }
        BgMsg::Interaction {
            owner,
            run_id,
            request,
        } => match request {
            InteractionRequest::Permission(request) => {
                queue_permission(app, owner, run_id, request);
            }
            InteractionRequest::Question(request) => {
                queue_question(app, owner, run_id, request);
            }
        },
        BgMsg::PlanReady {
            run_id,
            user_prompt,
            decision,
        } => {
            if run_id != app.current_run_id {
                return;
            }
            if let Some((consent_kind, consent_reason)) = consent_reason_for(app, &decision) {
                let alternatives = app.available_alternatives();
                app.pending_plan = Some(PendingPlan {
                    user_prompt,
                    decision,
                    consent_kind,
                    consent_reason,
                    alternatives,
                    selected_option: 0,
                });
                app.busy = false;
                app.busy_started_at = None;
                app.status_message =
                    "Consent required — Enter: run | a: always allow | ↑/↓: alt | Esc: cancel"
                        .to_string();
            } else {
                dispatch_execution(app, user_prompt, decision, storage, registry, quota, bg_tx);
            }
        }
        BgMsg::Exec { run_id, event: ev } => {
            if run_id != app.current_run_id {
                return;
            }
            match ev {
                ExecEvent::Routed(decision) => match &decision {
                    RouteDecision::Single {
                        effort,
                        target,
                        reason,
                        routed_by,
                    } => {
                        app.last_routed_label = target.display_id();
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::System,
                            text: format!(
                                "[routed by {routed_by}] {} (effort: {}) — {}",
                                target.display_id(),
                                effort,
                                reason
                            ),
                        });
                    }
                    RouteDecision::Decomposed {
                        reason,
                        subtasks,
                        routed_by,
                    } => {
                        app.last_routed_label = format!("multi ({} tasks)", subtasks.len());
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::System,
                            text: format!(
                                "[decomposed by {routed_by}] {} subtasks — {}",
                                subtasks.len(),
                                reason
                            ),
                        });
                    }
                    RouteDecision::Council {
                        reason, members, ..
                    } => {
                        app.last_routed_label = format!("council ({} CLIs)", members.len());
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::System,
                            text: format!("[council] {reason}"),
                        });
                    }
                    RouteDecision::Pipeline {
                        reason,
                        builder,
                        reviewer,
                    } => {
                        app.last_routed_label =
                            format!("{} -> {}", builder.provider, reviewer.provider);
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::System,
                            text: format!("[pipeline] {reason}"),
                        });
                    }
                },
                ExecEvent::Worker(wu) => {
                    app.upsert_worker(wu);
                }
                ExecEvent::Stream(sev) => match sev {
                    StreamEvent::TextDelta { worker_id, delta } => {
                        app.append_stream_delta(&worker_id, &delta);
                        app.auto_scroll_chat = true;
                    }
                    StreamEvent::ThinkingDelta { worker_id, delta } => {
                        app.append_thinking_delta(&worker_id, delta.len());
                    }
                    StreamEvent::ToolActivity { name, summary, .. } => {
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::Tool { name },
                            text: summary,
                        });
                    }
                    StreamEvent::RateLimited {
                        provider, message, ..
                    } => {
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::System,
                            text: format!("[rate-limit] {provider}: {message}"),
                        });
                    }
                    // The turn ended before it could read the btw; it runs next instead.
                    StreamEvent::SteerUnsent { text, .. } => queue(app, text),
                    StreamEvent::Limits { provider, buckets } => {
                        apply_reported_limits(app, &provider, buckets, quota, bg_tx);
                    }
                    _ => {}
                },
                ExecEvent::Failover { from, to, reason } => {
                    app.last_routed_label = to.clone();
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: format!("[failover] {from} -> {to} ({reason})"),
                    });
                }
                ExecEvent::Finished {
                    final_text,
                    provider,
                    model,
                    usage,
                    duration_ms,
                } => {
                    app.live_streams.clear();
                    app.live_stream_index.clear();
                    app.busy = false;
                    app.busy_started_at = None;
                    app.active_abort = None;
                    let choice = plan_choice(app, run_id, &provider, &model, &final_text);
                    if provider != "multi"
                        && provider != "council"
                        && provider != "pipeline"
                        && !model.is_empty()
                    {
                        app.last_used_target = Some(format!("{provider}:{model}"));
                    }
                    app.session_cost_usd = storage
                        .session_cost(&app.active_session_id)
                        .unwrap_or(app.session_cost_usd + usage.cost_usd);
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Assistant {
                            provider,
                            model,
                            usage: Some(usage),
                        },
                        text: final_text,
                    });
                    app.status_message = format!("Done in {duration_ms}ms");
                    if let Some(choice) = choice {
                        app.status_message =
                            "Pick an option: ↑/↓ or number, Enter sends it, Esc types instead"
                                .to_string();
                        app.questions.push_back(choice);
                    }
                    spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
                    run_next_queued(app, storage, registry, quota, bg_tx);
                }
                ExecEvent::Error(err) => {
                    app.live_streams.clear();
                    app.live_stream_index.clear();
                    app.busy = false;
                    app.busy_started_at = None;
                    app.active_abort = None;
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Error,
                        text: err,
                    });
                    app.status_message = "Error occurred, see the transcript".to_string();
                    spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
                    run_next_queued(app, storage, registry, quota, bg_tx);
                }
            }
        }
    }
}

pub(crate) fn open_selected_session(app: &mut AppState, storage: &Storage) {
    let Some(s) = app.sessions.get(app.active_session_idx).cloned() else {
        return;
    };
    if s.id == app.active_session_id {
        app.view(None);
    } else if app.busy {
        app.status_message = "Stop current run (Esc) before switching sessions".to_string();
    } else {
        let turns = storage.list_turns(&s.id).unwrap_or_default();
        let cost = storage.session_cost(&s.id).unwrap_or(0.0);
        app.load_session_turns(s, turns, cost);
    }
}

pub(crate) fn cycle_permission_mode(app: &mut AppState, storage: &Storage) {
    app.permission_mode = app.permission_mode.next();
    app.config.default_mode = app.permission_mode;
    let _ = storage.update_session_mode(&app.active_session_id, app.permission_mode);
    let _ = app.config.persist(&["default_mode"]);
    app.status_message = format!("Permission mode: {}", app.permission_mode.label());
}

fn queue_permission(
    app: &mut AppState,
    owner: Option<String>,
    run_id: u64,
    request: ToolPermissionRequest,
) {
    let stale = match owner.as_deref() {
        None => run_id != app.current_run_id,
        Some(id) => !app
            .agent(id)
            .is_some_and(|a| a.state == AgentState::Running),
    };
    if stale {
        let _ = request.reply.send(PermissionDecision::Deny);
        return;
    }
    let tool_key = format!("{}:{}", request.provider, request.tool_name);
    if app.allowed_session_tools.contains(&tool_key) {
        let _ = request.reply.send(PermissionDecision::AllowSession);
        return;
    }
    app.status_message = format!(
        "Permission requested for {} ({}): y allow, a session, n deny",
        request.tool_name, request.provider
    );
    app.permissions
        .push_back(PendingPermission { owner, request });
}

fn queue_question(
    app: &mut AppState,
    owner: Option<String>,
    run_id: u64,
    request: QuestionRequest,
) {
    let stale = match owner.as_deref() {
        None => run_id != app.current_run_id,
        Some(id) => !app
            .agent(id)
            .is_some_and(|a| a.state == AgentState::Running),
    };
    if stale {
        let _ = request.reply.send(None);
        return;
    }
    if owner.is_none() {
        app.mid_turn_asked_run = Some(run_id);
    }
    app.status_message = format!(
        "{} asks you to choose: ↑/↓ or number, Enter answers, Esc skips",
        request.provider
    );
    let source = QuestionSource::MidTurn {
        owner,
        reply: request.reply,
    };
    app.questions.push_back(PendingQuestion::new(
        source,
        request.provider,
        request.questions,
    ));
}

/// The picker for a finished plan-mode reply that offers a choice. Nothing is offered when the
/// turn already asked its question mid-turn, when more prompts are queued, or outside plan mode.
fn plan_choice(
    app: &AppState,
    run_id: u64,
    provider: &str,
    model: &str,
    text: &str,
) -> Option<PendingQuestion> {
    if app.permission_mode != PermissionMode::Ask
        || app.mid_turn_asked_run == Some(run_id)
        || !app.queued_prompts.is_empty()
        || !matches!(provider, "agy" | "claude" | "opencode")
        || model.is_empty()
    {
        return None;
    }
    let question = extract_plan_question(text)?;
    // Keep the effort the model was routed at, so the follow-up runs the same way.
    let effort = app
        .discovered_models
        .iter()
        .find(|m| m.provider == provider && m.model == model)
        .map(|m| m.effort)
        .or(app.forced_effort)
        .unwrap_or(EffortLevel::Medium);
    let target = ModelTarget::new(provider, model, effort);
    Some(PendingQuestion::new(
        QuestionSource::PostTurn { target },
        provider.to_string(),
        vec![question],
    ))
}

/// Records the picks for the question on screen. The next question takes its place; after the
/// last one, the answers go back to the waiting turn or become the next prompt.
pub(crate) fn answer_question(app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let Some(pending) = app.questions.front_mut() else {
        return;
    };
    let picked = pending.picked_labels();
    if picked.is_empty() {
        return;
    }
    pending.answers.push(picked);
    pending.step += 1;
    if pending.step < pending.questions.len() {
        pending.reset_step();
        return;
    }
    let Some(done) = app.questions.pop_front() else {
        return;
    };
    match done.source {
        QuestionSource::MidTurn { reply, .. } => {
            let _ = reply.send(Some(done.answers));
            app.status_message = "Answer sent to the agent".to_string();
        }
        QuestionSource::PostTurn { target } => {
            let prompt = done
                .answers
                .first()
                .map(|picked| picked.join(", "))
                .unwrap_or_default();
            let decision = RouteDecision::Single {
                effort: target.effort,
                target,
                reason: "Option picked from the agent's reply".to_string(),
                routed_by: "plan picker".to_string(),
            };
            submit_pinned(app, prompt, decision, bg_tx);
        }
    }
}

/// Esc on the picker: a waiting turn gets no answer, and a finished reply's choice is dropped
/// so the user can type their own reply.
pub(crate) fn dismiss_question(app: &mut AppState) {
    let Some(done) = app.questions.pop_front() else {
        return;
    };
    match done.source {
        QuestionSource::MidTurn { reply, .. } => {
            let _ = reply.send(None);
            app.status_message = "Skipped; the agent carries on without an answer".to_string();
        }
        QuestionSource::PostTurn { .. } => {
            app.status_message = "Type your own reply".to_string();
        }
    }
}

/// Sends a picked option as the next turn, on the model that offered it. The consent check and
/// dispatch run as they do for any prompt.
fn submit_pinned(
    app: &mut AppState,
    prompt: String,
    decision: RouteDecision,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    app.entries.push(ChatEntry {
        kind: ChatEntryKind::User,
        text: prompt.clone(),
    });
    app.current_run_id = app.current_run_id.wrapping_add(1);
    let run_id = app.current_run_id;
    app.busy = true;
    app.busy_started_at = Some(Instant::now());
    app.clear_workers();
    app.status_message = "Sending your choice...".to_string();
    let _ = bg_tx.send(BgMsg::PlanReady {
        run_id,
        user_prompt: prompt,
        decision,
    });
}

pub(crate) fn resolve_permission(app: &mut AppState, decision: PermissionDecision) {
    let Some(PendingPermission { request, .. }) = app.permissions.pop_front() else {
        return;
    };
    if decision == PermissionDecision::AllowSession {
        app.allowed_session_tools
            .insert(format!("{}:{}", request.provider, request.tool_name));
    }
    app.status_message = match decision {
        PermissionDecision::AllowOnce => format!("Allowed {}", request.tool_name),
        PermissionDecision::AllowSession => {
            format!("Allowed {} for this session", request.tool_name)
        }
        PermissionDecision::Deny => format!("Denied {}", request.tool_name),
    };
    let _ = request.reply.send(decision);
}

pub(crate) fn run_next_queued(
    app: &mut AppState,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    // Commands finish at once, so keep going until something occupies the main chat.
    while !app.busy {
        let Some(next) = app.queued_prompts.pop_front() else {
            return;
        };
        run_input(app, next, storage, registry, quota, bg_tx);
    }
}

/// Gives queued messages back to the composer, for when the run they waited on is abandoned.
pub(crate) fn unqueue_into_input(app: &mut AppState) {
    if app.input.is_empty() && !app.queued_prompts.is_empty() {
        let text = app.queued_prompts.drain(..).collect::<Vec<_>>().join("\n");
        app.input.insert(&text);
    }
}

pub(crate) fn cancel_pending_plan(app: &mut AppState) {
    if let Some(plan) = app.pending_plan.take() {
        // Remove the uncommitted trailing user bubble and restore it to the input box so the user can edit/resend.
        if matches!(app.entries.last(), Some(e) if matches!(e.kind, ChatEntryKind::User) && e.text == plan.user_prompt)
        {
            app.entries.pop();
        }
        if app.input.is_empty() {
            app.input.insert(&plan.user_prompt);
        }
        app.status_message = "Plan cancelled, prompt restored".to_string();
        unqueue_into_input(app);
    }
}

pub(crate) fn consent_reason_for(
    app: &AppState,
    decision: &RouteDecision,
) -> Option<(ConsentKind, String)> {
    if app.config.routing_mode == RoutingMode::Single || app.manual_override.is_some() {
        return None;
    }
    match decision {
        RouteDecision::Decomposed { subtasks, .. } => {
            if app.config.router.confirm_multi_cli {
                Some((
                    ConsentKind::MultiCli,
                    format!(
                        "Multi-CLI plan wants to run {} subtasks across providers",
                        subtasks.len()
                    ),
                ))
            } else {
                None
            }
        }
        RouteDecision::Single { effort, target, .. } => {
            // Picking a tier already is consent for its models.
            let expensive = app.config.tier.is_none()
                && app.config.router.confirm_expensive
                && is_expensive_model(&target.model, *effort);
            let switched = app.config.router.confirm_model_switch
                && app
                    .last_used_target
                    .as_deref()
                    .is_some_and(|prev| prev != target.display_id());

            match (expensive, switched) {
                (true, true) => Some((
                    ConsentKind::ExpensiveAndSwitch,
                    format!(
                        "Switching from {} -> {} ({} / expensive model)",
                        app.last_used_target.as_deref().unwrap_or("previous"),
                        target.display_id(),
                        effort
                    ),
                )),
                (true, false) => Some((
                    ConsentKind::Expensive,
                    format!(
                        "Router selected high-cost/high-effort model: {} ({})",
                        target.display_id(),
                        effort
                    ),
                )),
                (false, true) => Some((
                    ConsentKind::ModelSwitch,
                    format!(
                        "Router wants to switch models: {} -> {}",
                        app.last_used_target.as_deref().unwrap_or("previous"),
                        target.display_id()
                    ),
                )),
                (false, false) => None,
            }
        }
        RouteDecision::Council { .. } | RouteDecision::Pipeline { .. } => None,
    }
}

pub(crate) fn send_prompt(
    app: &mut AppState,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let raw = app.input.text().trim().to_string();
    if raw.is_empty() {
        return;
    }
    app.input.clear();
    app.voice_live = None;
    app.push_prompt_history(&raw);
    app.auto_scroll_chat = true;

    let sv = Services {
        storage,
        registry,
        quota,
        bg_tx,
    };
    let (command, args) = raw
        .split_once(char::is_whitespace)
        .unwrap_or((raw.as_str(), ""));
    match command {
        "/stop" if !args.trim().is_empty() => {
            let (targets, _) = steer::split_target(app, args);
            if targets.is_empty() {
                app.status_message = format!("Nothing running matches {}", args.trim());
            } else {
                steer::stop(app, targets, bg_tx);
            }
        }
        "/stop" => match app.selected_agent.clone() {
            Some(id) => agents::stop(app, &id, bg_tx),
            None => stop_active_execution(app),
        },
        "/btw" => {
            let (targets, text) = steer::split_target(app, args);
            steer::btw(app, targets, text, storage);
        }
        "/voice" => {
            if args.trim().eq_ignore_ascii_case("setup") {
                app.voice_setup.open_with(&app.config.voice);
            } else {
                match app.voice {
                    super::voice::VoiceState::Off => {
                        super::voice::start(app, super::voice::VoiceMode::Toggle, bg_tx)
                    }
                    super::voice::VoiceState::Listening { .. } => {
                        super::voice::finish(app, bg_tx)
                    }
                    super::voice::VoiceState::Transcribing { .. } => {
                        app.status_message = "Hands free is still transcribing".to_string()
                    }
                }
            }
        }
        "/clear-queue" => {
            app.queued_prompts.clear();
            app.status_message = "Cleared queued messages".to_string();
        }
        "/task" => agents::start(app, args, &sv),
        "/main" => app.view(None),
        "/merge" | "/discard" => match app.selected_agent.clone() {
            Some(id) if command == "/merge" => agents::merge(app, &id, bg_tx),
            Some(id) => agents::discard(app, &id, bg_tx),
            None => app.status_message = format!("Open an agent first, then {command}"),
        },
        _ if !raw.starts_with('/') && app.selected_agent.is_some() => {
            if let Some(id) = app.selected_agent.clone() {
                agents::follow_up(app, &id, raw, &sv);
            }
        }
        // These start a run of their own, so they wait their turn.
        "/compact" if app.busy => queue(app, raw),
        "/help" | "/guide" if app.busy && !args.trim().is_empty() => queue(app, raw),
        "/new" | "/resume" | "/delete" if app.busy => {
            app.status_message = format!("Stop the current run (Esc) before {command}");
        }
        // With a worker picked (Ctrl+T), the message goes to it as a btw.
        _ if !raw.starts_with('/') && app.busy && app.target_worker().is_some() => {
            let targets = steer::default_targets(app);
            steer::btw(app, targets, raw, storage);
        }
        _ if !raw.starts_with('/') && app.busy => queue(app, raw),
        _ => {
            // A command typed while viewing an agent answers in the main chat.
            if raw.starts_with('/') {
                app.view(None);
            }
            run_input(app, raw, storage, registry, quota, bg_tx);
        }
    }
}

pub(crate) fn queue(app: &mut AppState, raw: String) {
    app.queued_prompts.push_back(raw);
    app.status_message = format!(
        "Queued ({}), runs next. Esc stops the current run",
        app.queued_prompts.len()
    );
}

pub(crate) fn run_input(
    app: &mut AppState,
    raw: String,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    if raw.starts_with('/') {
        handle_slash_command(app, &raw, storage, registry, quota, bg_tx);
    } else {
        submit_prompt(app, raw, storage, registry, quota, bg_tx);
    }
}

pub(crate) fn set_tier(app: &mut AppState, tier: Option<String>) {
    app.config.tier = tier;
    let saved = app.config.persist(&["tier"]);
    let mut text = match app.config.scoped(&app.discovered_models) {
        Ok(cfg) => match cfg.tier {
            Some(ref name) => format!(
                "Model tier: {name} -> {}",
                cfg.tiers
                    .medium
                    .iter()
                    .map(ModelTarget::display_id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None => "Model tier: off (all models)".to_string(),
        },
        Err(e) => e.to_string(),
    };
    if let Err(e) = saved {
        text.push_str(&format!(" (not saved: {e})"));
    }
    app.status_message = text.clone();
    app.entries.push(ChatEntry {
        kind: ChatEntryKind::System,
        text,
    });
}

pub(crate) fn delete_selected_session(app: &mut AppState, storage: &Storage) {
    let Some(target) = app.sessions.get(app.active_session_idx).cloned() else {
        return;
    };
    if let Err(e) = storage.delete_session(&target.id) {
        app.status_message = format!("Failed to delete session: {e}");
        return;
    }

    let deleted_was_active = target.id == app.active_session_id;
    let deleted_title = target.title.clone();
    app.sessions.remove(app.active_session_idx);

    if app.sessions.is_empty() {
        if let Ok(fresh) = storage.create_session(
            "Main session",
            &app.workspace.to_string_lossy(),
            app.permission_mode,
        ) {
            app.sessions.push(fresh.clone());
            app.active_session_idx = 0;
            app.load_session_turns(fresh, vec![], 0.0);
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: crate::app::state::build_usage_guide(&app.config, &app.setup_infos),
            });
        }
    } else {
        if app.active_session_idx >= app.sessions.len() {
            app.active_session_idx = app.sessions.len() - 1;
        }
        if deleted_was_active {
            let next = app.sessions[app.active_session_idx].clone();
            let turns = storage.list_turns(&next.id).unwrap_or_default();
            let cost = storage.session_cost(&next.id).unwrap_or(0.0);
            app.load_session_turns(next, turns, cost);
        }
    }

    app.status_message = format!("Deleted session '{deleted_title}'");
}

pub(crate) fn handle_slash_command(
    app: &mut AppState,
    cmd: &str,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    match parts[0] {
        "/quit" | "/exit" => app.should_quit = true,
        "/setup" | "/init" => {
            app.setup_infos = inspect_providers(&app.config);
            app.setup_wizard = SetupWizardState::from_config(&app.config, true);
            if !app.discovered_models.is_empty() {
                app.setup_wizard
                    .refresh_router_candidates(&app.discovered_models);
            }
        }
        "/config" | "/options" | "/settings" => {
            app.config_editor = ConfigEditorState::open_from_config(&app.config);
        }
        "/compact" => {
            spawn_compact_session(app, storage, registry, quota, bg_tx);
        }
        "/tier" => match parts.get(1).copied() {
            Some("off") => set_tier(app, None),
            Some(name) if app.config.model_tiers.contains_key(name) => {
                set_tier(app, Some(name.to_string()))
            }
            _ => app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: app.config.describe_tiers(&app.discovered_models),
            }),
        },
        "/cheap" => set_tier(app, Some("cheap".to_string())),
        "/mid" => set_tier(app, Some("mid".to_string())),
        "/expensive" => set_tier(app, Some("expensive".to_string())),
        "/refresh" => {
            spawn_model_discovery(registry.clone(), bg_tx.clone());
            app.status_message = "Refreshing quotas & git diff...".to_string();
            spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
        }
        "/mouse" => {
            app.mouse_capture = !app.mouse_capture;
            app.status_message = if app.mouse_capture {
                "Mouse clicks ON (F3 to toggle text-select mode)".to_string()
            } else {
                "Text-Select mode ON — click-drag freely to select text (F3 to restore mouse)"
                    .to_string()
            };
        }
        "/copy" => {
            copy_active_content(app, bg_tx);
        }
        "/clear" => {
            app.entries.clear();
        }
        "/diff" => {
            app.diff_zoomed = true;
            spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
        }
        "/mode" => {
            if let Some(arg) = parts.get(1) {
                match arg.parse::<PermissionMode>() {
                    Ok(m) => {
                        app.permission_mode = m;
                        app.config.default_mode = m;
                        let _ = storage.update_session_mode(&app.active_session_id, m);
                        let _ = app.config.persist(&["default_mode"]);
                        app.entries.push(ChatEntry {
                            kind: ChatEntryKind::System,
                            text: format!("Permission mode set to {}", m.label()),
                        });
                    }
                    Err(e) => app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Error,
                        text: e.to_string(),
                    }),
                }
            } else {
                app.mode_picker = ModePickerState::from_config(
                    &app.config,
                    app.permission_mode,
                    &app.discovered_models,
                );
                app.mode_picker.open = true;
            }
        }
        "/single" => {
            app.config.routing_mode = RoutingMode::Single;
            app.manual_override = None;
            if let Some(arg) = parts.get(1) {
                app.config.single_target = app
                    .config
                    .parse_target_spec(arg, app.forced_effort.unwrap_or(EffortLevel::Medium));
            }
            let _ = app.config.persist(&["routing_mode", "single_target"]);
            let mut msg = format!(
                "Switched to SINGLE-CLI wrapper mode -> {} (saved to config).",
                app.config.single_target.display_id()
            );
            if let Some(ref tier_name) = app.config.tier {
                if !app.config.allows(
                    &app.config.single_target.provider,
                    &app.config.single_target.model,
                ) {
                    msg.push_str(&format!(
                        "\nNote: active model tier '{tier_name}' will clamp this target. Run `/tier off` to use any model."
                    ));
                }
            }
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: msg,
            });
        }
        "/council" => {
            app.config.routing_mode = RoutingMode::Council;
            app.manual_override = None;
            let _ = app.config.persist(&["routing_mode"]);
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: "Switched to COUNCIL mode — queries agy + claude + opencode in parallel and synthesizes (saved)."
                    .to_string(),
            });
        }
        "/pipeline" => {
            app.config.routing_mode = RoutingMode::Pipeline;
            app.manual_override = None;
            let _ = app.config.persist(&["routing_mode"]);
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: "Switched to PIPELINE mode — specialist builds, second provider reviews answer + git diff (saved)."
                    .to_string(),
            });
        }
        "/multi" => {
            app.config.routing_mode = RoutingMode::Multi;
            app.manual_override = None;
            let _ = app.config.persist(&["routing_mode"]);
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: format!(
                    "Switched to MULTI-PROVIDER routing mode (router: {}, saved to config).",
                    app.config.router.primary.display_id()
                ),
            });
        }
        "/routing" => match parts.get(1).copied() {
            Some("single") => {
                app.config.routing_mode = RoutingMode::Single;
                app.manual_override = None;
                if let Some(spec) = parts.get(2) {
                    app.config.single_target = app
                        .config
                        .parse_target_spec(spec, app.forced_effort.unwrap_or(EffortLevel::Medium));
                }
                let _ = app.config.persist(&["routing_mode", "single_target"]);
                app.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: format!(
                        "Routing mode set to SINGLE -> {} (saved).",
                        app.config.single_target.display_id()
                    ),
                });
            }
            Some("multi") => {
                app.config.routing_mode = RoutingMode::Multi;
                let _ = app.config.persist(&["routing_mode", "single_target"]);
                app.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: "Routing mode set to MULTI-PROVIDER (saved).".to_string(),
                });
            }
            _ => {
                app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: format!(
                            "Current routing mode: {} (single target: {}). Usage: /routing <single [cli[:model]] | multi>",
                            app.config.routing_mode,
                            app.config.single_target.display_id()
                        ),
                    });
            }
        },
        "/use" => {
            if let Some(arg) = parts.get(1) {
                if *arg == "auto" {
                    app.manual_override = None;
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: "Routing reset to automatic LLM router.".to_string(),
                    });
                } else {
                    let target = app
                        .config
                        .parse_target_spec(arg, app.forced_effort.unwrap_or(EffortLevel::Medium));
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: format!("Manual override set to {}", target.display_id()),
                    });
                    app.manual_override = Some(target);
                }
            } else {
                app.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: "Usage: /use <agy|claude|opencode>[:model] or /use auto".to_string(),
                });
            }
        }
        "/effort" => {
            if let Some(arg) = parts.get(1) {
                if *arg == "auto" {
                    app.forced_effort = None;
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: "Effort selection reset to auto.".to_string(),
                    });
                } else if let Ok(e) = arg.parse::<EffortLevel>() {
                    app.forced_effort = Some(e);
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: format!("Forced effort level: {e}"),
                    });
                } else {
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Error,
                        text: "Usage: /effort <low|medium|high|deep|auto>".to_string(),
                    });
                }
            }
        }
        "/resume" => {
            let query = parts[1..].join(" ");
            match storage.find_session(&query) {
                Ok(Some(s)) => {
                    let turns = storage.list_turns(&s.id).unwrap_or_default();
                    let cost = storage.session_cost(&s.id).unwrap_or(0.0);
                    let title = s.title.clone();
                    let count = turns.len();
                    if let Some(pos) = app.sessions.iter().position(|x| x.id == s.id) {
                        app.active_session_idx = pos;
                    }
                    app.load_session_turns(s, turns, cost);
                    app.status_message = format!("Resumed '{title}' ({count} turns)");
                }
                Ok(None) => {
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Error,
                        text: format!("No session matching '{query}' found."),
                    });
                }
                Err(e) => {
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::Error,
                        text: e.to_string(),
                    });
                }
            }
        }
        "/delete" => {
            if let Some(pos) = app
                .sessions
                .iter()
                .position(|s| s.id == app.active_session_id)
            {
                app.active_session_idx = pos;
                delete_selected_session(app, storage);
            }
        }
        "/new" => {
            let title = if parts.len() > 1 {
                parts[1..].join(" ")
            } else {
                format!("Session {}", app.sessions.len() + 1)
            };
            if let Ok(s) = storage.create_session(
                &title,
                &app.workspace.to_string_lossy(),
                app.permission_mode,
            ) {
                app.sessions.insert(0, s.clone());
                app.active_session_idx = 0;
                app.load_session_turns(s, vec![], 0.0);
                app.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: format!("Created new session: {title}"),
                });
            }
        }
        "/help" | "/guide" if parts.len() > 1 => {
            let question = cmd[parts[0].len()..].trim();
            ask_about_kern(app, question, storage, registry, quota, bg_tx);
        }
        "/help" | "/guide" => {
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: crate::app::state::build_usage_guide(&app.config, &app.setup_infos),
            });
        }
        other => {
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::Error,
                text: format!("Unknown command '{other}'. Type /help."),
            });
        }
    }
}

pub(crate) fn spawn_compact_session(
    app: &mut AppState,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let turns = storage
        .list_turns(&app.active_session_id)
        .unwrap_or_default();
    if turns.len() < 2 {
        app.entries.push(ChatEntry {
            kind: ChatEntryKind::System,
            text: "Not enough conversation history to compact yet.".to_string(),
        });
        return;
    }

    let existing = storage
        .get_compaction(&app.active_session_id)
        .ok()
        .flatten();
    let uncompacted: Vec<_> = match &existing {
        Some(c) => turns
            .iter()
            .filter(|t| t.id > c.up_to_turn_id)
            .cloned()
            .collect(),
        None => turns.clone(),
    };
    if uncompacted.is_empty() {
        app.entries.push(ChatEntry {
            kind: ChatEntryKind::System,
            text: "Session is already compacted up to the latest turn.".to_string(),
        });
        return;
    }

    let up_to_turn_id = uncompacted.last().map(|t| t.id).unwrap_or(0);
    let turn_count = uncompacted.len();
    let compact_prompt = crate::orchestrator::context::build_compaction_prompt(
        existing.as_ref().map(|c| c.summary.as_str()),
        &uncompacted,
    );
    let fallback_summary = crate::orchestrator::context::fallback_extractive_summary(&uncompacted);

    app.current_run_id = app.current_run_id.wrapping_add(1);
    let run_id = app.current_run_id;
    app.busy = true;
    app.busy_started_at = Some(Instant::now());
    app.status_message = format!("Compacting {turn_count} turn(s)...");

    let cfg = app.config.clone();
    let reg = registry.clone();
    let qm = quota.clone();
    let st = storage.clone();
    let sid = app.active_session_id.clone();
    let ws = app.workspace.clone();
    let quotas_cached = app.quotas.clone();
    let tx = bg_tx.clone();

    let handle = tokio::spawn(async move {
        let quotas = if quotas_cached.is_empty() {
            qm.snapshot().await
        } else {
            quotas_cached
        };
        let target =
            crate::orchestrator::router::select_balanced_target(&cfg, &quotas, EffortLevel::Low);
        let (summary, via) = if let Some(adapter) = reg.get(&target.provider) {
            let (stx, _srx) = mpsc::unbounded_channel();
            let req = crate::providers::ProviderRequest {
                prompt: compact_prompt,
                model: target.model.clone(),
                effort: EffortLevel::Low,
                permission_mode: PermissionMode::Ask,
                workspace: ws,
                native_session_id: None,
                allowed_tools: Vec::new(),
                sandbox: false,
                permission_tx: None,
                control: None,
            };
            match adapter.run_turn("compact", req, stx).await {
                Ok(out) if out.error_message.is_none() && !out.final_text.trim().is_empty() => {
                    let _ =
                        st.record_usage(&target.provider, &target.model, Some(&sid), &out.usage);
                    (out.final_text.trim().to_string(), target.display_id())
                }
                _ => (fallback_summary, "local extractive fallback".to_string()),
            }
        } else {
            (fallback_summary, "local extractive fallback".to_string())
        };

        let _ = st.save_compaction(&sid, up_to_turn_id, &summary);
        let _ = st.clear_all_native_sessions(&sid);
        let _ = tx.send(BgMsg::Compacted {
            run_id,
            summary,
            turn_count,
            via,
        });
    });
    app.active_abort = Some(handle.abort_handle());
}

/// The README, built into the binary so questions about kern can be answered anywhere.
const GUIDE: &str = include_str!("../../README.md");

fn help_prompt(question: &str) -> String {
    format!(
        "You are answering a question from someone using kern, the app you are running inside. \
         Answer only from the guide below, briefly and concretely. If the guide does not cover \
         it, say so instead of guessing. Do not read files or run tools.\n\n\
         <guide>\n{GUIDE}\n</guide>\n\nQuestion: {question}"
    )
}

/// Answers `/help <question>` with one read-only turn on an inexpensive model, without the
/// router, since the guide is the only context the answer needs.
fn ask_about_kern(
    app: &mut AppState,
    question: &str,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let asked = format!("/help {question}");
    let _ = storage.append_turn(
        &app.active_session_id,
        "user",
        &asked,
        None,
        None,
        None,
        &UsageStats::default(),
        0,
    );
    app.entries.push(ChatEntry {
        kind: ChatEntryKind::User,
        text: asked,
    });
    app.current_run_id = app.current_run_id.wrapping_add(1);
    let run_id = app.current_run_id;
    app.busy = true;
    app.busy_started_at = Some(Instant::now());
    app.clear_workers();
    app.status_message = "Reading the guide...".to_string();

    let prompt = help_prompt(question);
    let cfg = app.config.clone();
    let reg = registry.clone();
    let qm = quota.clone();
    let st = storage.clone();
    let sid = app.active_session_id.clone();
    let workspace = app.workspace.clone();
    let quotas_cached = app.quotas.clone();
    let discovered_cached = app.discovered_models.clone();
    let tx = bg_tx.clone();

    let handle = tokio::spawn(async move {
        let answer = async {
            let quotas = if quotas_cached.is_empty() {
                qm.snapshot().await
            } else {
                quotas_cached
            };
            // A tier can't be resolved before the CLIs have listed their models.
            let discovered = if cfg.tier.is_some() && discovered_cached.is_empty() {
                discover_models(&reg).await
            } else {
                discovered_cached
            };
            let cfg = cfg.scoped(&discovered).map_err(|e| e.to_string())?;
            let target = crate::orchestrator::router::select_balanced_target(
                &cfg,
                &quotas,
                EffortLevel::Low,
            );
            let adapter = reg
                .get(&target.provider)
                .filter(|a| a.is_available())
                .ok_or_else(|| format!("{} is not installed", target.provider))?;
            let (stx, _srx) = mpsc::unbounded_channel();
            let req = crate::providers::ProviderRequest {
                prompt,
                model: target.model.clone(),
                effort: EffortLevel::Low,
                permission_mode: PermissionMode::Ask,
                workspace,
                native_session_id: None,
                allowed_tools: Vec::new(),
                sandbox: false,
                permission_tx: None,
                control: None,
            };
            let out = adapter
                .run_turn("help", req, stx)
                .await
                .map_err(|e| format!("{e:#}"))?;
            let _ = st.record_usage(&target.provider, &target.model, Some(&sid), &out.usage);
            match out.error_message {
                Some(e) => Err(e),
                None if out.final_text.trim().is_empty() => Err("the reply was empty".to_string()),
                None => Ok((target, Box::new(out))),
            }
        }
        .await;
        let _ = tx.send(BgMsg::HelpAnswered { run_id, answer });
    });
    app.active_abort = Some(handle.abort_handle());
}

pub(crate) fn submit_prompt(
    app: &mut AppState,
    prompt: String,
    _storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    app.questions
        .retain(|q| matches!(q.source, QuestionSource::MidTurn { .. }));
    // Router context must be the *previous* conversation, so capture it before the
    // current user entry is pushed into the visible transcript.
    let recent_ctx = app
        .entries
        .iter()
        .rev()
        .take(4)
        .map(|e| e.text.chars().take(180).collect::<String>())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");

    app.entries.push(ChatEntry {
        kind: ChatEntryKind::User,
        text: prompt.clone(),
    });
    app.current_run_id = app.current_run_id.wrapping_add(1);
    let run_id = app.current_run_id;
    app.busy = true;
    app.busy_started_at = Some(Instant::now());
    app.clear_workers();
    app.status_message = "Routing prompt...".to_string();

    let cfg = app.config.clone();
    let reg = registry.clone();
    let qm = quota.clone();
    let tx = bg_tx.clone();
    let manual = app.manual_override.clone();
    let forced_effort = app.forced_effort;
    let perm_mode = app.permission_mode;
    let quotas_cached = app.quotas.clone();
    let discovered_cached = app.discovered_models.clone();

    let handle = tokio::spawn(async move {
        let quotas = if quotas_cached.is_empty() {
            qm.snapshot().await
        } else {
            quotas_cached
        };
        // A tier can't be resolved before the CLIs have listed their models.
        let discovered = if cfg.tier.is_some() && discovered_cached.is_empty() {
            let found = discover_models(&reg).await;
            let _ = tx.send(BgMsg::DiscoveredModels(found.clone()));
            found
        } else {
            discovered_cached
        };
        let cfg = match cfg.scoped(&discovered) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(BgMsg::Exec {
                    run_id,
                    event: ExecEvent::Error(e.to_string()),
                });
                return;
            }
        };
        let router = Router::new(cfg, reg, qm);
        let decision = router
            .route(
                &prompt,
                &recent_ctx,
                &quotas,
                manual.as_ref(),
                forced_effort,
                perm_mode,
            )
            .await;
        let _ = tx.send(BgMsg::PlanReady {
            run_id,
            user_prompt: prompt,
            decision,
        });
    });
    app.active_abort = Some(handle.abort_handle());
}

pub(crate) fn stop_active_execution(app: &mut AppState) {
    if !app.busy {
        app.status_message = "Nothing is running".to_string();
        return;
    }
    app.deny_permissions(None);
    unqueue_into_input(app);
    app.current_run_id = app.current_run_id.wrapping_add(1);
    if let Some(abort) = app.active_abort.take() {
        abort.abort();
    }
    let partial_sections: Vec<String> = app
        .live_streams
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| {
            format!(
                "### {} ({}:{})\n{}",
                s.title,
                s.provider,
                s.model,
                s.text.trim()
            )
        })
        .collect();
    if !partial_sections.is_empty() {
        app.entries.push(ChatEntry {
            kind: ChatEntryKind::Assistant {
                provider: "stopped".to_string(),
                model: "partial".to_string(),
                usage: None,
            },
            text: format!("{}\n\n[stopped by user]", partial_sections.join("\n\n")),
        });
    } else {
        app.entries.push(ChatEntry {
            kind: ChatEntryKind::System,
            text: "Execution stopped by user.".to_string(),
        });
    }
    for w in &mut app.workers {
        if w.state == crate::orchestrator::executor::WorkerState::Running
            || w.state == crate::orchestrator::executor::WorkerState::Queued
        {
            w.state = crate::orchestrator::executor::WorkerState::Stopped;
            w.detail = Some("stopped".to_string());
        }
        app.stopping.remove(&w.worker_id);
    }
    app.stream_target = None;
    app.live_streams.clear();
    app.live_stream_index.clear();
    app.busy = false;
    app.busy_started_at = None;
    app.status_message = "Stopped execution".to_string();
}

pub(crate) fn dispatch_execution(
    app: &mut AppState,
    user_prompt: String,
    decision: RouteDecision,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let run_id = app.current_run_id;
    let cfg = match app.config.scoped(&app.discovered_models) {
        Ok(c) => c,
        Err(e) => {
            let _ = bg_tx.send(BgMsg::Exec {
                run_id,
                event: ExecEvent::Error(e.to_string()),
            });
            return;
        }
    };

    // Persist the user turn & auto-title only once execution is actually approved/dispatched,
    // so cancelling a consent prompt never leaves an orphan user turn in SQLite.
    let existing_turns = storage
        .list_turns(&app.active_session_id)
        .unwrap_or_default();
    if existing_turns.iter().all(|t| t.role != "user") {
        let title: String = user_prompt.chars().take(36).collect();
        let _ = storage.update_session_title(&app.active_session_id, &title);
        if let Some(s) = app
            .sessions
            .iter_mut()
            .find(|s| s.id == app.active_session_id)
        {
            s.title = title;
        }
    }
    let _ = storage.append_turn(
        &app.active_session_id,
        "user",
        &user_prompt,
        None,
        None,
        None,
        &UsageStats::default(),
        0,
    );

    app.busy = true;
    if app.busy_started_at.is_none() {
        app.busy_started_at = Some(Instant::now());
    }
    app.status_message = "Executing...".to_string();

    let st = storage.clone();
    let reg = registry.clone();
    let qm = quota.clone();
    let sid = app.active_session_id.clone();
    let mode = app.permission_mode;
    let ws = app.workspace.clone();
    let changed = app.git.changed_files.clone();
    let quotas = app.quotas.clone();
    let tx = bg_tx.clone();
    let control = app.control.clone();

    let handle = tokio::spawn(async move {
        let (etx, mut erx) = mpsc::unbounded_channel();
        let fwd_tx = tx.clone();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = erx.recv().await {
                let _ = fwd_tx.send(BgMsg::Exec { run_id, event: ev });
            }
        });

        let (ptx, mut prx) = mpsc::unbounded_channel();
        let perm_fwd_tx = tx.clone();
        let perm_fwd = tokio::spawn(async move {
            while let Some(request) = prx.recv().await {
                let _ = perm_fwd_tx.send(BgMsg::Interaction {
                    owner: None,
                    run_id,
                    request,
                });
            }
        });

        let exec = Executor::new(cfg, st, reg, qm)
            .with_permission_tx(Some(ptx))
            .with_control(Some(control));
        if let Err(e) = exec
            .execute_decision(
                decision,
                &sid,
                &user_prompt,
                mode,
                ws,
                &changed,
                &quotas,
                etx,
            )
            .await
        {
            let _ = tx.send(BgMsg::Exec {
                run_id,
                event: ExecEvent::Error(e.to_string()),
            });
        }
        drop(exec);
        let _ = fwd.await;
        let _ = perm_fwd.await;
    });
    app.active_abort = Some(handle.abort_handle());
}

pub(crate) fn copy_active_content(app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let (label, text_opt) = if let (true, Some(idx)) = (
        app.focus == FocusPane::Right || app.diff_zoomed,
        app.diff_selected_file,
    ) {
        let diff_text = app.diff_files().get(idx).map(|f| {
            f.lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });
        ("file diff", diff_text)
    } else {
        let last_reply = match app.viewed_agent() {
            Some(agent) => agent.entries.iter().rev().find_map(|e| match e {
                crate::agents::AgentEntry::Reply(text) => Some(text.clone()),
                _ => None,
            }),
            None => app.entries.iter().rev().find_map(|e| match e.kind {
                ChatEntryKind::Assistant { .. } => Some(e.text.clone()),
                _ => None,
            }),
        };
        ("reply", last_reply)
    };

    match text_opt {
        Some(text) if !text.is_empty() => copy_text(app, bg_tx, label, text),
        _ => {
            app.status_message = format!("No {label} to copy yet (drag over text to copy it)");
        }
    }
}

/// Puts `text` on the clipboard, with a clipboard tool when there is one, else through the
/// terminal (OSC 52).
pub(crate) fn copy_text(
    app: &mut AppState,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
    label: &'static str,
    text: String,
) {
    let len = text.chars().count();
    app.status_message = format!("Copying {label} ({len} chars)...");
    let tx = bg_tx.clone();
    if has_clipboard_tool() {
        tokio::task::spawn_blocking(move || {
            let msg = match copy_to_clipboard(&text) {
                Ok(tool) => format!("Copied {label} ({len} chars) via {tool}"),
                Err(e) => format!("Copy failed: {e}"),
            };
            let _ = tx.send(BgMsg::Status(msg));
        });
    } else {
        // Containers and SSH have no clipboard tool; ask the terminal itself.
        app.osc52 = Some(text);
        app.status_message = format!("Copied {label} ({len} chars) via the terminal");
    }
}

pub(crate) fn has_clipboard_tool() -> bool {
    ["wl-copy", "xclip", "xsel", "pbcopy"]
        .iter()
        .any(|bin| crate::setup::find_in_path(bin).is_some())
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(SET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub(crate) fn toggle_mouse(app: &mut AppState) {
    app.mouse_capture = !app.mouse_capture;
    app.status_message = if app.mouse_capture {
        "Mouse clicks on (Shift+drag selects text, or F3)".to_string()
    } else {
        "Text selection on: drag to select and copy (F3 restores clicks)".to_string()
    };
}

pub(crate) fn copy_to_clipboard(text: &str) -> Result<&'static str> {
    let candidates: [(&str, &[&str]); 4] = [
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];
    for (bin, args) in candidates {
        if let Ok(mut child) = StdCommand::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if let Ok(status) = child.wait() {
                if status.success() {
                    return Ok(bin);
                }
            }
        }
    }
    anyhow::bail!("No clipboard tool found (install wl-copy, xclip, or xsel)")
}

pub(crate) fn apply_mode_picker(app: &mut AppState, storage: &Storage) {
    app.config.routing_mode = app.mode_picker.routing_mode;
    app.config.tier = app.mode_picker.tier.clone();
    app.permission_mode = app.mode_picker.permission_mode;
    app.config.default_mode = app.permission_mode;
    let chosen_target = {
        let filtered = app.mode_picker.filtered_targets();
        filtered
            .get(app.mode_picker.selected_target_idx)
            .or_else(|| filtered.first())
            .map(|t| (*t).clone())
    };
    if let Some(target) = chosen_target {
        app.config.single_target = target;
    }
    app.manual_override = None;
    let _ = storage.update_session_mode(&app.active_session_id, app.permission_mode);
    let _ = app
        .config
        .persist(&["routing_mode", "tier", "default_mode", "single_target"]);
    app.mode_picker.open = false;
    let tier_tag = app
        .config
        .tier
        .as_deref()
        .map(|t| format!(" | Tier: {t}"))
        .unwrap_or_default();
    let summary = match app.config.routing_mode {
        RoutingMode::Multi => format!(
            "Applied: MULTI{tier_tag} | Perms: {}",
            app.permission_mode.label()
        ),
        RoutingMode::Council => format!(
            "Applied: COUNCIL{tier_tag} | Perms: {}",
            app.permission_mode.label()
        ),
        RoutingMode::Pipeline => format!(
            "Applied: PIPELINE{tier_tag} | Perms: {}",
            app.permission_mode.label()
        ),
        RoutingMode::Single => format!(
            "Applied: SINGLE ({}){tier_tag} | Perms: {}",
            app.config.single_target.display_id(),
            app.permission_mode.label()
        ),
    };
    app.status_message = summary.clone();
    app.entries.push(ChatEntry {
        kind: ChatEntryKind::System,
        text: summary,
    });
}

/// Builds and saves the config from the setup wizard's choices.
pub(crate) fn finish_setup(app: &mut AppState, storage: &Storage) {
    // Build & save config from wizard selections + discovered models
    let agy_models: Vec<String> = app
        .discovered_models
        .iter()
        .filter(|t| t.provider == "agy")
        .map(|t| t.model.clone())
        .collect();
    let oc_models: Vec<String> = app
        .discovered_models
        .iter()
        .filter(|t| t.provider == "opencode")
        .map(|t| t.model.clone())
        .collect();
    let base = Config::global_config_path()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .and_then(|dir| Config::load(&dir).ok())
        .map_or_else(|| app.config.clone(), |c| c.0);
    let mut cfg = crate::setup::build_auto_config(&base, &app.setup_infos, &agy_models, &oc_models);
    cfg.routing_mode = app.setup_wizard.routing_mode;
    cfg.default_mode = app.setup_wizard.permission_mode;
    cfg.router.confirm_model_switch = app.setup_wizard.confirm_model_switch;
    cfg.router.confirm_expensive = app.setup_wizard.confirm_expensive;
    cfg.router.confirm_multi_cli = app.setup_wizard.confirm_multi_cli;

    if let Some(primary) = app
        .setup_wizard
        .router_candidates
        .get(app.setup_wizard.selected_router_idx)
        .cloned()
    {
        let fallbacks: Vec<ModelTarget> = app
            .setup_wizard
            .router_candidates
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != app.setup_wizard.selected_router_idx)
            .map(|(_, c)| c.clone())
            .collect();
        cfg.router.primary = primary;
        cfg.router.fallbacks = fallbacks;
    }

    let saved_msg = match cfg.save_global() {
        Ok(path) => format!(
            "Setup complete! Saved config to {} (mode: {}, router: {}).",
            path.display(),
            cfg.routing_mode,
            cfg.router.primary.display_id()
        ),
        Err(e) => format!("Setup applied (failed to save config: {e})."),
    };
    app.permission_mode = cfg.default_mode;
    let _ = storage.update_session_mode(&app.active_session_id, app.permission_mode);
    app.config = cfg;
    app.setup_wizard.open = false;
    app.status_message = saved_msg.clone();
    app.entries.push(ChatEntry {
        kind: ChatEntryKind::System,
        text: saved_msg,
    });
}

/// Runs the proposed plan and stops asking about this kind of choice.
pub(crate) fn accept_plan_always(
    app: &mut AppState,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let Some(chosen) = app.pending_plan.take() else {
        return;
    };
    match chosen.consent_kind {
        ConsentKind::ModelSwitch => app.config.router.confirm_model_switch = false,
        ConsentKind::Expensive => app.config.router.confirm_expensive = false,
        ConsentKind::ExpensiveAndSwitch => {
            app.config.router.confirm_expensive = false;
            app.config.router.confirm_model_switch = false;
        }
        ConsentKind::MultiCli => app.config.router.confirm_multi_cli = false,
    }
    let _ = app.config.persist(&[
        "router.confirm_model_switch",
        "router.confirm_expensive",
        "router.confirm_multi_cli",
    ]);
    dispatch_execution(
        app,
        chosen.user_prompt,
        chosen.decision,
        storage,
        registry,
        quota,
        bg_tx,
    );
}

/// Runs the proposed plan, or the alternative model selected in its place.
pub(crate) fn accept_plan(
    app: &mut AppState,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let Some(chosen) = app.pending_plan.take() else {
        return;
    };
    let alternative = chosen
        .selected_option
        .checked_sub(1)
        .and_then(|i| chosen.alternatives.get(i));
    let decision = match alternative {
        Some(alt) => RouteDecision::Single {
            effort: alt.effort,
            target: alt.clone(),
            reason: "User selected alternative model".to_string(),
            routed_by: "user-alt".to_string(),
        },
        None => chosen.decision,
    };
    dispatch_execution(
        app,
        chosen.user_prompt,
        decision,
        storage,
        registry,
        quota,
        bg_tx,
    );
}

/// Runs the typed text on a new parallel agent.
pub(crate) fn start_task(
    app: &mut AppState,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let task = app.input.text().trim().to_string();
    if task.starts_with('/') {
        app.status_message = "Ctrl+P runs a task, not a command".to_string();
        return;
    }
    app.input.clear();
    app.voice_live = None;
    app.autocomplete = None;
    app.push_prompt_history(&task);
    let sv = Services {
        storage,
        registry,
        quota,
        bg_tx,
    };
    agents::start(app, &task, &sv);
}

/// Validates, writes and applies the text in the config editor.
pub(crate) fn save_config_editor(
    app: &mut AppState,
    storage: &Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let raw = app.config_editor.buffer.text().to_string();
    match toml::from_str::<Config>(&raw) {
        Ok(new_cfg) => {
            let path = app.config_editor.path.clone();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, &raw) {
                Ok(()) => {
                    // Re-apply any project `.kern.toml` on top of what was just saved.
                    let new_cfg = Config::load(&app.workspace).map_or(new_cfg, |c| c.0);
                    apply_reloaded_config(app, new_cfg, storage, registry, quota, bg_tx);
                    app.config_editor.dirty = false;
                    app.config_editor.error = None;
                    app.config_editor.open = false;
                }
                Err(e) => {
                    app.config_editor.error =
                        Some(format!("Failed to write {}: {e}", path.display()));
                }
            }
        }
        Err(e) => {
            app.config_editor.error = Some(e.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{LiveQuotaProbe, ProviderAdapter, ProviderRequest};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<ProviderRequest>>);

    #[async_trait::async_trait]
    impl ProviderAdapter for Recorder {
        fn name(&self) -> &'static str {
            "claude"
        }
        fn binary(&self) -> &str {
            "claude"
        }
        fn is_available(&self) -> bool {
            true
        }
        async fn run_turn(
            &self,
            _: &str,
            req: ProviderRequest,
            _: mpsc::UnboundedSender<StreamEvent>,
        ) -> Result<TurnOutcome> {
            self.0.lock().unwrap().push(req);
            Ok(TurnOutcome {
                final_text: "Press Ctrl+G.".to_string(),
                ..Default::default()
            })
        }
        async fn run_router_json(&self, _: &str, _: &str, _: &str) -> Result<String> {
            anyhow::bail!("help must not be routed")
        }
        async fn probe_quota(&self) -> Result<Option<LiveQuotaProbe>> {
            Ok(None)
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn help_questions_are_answered_from_the_embedded_guide() {
        let storage = Storage::open_in_memory().unwrap();
        let mut config = Config::default();
        config.tier = None;
        let dir = tempfile::tempdir().unwrap();
        let mut app = load_state(dir.path(), &config, false, None, &storage).unwrap();
        let recorder = Arc::new(Recorder::default());
        let registry = Arc::new(ProviderRegistry::from_adapters(vec![recorder.clone()]));
        let quota = Arc::new(QuotaManager::new(config, storage.clone(), registry.clone()));
        let (tx, mut rx) = mpsc::unbounded_channel();

        app.input.insert("/help how do I merge an agent?");
        send_prompt(&mut app, &storage, &registry, &quota, &tx);
        assert!(app.busy);
        let answer = rx.recv().await.unwrap();
        handle_bg_msg(&mut app, answer, &storage, &registry, &quota, &tx);

        {
            let sent = recorder.0.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].permission_mode, PermissionMode::Ask);
            assert!(sent[0].prompt.contains("### Parallel Agents"));
            assert!(sent[0].prompt.ends_with("how do I merge an agent?"));
        }
        assert!(!app.busy);
        assert_eq!(app.entries.last().unwrap().text, "Press Ctrl+G.");
        let turns = storage.list_turns(&app.active_session_id).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].content, "/help how do I merge an agent?");
    }

    fn picker_app(storage: &Storage, dir: &std::path::Path) -> AppState {
        let config = Config {
            tier: None,
            ..Default::default()
        };
        load_state(dir, &config, false, None, storage).unwrap()
    }

    fn finished(text: &str, provider: &str, model: &str) -> BgMsg {
        BgMsg::Exec {
            run_id: 0,
            event: ExecEvent::Finished {
                final_text: text.to_string(),
                provider: provider.to_string(),
                model: model.to_string(),
                usage: UsageStats::default(),
                duration_ms: 1,
            },
        }
    }

    /// Waits for the next message that starts a turn, skipping the refreshes that run alongside.
    async fn next_plan_ready(rx: &mut mpsc::UnboundedReceiver<BgMsg>) -> (String, RouteDecision) {
        loop {
            match rx.recv().await.unwrap() {
                BgMsg::PlanReady {
                    user_prompt,
                    decision,
                    ..
                } => return (user_prompt, decision),
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn a_plan_reply_with_a_choice_opens_the_picker_and_the_pick_runs_on_the_same_model() {
        let storage = Storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_app(&storage, dir.path());
        app.permission_mode = PermissionMode::Ask;
        let registry = Arc::new(ProviderRegistry::from_adapters(Vec::new()));
        let config = app.config.clone();
        let quota = Arc::new(QuotaManager::new(config, storage.clone(), registry.clone()));
        let (tx, mut rx) = mpsc::unbounded_channel();

        let reply = "Which approach should we take?\n1. Use a cache\n2. Recompute each time";
        handle_bg_msg(
            &mut app,
            finished(reply, "agy", "gemini-test"),
            &storage,
            &registry,
            &quota,
            &tx,
        );

        assert_eq!(app.questions.len(), 1, "the picker should open");
        let picker = app.questions.front().unwrap();
        assert_eq!(picker.provider, "agy");
        assert_eq!(
            picker.current().unwrap().options[1].label,
            "Recompute each time"
        );

        answer_question(&mut app, &tx);
        assert!(app.questions.is_empty());
        let (prompt, decision) = next_plan_ready(&mut rx).await;
        assert_eq!(prompt, "Use a cache");
        match decision {
            RouteDecision::Single { target, .. } => {
                assert_eq!(target.provider, "agy");
                assert_eq!(target.model, "gemini-test");
            }
            _ => panic!("the pick should be pinned to the model that offered it"),
        }
        assert_eq!(app.entries.last().unwrap().text, "Use a cache");
    }

    #[tokio::test]
    async fn no_picker_outside_plan_mode_or_when_prompts_are_queued() {
        let storage = Storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_app(&storage, dir.path());
        let registry = Arc::new(ProviderRegistry::from_adapters(Vec::new()));
        let quota = Arc::new(QuotaManager::new(
            app.config.clone(),
            storage.clone(),
            registry.clone(),
        ));
        let (tx, _rx) = mpsc::unbounded_channel();
        let reply = "Which one?\n1. first\n2. second";

        app.permission_mode = PermissionMode::Code;
        handle_bg_msg(
            &mut app,
            finished(reply, "agy", "m"),
            &storage,
            &registry,
            &quota,
            &tx,
        );
        assert!(app.questions.is_empty());

        app.permission_mode = PermissionMode::Ask;
        app.queued_prompts.push_back("next thing".to_string());
        handle_bg_msg(
            &mut app,
            finished(reply, "agy", "m"),
            &storage,
            &registry,
            &quota,
            &tx,
        );
        assert!(app.questions.is_empty());
    }

    #[tokio::test]
    async fn a_mid_turn_question_collects_every_answer_for_the_turn() {
        use crate::providers::{AgentOption, AgentQuestion, InteractionRequest, QuestionRequest};
        let storage = Storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_app(&storage, dir.path());
        let registry = Arc::new(ProviderRegistry::from_adapters(Vec::new()));
        let quota = Arc::new(QuotaManager::new(
            app.config.clone(),
            storage.clone(),
            registry.clone(),
        ));
        let (tx, _rx) = mpsc::unbounded_channel();
        let opt = |l: &str| AgentOption {
            label: l.to_string(),
            description: String::new(),
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        let asked = BgMsg::Interaction {
            owner: None,
            run_id: app.current_run_id,
            request: InteractionRequest::Question(QuestionRequest {
                provider: "claude".to_string(),
                questions: vec![
                    AgentQuestion {
                        header: String::new(),
                        question: "Storage?".to_string(),
                        options: vec![opt("SQLite"), opt("Postgres")],
                        multi_select: false,
                    },
                    AgentQuestion {
                        header: String::new(),
                        question: "Checks?".to_string(),
                        options: vec![opt("fmt"), opt("clippy"), opt("test")],
                        multi_select: true,
                    },
                ],
                reply,
            }),
        };
        handle_bg_msg(&mut app, asked, &storage, &registry, &quota, &tx);
        assert_eq!(app.questions.len(), 1);

        // First question: move to Postgres and answer.
        app.questions.front_mut().unwrap().move_cursor(1);
        answer_question(&mut app, &tx);
        // Second question is multi-select: tick fmt and test, then answer.
        assert_eq!(app.questions.front().unwrap().step, 1);
        app.questions.front_mut().unwrap().toggle(0);
        app.questions.front_mut().unwrap().toggle(2);
        answer_question(&mut app, &tx);

        assert!(app.questions.is_empty());
        assert_eq!(
            answer.await.unwrap(),
            Some(vec![
                vec!["Postgres".to_string()],
                vec!["fmt".to_string(), "test".to_string()],
            ])
        );
    }

    #[tokio::test]
    async fn skipping_or_stopping_a_mid_turn_question_gives_the_turn_no_answer() {
        use crate::providers::{AgentOption, AgentQuestion, InteractionRequest, QuestionRequest};
        let storage = Storage::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut app = picker_app(&storage, dir.path());
        let registry = Arc::new(ProviderRegistry::from_adapters(Vec::new()));
        let quota = Arc::new(QuotaManager::new(
            app.config.clone(),
            storage.clone(),
            registry.clone(),
        ));
        let (tx, _rx) = mpsc::unbounded_channel();
        let ask = |app: &mut AppState, storage: &Storage| {
            let (reply, answer) = tokio::sync::oneshot::channel();
            handle_bg_msg(
                app,
                BgMsg::Interaction {
                    owner: None,
                    run_id: app.current_run_id,
                    request: InteractionRequest::Question(QuestionRequest {
                        provider: "claude".to_string(),
                        questions: vec![AgentQuestion {
                            header: String::new(),
                            question: "Q?".to_string(),
                            options: vec![
                                AgentOption {
                                    label: "x".into(),
                                    description: String::new(),
                                },
                                AgentOption {
                                    label: "y".into(),
                                    description: String::new(),
                                },
                            ],
                            multi_select: false,
                        }],
                        reply,
                    }),
                },
                storage,
                &registry,
                &quota,
                &tx,
            );
            answer
        };

        let skipped = ask(&mut app, &storage);
        dismiss_question(&mut app);
        assert_eq!(skipped.await.unwrap(), None);

        let stopped = ask(&mut app, &storage);
        app.deny_permissions(None);
        assert!(app.questions.is_empty());
        assert_eq!(stopped.await.unwrap(), None);
    }

    #[test]
    fn the_guide_mentions_every_slash_command() {
        for (command, _) in crate::app::state::SLASH_COMMANDS {
            assert!(
                GUIDE.contains(command),
                "README.md does not mention {command}"
            );
        }
    }

    #[test]
    fn base64_pads_every_tail_length() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
