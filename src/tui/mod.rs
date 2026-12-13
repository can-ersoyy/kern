pub mod state;
pub mod ui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode, RoutingMode};
use crate::git::{capture_git_snapshot, GitSnapshot};
use crate::orchestrator::executor::{ExecEvent, Executor};
use crate::orchestrator::router::{RouteDecision, Router};
use crate::providers::{ProviderRegistry, StreamEvent};
use crate::quota::{ProviderQuotaStatus, QuotaManager};
use crate::setup::inspect_providers;
use crate::storage::{Storage, UsageStats};
use crate::tui::state::{
    is_expensive_model, AppState, ChatEntry, ChatEntryKind, DividerDrag, FocusPane,
    ModePickerState, PendingPlan, SetupWizardState, UiRegions,
};

enum BgMsg {
    Quotas(Vec<ProviderQuotaStatus>),
    Git(GitSnapshot),
    DiscoveredModels(Vec<ModelTarget>),
    PlanReady {
        user_prompt: String,
        decision: RouteDecision,
    },
    Exec(ExecEvent),
}

pub async fn run_tui(
    workspace: PathBuf,
    config: Config,
    first_run: bool,
    resume_query: Option<String>,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
) -> Result<()> {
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
    let setup_infos = inspect_providers(&config);

    let mut app = AppState::new(
        workspace.clone(),
        config.clone(),
        sessions,
        active_session,
        turns,
        session_cost,
        setup_infos,
        first_run,
    );

    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgMsg>();

    // Kick off initial async quota probe, git diff refresh, and background model discovery
    spawn_refresh(quota.clone(), workspace.clone(), bg_tx.clone());
    spawn_model_discovery(registry.clone(), bg_tx.clone());

    // Enter terminal raw mode + mouse capture + bracketed paste
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Dedicated OS thread for crossterm input so we never block Tokio and immediately
    // drop high-frequency MouseEventKind::Moved floods that otherwise stall the event queue.
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
    let input_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let input_stop_bg = input_stop.clone();
    let input_thread = std::thread::spawn(move || {
        while !input_stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            if event::poll(Duration::from_millis(50)).unwrap_or(false) {
                if let Ok(ev) = event::read() {
                    if matches!(
                        ev,
                        Event::Mouse(MouseEvent {
                            kind: MouseEventKind::Moved,
                            ..
                        })
                    ) {
                        continue;
                    }
                    if input_tx.send(ev).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let res = event_loop(
        &mut terminal,
        &mut app,
        storage,
        registry,
        quota,
        bg_tx,
        &mut bg_rx,
        &mut input_rx,
    )
    .await;

    input_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = input_thread.join();

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    )?;
    terminal.show_cursor()?;

    res
}

fn spawn_model_discovery(registry: Arc<ProviderRegistry>, bg_tx: mpsc::UnboundedSender<BgMsg>) {
    tokio::spawn(async move {
        let mut all = Vec::new();
        for adapter in registry.all() {
            if !adapter.is_available() {
                continue;
            }
            if let Ok(Ok(models)) =
                tokio::time::timeout(Duration::from_secs(8), adapter.list_models()).await
            {
                let pname = adapter.name();
                for m in models {
                    let eff = if m.contains("xhigh") || m.contains("opus") {
                        EffortLevel::Deep
                    } else if m.contains("high") || m.contains("sonnet") {
                        EffortLevel::High
                    } else if m.contains("low") || m.contains("haiku") || m.contains("free") {
                        EffortLevel::Low
                    } else {
                        EffortLevel::Medium
                    };
                    all.push(ModelTarget::new(pname, m, eff));
                }
            }
        }
        let _ = bg_tx.send(BgMsg::DiscoveredModels(all));
    });
}

fn spawn_refresh(
    quota: Arc<QuotaManager>,
    workspace: PathBuf,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
) {
    let tx_q = bg_tx.clone();
    tokio::spawn(async move {
        let snap = quota.snapshot().await;
        let _ = tx_q.send(BgMsg::Quotas(snap));
    });
    tokio::spawn(async move {
        let git = capture_git_snapshot(&workspace).await;
        let _ = bg_tx.send(BgMsg::Git(git));
    });
}

#[allow(clippy::too_many_arguments)]
async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
    bg_rx: &mut mpsc::UnboundedReceiver<BgMsg>,
    input_rx: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<()> {
    let mut spinner_tick = tokio::time::interval(Duration::from_millis(90));
    spinner_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;

    loop {
        if dirty {
            terminal.draw(|f| ui::render(f, app))?;
            dirty = false;
        }

        if app.should_quit {
            break;
        }

        let prev_mouse = app.mouse_capture;

        tokio::select! {
            biased;
            Some(ev) = input_rx.recv() => {
                process_input_event(app, ev, &storage, &registry, &quota, &bg_tx);
                // Coalesce all queued input events (fast typing / mouse drag) before next draw
                while let Ok(more) = input_rx.try_recv() {
                    process_input_event(app, more, &storage, &registry, &quota, &bg_tx);
                }
                dirty = true;
            }
            Some(msg) = bg_rx.recv() => {
                handle_bg_msg(app, msg, &storage, &registry, &quota, &bg_tx);
                // Coalesce bursts of stream deltas into one smooth frame
                while let Ok(more) = bg_rx.try_recv() {
                    handle_bg_msg(app, more, &storage, &registry, &quota, &bg_tx);
                }
                dirty = true;
            }
            _ = spinner_tick.tick() => {
                if app.busy {
                    app.spinner_frame = app.spinner_frame.wrapping_add(1);
                    dirty = true;
                }
            }
        }

        if app.mouse_capture != prev_mouse {
            if app.mouse_capture {
                let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
            } else {
                let _ = execute!(terminal.backend_mut(), DisableMouseCapture);
            }
            dirty = true;
        }
    }

    Ok(())
}

fn process_input_event(
    app: &mut AppState,
    ev: Event,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    match ev {
        Event::Key(key) => handle_key(app, key, storage, registry, quota, bg_tx),
        Event::Mouse(mouse) => handle_mouse(app, mouse, storage),
        Event::Paste(text) => {
            let cleaned = text.replace("\r\n", "\n").replace('\r', "\n");
            app.focus = FocusPane::Center;
            app.input.push_str(&cleaned);
        }
        Event::Resize(_, _) => {}
        _ => {}
    }
}

fn handle_bg_msg(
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
        }
        BgMsg::Git(g) => {
            app.git = g;
        }
        BgMsg::DiscoveredModels(models) => {
            app.setup_wizard.refresh_router_candidates(&models);
            app.discovered_models = models;
        }
        BgMsg::PlanReady {
            user_prompt,
            decision,
        } => {
            if let Some(consent_reason) = consent_reason_for(app, &decision) {
                let alternatives = app.available_alternatives();
                app.pending_plan = Some(PendingPlan {
                    user_prompt,
                    decision,
                    consent_reason,
                    alternatives,
                    selected_option: 0,
                });
                app.busy = false;
                app.busy_started_at = None;
                app.status_message =
                    "Consent required — Enter to accept, ↑/↓ to pick alternative, Esc to cancel"
                        .to_string();
            } else {
                dispatch_execution(app, user_prompt, decision, storage, registry, quota, bg_tx);
            }
        }
        BgMsg::Exec(ev) => match ev {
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
                spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
                if let Some(next_prompt) = app.queued_prompts.pop_front() {
                    submit_prompt(app, next_prompt, storage, registry, quota, bg_tx);
                }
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
                app.status_message = "Error occurred — see stream".to_string();
                spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
            }
        },
    }
}

fn handle_mouse(app: &mut AppState, mouse: MouseEvent, storage: &Storage) {
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if app.setup_wizard.open {
                return;
            }

            if let Some(ref mut plan) = app.pending_plan {
                if !UiRegions::contains(app.regions.consent_modal, col, row) {
                    app.pending_plan = None;
                    app.status_message = "Cancelled".to_string();
                    return;
                }
                if UiRegions::contains(app.regions.consent_list_pane, col, row) {
                    let inner_y = row.saturating_sub(app.regions.consent_list_pane.y + 1) as usize;
                    if inner_y <= plan.alternatives.len() {
                        plan.selected_option = inner_y;
                    }
                }
                return;
            }

            if app.mode_picker.open {
                if !UiRegions::contains(app.regions.mode_modal, col, row) {
                    app.mode_picker.open = false;
                    return;
                }
                if UiRegions::contains(app.regions.mode_routing_row, col, row) {
                    app.mode_picker.routing_mode = app.mode_picker.routing_mode.next();
                } else if UiRegions::contains(app.regions.mode_perm_row, col, row) {
                    app.mode_picker.permission_mode = app.mode_picker.permission_mode.next();
                } else if UiRegions::contains(app.regions.mode_list_pane, col, row) {
                    let filtered_len = app.mode_picker.filtered_targets().len();
                    let visible_rows =
                        app.regions.mode_list_pane.height.saturating_sub(2).max(1) as usize;
                    let sel = app
                        .mode_picker
                        .selected_target_idx
                        .min(filtered_len.saturating_sub(1));
                    let start_idx = sel.saturating_sub(visible_rows / 2);
                    let inner_y = row.saturating_sub(app.regions.mode_list_pane.y + 1) as usize;
                    let clicked = start_idx + inner_y;
                    if clicked < filtered_len {
                        app.mode_picker.selected_target_idx = clicked;
                        app.mode_picker.routing_mode = RoutingMode::Single;
                    }
                }
                return;
            }

            // Check if clicking near Left|Center or Center|Right pane borders to drag-resize
            if UiRegions::contains(app.regions.body_area, col, row) {
                let left_edge = app.regions.left_pane.right();
                let right_edge = app.regions.right_pane.x;
                if col.abs_diff(left_edge) <= 1 {
                    app.dragging_divider = Some(DividerDrag::LeftCenter);
                    return;
                }
                if col.abs_diff(right_edge) <= 1 {
                    app.dragging_divider = Some(DividerDrag::CenterRight);
                    return;
                }
            }

            if UiRegions::contains(app.regions.top_bar, col, row) {
                app.mode_picker = ModePickerState::from_config(
                    &app.config,
                    app.permission_mode,
                    &app.discovered_models,
                );
                app.mode_picker.open = true;
            } else if UiRegions::contains(app.regions.sessions_pane, col, row) {
                app.focus = FocusPane::Left;
                let inner_y = row.saturating_sub(app.regions.sessions_pane.y + 1) as usize;
                if inner_y < app.sessions.len() {
                    app.active_session_idx = inner_y;
                    if let Some(s) = app.sessions.get(inner_y).cloned() {
                        let turns = storage.list_turns(&s.id).unwrap_or_default();
                        let cost = storage.session_cost(&s.id).unwrap_or(0.0);
                        app.load_session_turns(s, turns, cost);
                    }
                }
            } else if UiRegions::contains(app.regions.quotas_pane, col, row) {
                app.focus = FocusPane::Left;
            } else if UiRegions::contains(app.regions.chat_pane, col, row)
                || UiRegions::contains(app.regions.input_pane, col, row)
            {
                app.focus = FocusPane::Center;
            } else if UiRegions::contains(app.regions.workers_pane, col, row)
                || UiRegions::contains(app.regions.diff_pane, col, row)
            {
                app.focus = FocusPane::Right;
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(div) = app.dragging_divider {
                let total_w = app.regions.body_area.width.max(1);
                let rel_x = col.saturating_sub(app.regions.body_area.x);
                let pct = ((rel_x as u32 * 100) / total_w as u32) as u16;
                match div {
                    DividerDrag::LeftCenter => {
                        let max_left = 100u16.saturating_sub(app.right_pct + 25).min(45);
                        app.left_pct = pct.clamp(12, max_left.max(12));
                    }
                    DividerDrag::CenterRight => {
                        let new_right = 100u16.saturating_sub(pct);
                        let max_right = 100u16.saturating_sub(app.left_pct + 25).min(50);
                        app.right_pct = new_right.clamp(15, max_right.max(15));
                    }
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            app.dragging_divider = None;
        }
        MouseEventKind::ScrollUp => {
            if let Some(ref mut plan) = app.pending_plan {
                plan.selected_option = plan.selected_option.saturating_sub(1);
            } else if app.mode_picker.open {
                app.mode_picker.selected_target_idx =
                    app.mode_picker.selected_target_idx.saturating_sub(1);
            } else if UiRegions::contains(app.regions.chat_pane, col, row) {
                app.auto_scroll_chat = false;
                app.chat_scroll = app.chat_scroll.saturating_sub(3);
            } else if UiRegions::contains(app.regions.diff_pane, col, row) {
                app.diff_scroll = app.diff_scroll.saturating_sub(3);
            } else if UiRegions::contains(app.regions.sessions_pane, col, row) {
                app.active_session_idx = app.active_session_idx.saturating_sub(1);
            }
        }
        MouseEventKind::ScrollDown => {
            if let Some(ref mut plan) = app.pending_plan {
                if plan.selected_option < plan.alternatives.len() {
                    plan.selected_option += 1;
                }
            } else if app.mode_picker.open {
                let len = app.mode_picker.filtered_targets().len();
                if app.mode_picker.selected_target_idx + 1 < len {
                    app.mode_picker.selected_target_idx += 1;
                }
            } else if UiRegions::contains(app.regions.chat_pane, col, row) {
                app.chat_scroll = app.chat_scroll.saturating_add(3).min(app.chat_max_scroll);
                if app.chat_scroll >= app.chat_max_scroll {
                    app.auto_scroll_chat = true;
                }
            } else if UiRegions::contains(app.regions.diff_pane, col, row) {
                app.diff_scroll = app.diff_scroll.saturating_add(3);
            } else if UiRegions::contains(app.regions.sessions_pane, col, row)
                && app.active_session_idx + 1 < app.sessions.len()
            {
                app.active_session_idx += 1;
            }
        }
        _ => {}
    }
}

fn consent_reason_for(app: &AppState, decision: &RouteDecision) -> Option<String> {
    if app.config.routing_mode == RoutingMode::Single || app.manual_override.is_some() {
        return None;
    }
    match decision {
        RouteDecision::Decomposed { subtasks, .. } => {
            if app.config.router.confirm_multi_cli {
                Some(format!(
                    "Multi-CLI plan wants to run {} subtasks across providers",
                    subtasks.len()
                ))
            } else {
                None
            }
        }
        RouteDecision::Single { effort, target, .. } => {
            let expensive = app.config.router.confirm_expensive
                && is_expensive_model(&target.model, *effort);
            let switched = app.config.router.confirm_model_switch
                && app
                    .last_used_target
                    .as_deref()
                    .is_some_and(|prev| prev != target.display_id());

            match (expensive, switched) {
                (true, true) => Some(format!(
                    "Switching from {} -> {} ({} / expensive model)",
                    app.last_used_target.as_deref().unwrap_or("previous"),
                    target.display_id(),
                    effort
                )),
                (true, false) => Some(format!(
                    "Router selected high-cost/high-effort model: {} ({})",
                    target.display_id(),
                    effort
                )),
                (false, true) => Some(format!(
                    "Router wants to switch models: {} -> {}",
                    app.last_used_target.as_deref().unwrap_or("previous"),
                    target.display_id()
                )),
                (false, false) => None,
            }
        }
        RouteDecision::Council { .. } | RouteDecision::Pipeline { .. } => {
            // User explicitly selected Council or Pipeline mode -> run directly!
            None
        }
    }
}

fn handle_key(
    app: &mut AppState,
    key: KeyEvent,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    if app.setup_wizard.open {
        match key.code {
            KeyCode::Esc => {
                app.setup_wizard.open = false;
            }
            KeyCode::Backspace => {
                app.setup_wizard.step = app.setup_wizard.step.saturating_sub(1);
            }
            KeyCode::Char('r') if app.setup_wizard.step == 0 => {
                app.setup_infos = inspect_providers(&app.config);
            }
            KeyCode::Left if app.setup_wizard.step == 1 => {
                app.setup_wizard.routing_mode = app.setup_wizard.routing_mode.prev();
            }
            KeyCode::Right if app.setup_wizard.step == 1 => {
                app.setup_wizard.routing_mode = app.setup_wizard.routing_mode.next();
            }
            KeyCode::Right if app.setup_wizard.step == 0 => {
                app.setup_wizard.step = 1;
            }
            KeyCode::Char('p') | KeyCode::BackTab if app.setup_wizard.step == 1 => {
                app.setup_wizard.permission_mode = app.setup_wizard.permission_mode.next();
            }
            KeyCode::Up if app.setup_wizard.step == 2 => {
                app.setup_wizard.selected_router_idx =
                    app.setup_wizard.selected_router_idx.saturating_sub(1);
            }
            KeyCode::Down if app.setup_wizard.step == 2 => {
                if app.setup_wizard.selected_router_idx + 1
                    < app.setup_wizard.router_candidates.len()
                {
                    app.setup_wizard.selected_router_idx += 1;
                }
            }
            KeyCode::Char('1') if app.setup_wizard.step == 2 => {
                app.setup_wizard.confirm_model_switch = !app.setup_wizard.confirm_model_switch;
            }
            KeyCode::Char('2') if app.setup_wizard.step == 2 => {
                app.setup_wizard.confirm_expensive = !app.setup_wizard.confirm_expensive;
            }
            KeyCode::Char('3') if app.setup_wizard.step == 2 => {
                app.setup_wizard.confirm_multi_cli = !app.setup_wizard.confirm_multi_cli;
            }
            KeyCode::Enter => {
                if app.setup_wizard.step < 2 {
                    app.setup_wizard.step += 1;
                } else {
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
                    let mut cfg =
                        crate::setup::build_auto_config(&app.setup_infos, &agy_models, &oc_models);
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
                    let _ =
                        storage.update_session_mode(&app.active_session_id, app.permission_mode);
                    app.config = cfg;
                    app.setup_wizard.open = false;
                    app.status_message = saved_msg.clone();
                    app.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: saved_msg,
                    });
                }
            }
            _ => {}
        }
        return;
    }

    if app.mode_picker.open {
        match key.code {
            KeyCode::Esc => {
                app.mode_picker.open = false;
            }
            KeyCode::Left => {
                app.mode_picker.routing_mode = app.mode_picker.routing_mode.prev();
            }
            KeyCode::Right | KeyCode::Tab => {
                app.mode_picker.routing_mode = app.mode_picker.routing_mode.next();
            }
            KeyCode::BackTab => {
                app.mode_picker.permission_mode = app.mode_picker.permission_mode.next();
            }
            KeyCode::Up => {
                app.mode_picker.selected_target_idx =
                    app.mode_picker.selected_target_idx.saturating_sub(1);
                app.mode_picker.routing_mode = RoutingMode::Single;
            }
            KeyCode::Down => {
                let len = app.mode_picker.filtered_targets().len();
                if app.mode_picker.selected_target_idx + 1 < len {
                    app.mode_picker.selected_target_idx += 1;
                }
                app.mode_picker.routing_mode = RoutingMode::Single;
            }
            KeyCode::Backspace => {
                app.mode_picker.filter.pop();
                app.mode_picker.selected_target_idx = 0;
            }
            KeyCode::Char(c) => {
                app.mode_picker.filter.push(c);
                app.mode_picker.selected_target_idx = 0;
                app.mode_picker.routing_mode = RoutingMode::Single;
            }
            KeyCode::Enter => {
                app.config.routing_mode = app.mode_picker.routing_mode;
                app.permission_mode = app.mode_picker.permission_mode;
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
                let _ = app.config.save_global();
                app.mode_picker.open = false;
                let summary = match app.config.routing_mode {
                    RoutingMode::Multi => format!(
                        "Applied: MULTI (Specialist + Quota) | Perms: {}",
                        app.permission_mode.label()
                    ),
                    RoutingMode::Council => format!(
                        "Applied: COUNCIL (Parallel Multi-CLI + Synthesis) | Perms: {}",
                        app.permission_mode.label()
                    ),
                    RoutingMode::Pipeline => format!(
                        "Applied: PIPELINE (Build -> Cross-Provider Review) | Perms: {}",
                        app.permission_mode.label()
                    ),
                    RoutingMode::Single => format!(
                        "Applied: SINGLE-CLI ({}) | Perms: {}",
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
            _ => {}
        }
        return;
    }

    // Global shortcut: Esc stops active execution immediately (kills running child CLI)
    if key.code == KeyCode::Esc && app.busy {
        stop_active_execution(app);
        return;
    }

    // Global shortcut: F2 or Ctrl+O opens interactive Mode & Model selector
    if key.code == KeyCode::F(2)
        || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o'))
    {
        app.mode_picker = ModePickerState::from_config(
            &app.config,
            app.permission_mode,
            &app.discovered_models,
        );
        app.mode_picker.open = true;
        return;
    }

    // Global shortcut: F3 toggles mouse capture vs free terminal text selection
    if key.code == KeyCode::F(3) {
        app.mouse_capture = !app.mouse_capture;
        app.status_message = if app.mouse_capture {
            "Mouse clicks ON (hold Shift+drag to select text, or press F3)".to_string()
        } else {
            "Text-Select mode ON — drag freely to select/copy text (press F3 to re-enable mouse clicks)"
                .to_string()
        };
        return;
    }

    // Global shortcut: Shift+Tab quick-cycles permission mode (ASK -> CODE -> YOLO)
    if key.code == KeyCode::BackTab {
        app.permission_mode = app.permission_mode.next();
        let _ = storage.update_session_mode(&app.active_session_id, app.permission_mode);
        app.status_message = format!("Permission mode: {}", app.permission_mode.label());
        return;
    }

    if let Some(ref mut plan) = app.pending_plan {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                plan.selected_option = plan.selected_option.saturating_sub(1);
                return;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if plan.selected_option < plan.alternatives.len() {
                    plan.selected_option += 1;
                }
                return;
            }
            KeyCode::Enter => {
                let chosen = app.pending_plan.take().unwrap();
                let final_decision = if chosen.selected_option == 0 {
                    chosen.decision
                } else if let Some(alt) = chosen.alternatives.get(chosen.selected_option - 1) {
                    RouteDecision::Single {
                        effort: alt.effort,
                        target: alt.clone(),
                        reason: "User selected alternative model".to_string(),
                        routed_by: "user-alt".to_string(),
                    }
                } else {
                    chosen.decision
                };
                dispatch_execution(
                    app,
                    chosen.user_prompt,
                    final_decision,
                    storage,
                    registry,
                    quota,
                    bg_tx,
                );
                return;
            }
            KeyCode::Esc => {
                app.pending_plan = None;
                app.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: "Model switch / plan cancelled.".to_string(),
                });
                app.status_message = "Cancelled".to_string();
                return;
            }
            _ => return,
        }
    }

    if key.code == KeyCode::Tab {
        app.focus = app.focus.next();
        return;
    }

    match app.focus {
        FocusPane::Left => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.active_session_idx = app.active_session_idx.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.active_session_idx + 1 < app.sessions.len() {
                    app.active_session_idx += 1;
                }
            }
            KeyCode::Enter => {
                if let Some(s) = app.sessions.get(app.active_session_idx).cloned() {
                    let turns = storage.list_turns(&s.id).unwrap_or_default();
                    let cost = storage.session_cost(&s.id).unwrap_or(0.0);
                    app.load_session_turns(s, turns, cost);
                    app.focus = FocusPane::Center;
                }
            }
            KeyCode::Delete | KeyCode::Backspace | KeyCode::Char('d') => {
                delete_selected_session(app, storage);
            }
            _ => {}
        },
        FocusPane::Right => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.diff_scroll = app.diff_scroll.saturating_sub(2);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.diff_scroll = app.diff_scroll.saturating_add(2);
            }
            KeyCode::PageUp => {
                app.diff_scroll = app.diff_scroll.saturating_sub(15);
            }
            KeyCode::PageDown => {
                app.diff_scroll = app.diff_scroll.saturating_add(15);
            }
            KeyCode::Char('r') => {
                spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
            }
            _ => {}
        },
        FocusPane::Center => match key.code {
            KeyCode::PageUp => {
                app.auto_scroll_chat = false;
                app.chat_scroll = app.chat_scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                app.chat_scroll = app.chat_scroll.saturating_add(10).min(app.chat_max_scroll);
                if app.chat_scroll >= app.chat_max_scroll {
                    app.auto_scroll_chat = true;
                }
            }
            KeyCode::End => {
                app.auto_scroll_chat = true;
            }
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.input.push('\n');
            }
            KeyCode::Enter
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT) =>
            {
                app.input.push('\n');
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                app.input.push(c);
            }
            KeyCode::Enter => {
                let raw = app.input.trim().to_string();
                if raw.is_empty() {
                    return;
                }
                app.input.clear();
                app.auto_scroll_chat = true;

                if raw == "/stop" {
                    stop_active_execution(app);
                    return;
                }
                if raw == "/clear-queue" {
                    app.queued_prompts.clear();
                    app.status_message = "Cleared queued messages".to_string();
                    return;
                }

                if app.busy {
                    app.queued_prompts.push_back(raw);
                    app.status_message = format!(
                        "Queued side message ({}) — runs next (Esc to stop current)",
                        app.queued_prompts.len()
                    );
                    return;
                }

                if raw.starts_with('/') {
                    handle_slash_command(app, &raw, storage, quota, bg_tx);
                } else {
                    submit_prompt(app, raw, storage, registry, quota, bg_tx);
                }
            }
            _ => {}
        },
    }
}

fn delete_selected_session(app: &mut AppState, storage: &Storage) {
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
                text: crate::tui::state::build_usage_guide(&app.config, &app.setup_infos),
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

fn handle_slash_command(
    app: &mut AppState,
    cmd: &str,
    storage: &Storage,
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
        "/refresh" => {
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
            let last_reply = app.entries.iter().rev().find_map(|e| match e.kind {
                ChatEntryKind::Assistant { .. } => Some(e.text.clone()),
                _ => None,
            });
            match last_reply {
                Some(text) => {
                    let len = text.len();
                    app.status_message = format!("Copying {len} chars to clipboard...");
                    tokio::task::spawn_blocking(move || {
                        let _ = copy_to_clipboard(&text);
                    });
                }
                None => {
                    app.status_message = "No assistant reply to copy yet".to_string();
                }
            }
        }
        "/clear" => {
            app.entries.clear();
        }
        "/mode" => {
            if let Some(arg) = parts.get(1) {
                match arg.parse::<PermissionMode>() {
                    Ok(m) => {
                        app.permission_mode = m;
                        let _ = storage.update_session_mode(&app.active_session_id, m);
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
            let _ = app.config.save_global();
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: format!(
                    "Switched to SINGLE-CLI wrapper mode -> {} (saved to config).",
                    app.config.single_target.display_id()
                ),
            });
        }
        "/council" => {
            app.config.routing_mode = RoutingMode::Council;
            app.manual_override = None;
            let _ = app.config.save_global();
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: "Switched to COUNCIL mode — queries agy + claude + opencode in parallel and synthesizes (saved)."
                    .to_string(),
            });
        }
        "/pipeline" => {
            app.config.routing_mode = RoutingMode::Pipeline;
            app.manual_override = None;
            let _ = app.config.save_global();
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: "Switched to PIPELINE mode — specialist builds, second provider reviews answer + git diff (saved)."
                    .to_string(),
            });
        }
        "/multi" => {
            app.config.routing_mode = RoutingMode::Multi;
            app.manual_override = None;
            let _ = app.config.save_global();
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: format!(
                    "Switched to MULTI-PROVIDER routing mode (router: {}, saved to config).",
                    app.config.router.primary.display_id()
                ),
            });
        }
        "/routing" => {
            match parts.get(1).copied() {
                Some("single") => {
                    app.config.routing_mode = RoutingMode::Single;
                    app.manual_override = None;
                    if let Some(spec) = parts.get(2) {
                        app.config.single_target = app.config.parse_target_spec(
                            spec,
                            app.forced_effort.unwrap_or(EffortLevel::Medium),
                        );
                    }
                    let _ = app.config.save_global();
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
                    let _ = app.config.save_global();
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
            }
        }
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
        "/help" | "/guide" => {
            app.entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: crate::tui::state::build_usage_guide(&app.config, &app.setup_infos),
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

fn submit_prompt(
    app: &mut AppState,
    prompt: String,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    // Auto-title fresh session from first user prompt
    if app.entries.iter().all(|e| !matches!(e.kind, ChatEntryKind::User)) {
        let title: String = prompt.chars().take(36).collect();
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
        &prompt,
        None,
        None,
        None,
        &UsageStats::default(),
        0,
    );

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
    let quotas_cached = app.quotas.clone();

    let handle = tokio::spawn(async move {
        let quotas = if quotas_cached.is_empty() {
            qm.snapshot().await
        } else {
            quotas_cached
        };
        let router = Router::new(cfg, reg, qm);
        let decision = router
            .route(
                &prompt,
                &recent_ctx,
                &quotas,
                manual.as_ref(),
                forced_effort,
            )
            .await;
        let _ = tx.send(BgMsg::PlanReady {
            user_prompt: prompt,
            decision,
        });
    });
    app.active_abort = Some(handle.abort_handle());
}

fn stop_active_execution(app: &mut AppState) {
    if let Some(abort) = app.active_abort.take() {
        abort.abort();
    }
    let partial_sections: Vec<String> = app
        .live_streams
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| format!("### {} ({}:{})\n{}", s.title, s.provider, s.model, s.text.trim()))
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
            w.state = crate::orchestrator::executor::WorkerState::Failed;
            w.detail = Some("stopped".to_string());
        }
    }
    app.live_streams.clear();
    app.live_stream_index.clear();
    app.busy = false;
    app.busy_started_at = None;
    app.status_message = "Stopped execution".to_string();
}

fn dispatch_execution(
    app: &mut AppState,
    user_prompt: String,
    decision: RouteDecision,
    storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    app.busy = true;
    if app.busy_started_at.is_none() {
        app.busy_started_at = Some(Instant::now());
    }
    app.status_message = "Executing...".to_string();

    let cfg = app.config.clone();
    let st = storage.clone();
    let reg = registry.clone();
    let qm = quota.clone();
    let sid = app.active_session_id.clone();
    let mode = app.permission_mode;
    let ws = app.workspace.clone();
    let changed = app.git.changed_files.clone();
    let quotas = app.quotas.clone();
    let tx = bg_tx.clone();

    let handle = tokio::spawn(async move {
        let (etx, mut erx) = mpsc::unbounded_channel();
        let fwd_tx = tx.clone();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = erx.recv().await {
                let _ = fwd_tx.send(BgMsg::Exec(ev));
            }
        });

        let exec = Executor::new(cfg, st, reg, qm);
        if let Err(e) = exec
            .execute_decision(decision, &sid, &user_prompt, mode, ws, &changed, &quotas, etx)
            .await
        {
            let _ = tx.send(BgMsg::Exec(ExecEvent::Error(e.to_string())));
        }
        let _ = fwd.await;
    });
    app.active_abort = Some(handle.abort_handle());
}

fn copy_to_clipboard(text: &str) -> Result<&'static str> {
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
