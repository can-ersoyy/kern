pub mod input;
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
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode, RoutingMode};
use crate::git::{capture_git_snapshot, list_workspace_files, GitSnapshot};
use crate::orchestrator::executor::{ExecEvent, Executor};
use crate::orchestrator::router::{RouteDecision, Router};
use crate::providers::{
    discover_models, PermissionDecision, ProviderRegistry, StreamEvent, ToolPermissionRequest,
};
use crate::quota::{ProviderQuotaStatus, QuotaManager};
use crate::setup::inspect_providers;
use crate::storage::{Storage, UsageStats};
use crate::tui::state::{
    is_expensive_model, AppState, ChatEntry, ChatEntryKind, ConfigEditorState, ConsentKind,
    DividerDrag, FocusPane, ModePickerState, PendingPlan, SetupWizardState, UiRegions,
};

enum BgMsg {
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
    PermissionRequest {
        run_id: u64,
        request: ToolPermissionRequest,
    },
    Compacted {
        run_id: u64,
        summary: String,
        turn_count: usize,
        via: String,
    },
    Status(String),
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
    // Without this, terminals report Shift+Enter as a plain Enter. Must run before the
    // input thread starts, since the support query reads from the terminal.
    let enhanced_keys = matches!(supports_keyboard_enhancement(), Ok(true));
    if enhanced_keys {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Dedicated OS thread for crossterm input so we never block Tokio and immediately
    // drop high-frequency MouseEventKind::Moved floods that otherwise stall the event queue.
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
    let input_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let input_paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let input_stop_bg = input_stop.clone();
    let input_paused_bg = input_paused.clone();
    let input_thread = std::thread::spawn(move || {
        while !input_stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            if input_paused_bg.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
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

    let mut registry = registry;
    let mut quota = quota;
    let res = event_loop(
        &mut terminal,
        &mut app,
        storage,
        &mut registry,
        &mut quota,
        bg_tx,
        &mut bg_rx,
        &mut input_rx,
        enhanced_keys,
        &input_paused,
    )
    .await;

    input_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = input_thread.join();

    if enhanced_keys {
        execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags)?;
    }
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
        let all = discover_models(&registry).await;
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

#[allow(clippy::too_many_arguments)]
async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    storage: Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
    bg_rx: &mut mpsc::UnboundedReceiver<BgMsg>,
    input_rx: &mut mpsc::UnboundedReceiver<Event>,
    enhanced_keys: bool,
    input_paused: &Arc<std::sync::atomic::AtomicBool>,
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
                process_input_event(app, ev, &storage, registry, quota, &bg_tx);
                // Coalesce all queued input events (fast typing / mouse drag) before next draw
                while let Ok(more) = input_rx.try_recv() {
                    process_input_event(app, more, &storage, registry, quota, &bg_tx);
                }
                dirty = true;
            }
            Some(msg) = bg_rx.recv() => {
                handle_bg_msg(app, msg, &storage, registry, quota, &bg_tx);
                // Coalesce bursts of stream deltas into one smooth frame
                while let Ok(more) = bg_rx.try_recv() {
                    handle_bg_msg(app, more, &storage, registry, quota, &bg_tx);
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

        if app.config_editor.open_external_requested {
            app.config_editor.open_external_requested = false;
            run_external_config_editor(
                terminal,
                app,
                &storage,
                registry,
                quota,
                &bg_tx,
                enhanced_keys,
                input_paused,
            )?;
            dirty = true;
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

#[allow(clippy::too_many_arguments)]
fn run_external_config_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
    storage: &Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
    enhanced_keys: bool,
    input_paused: &Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    let path = app.config_editor.path.clone();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !path.exists() || app.config_editor.dirty {
        let _ = std::fs::write(&path, app.config_editor.buffer.text());
    }

    // Pause input reader thread before handing terminal stdin to external editor
    input_paused.store(true, std::sync::atomic::Ordering::Release);
    std::thread::sleep(Duration::from_millis(65));

    if enhanced_keys {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();

    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if crate::setup::find_in_path("nano").is_some() {
                "nano".to_string()
            } else {
                "vi".to_string()
            }
        });

    let mut parts = editor.split_whitespace();
    let bin = parts.next().unwrap_or("vi");
    let extra_args: Vec<&str> = parts.collect();
    let status = StdCommand::new(bin).args(extra_args).arg(&path).status();

    // Restore TUI terminal state
    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableBracketedPaste
    );
    if app.mouse_capture {
        let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
    }
    if enhanced_keys {
        let _ = execute!(
            terminal.backend_mut(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _ = terminal.clear();
    input_paused.store(false, std::sync::atomic::Ordering::Release);

    match status {
        Ok(st) if st.success() => match std::fs::read_to_string(&path) {
            Ok(raw) => match toml::from_str::<Config>(&raw) {
                Ok(new_cfg) => {
                    apply_reloaded_config(app, new_cfg, storage, registry, quota, bg_tx);
                    app.config_editor.open = false;
                }
                Err(e) => {
                    app.config_editor.buffer.clear();
                    app.config_editor.buffer.insert(&raw);
                    app.config_editor.buffer.move_to_start();
                    app.config_editor.error = Some(e.to_string());
                    app.config_editor.dirty = true;
                }
            },
            Err(e) => {
                app.config_editor.error = Some(format!("Failed to read {}: {e}", path.display()));
            }
        },
        Ok(st) => {
            app.config_editor.error = Some(format!("Editor '{bin}' exited with {st}"));
        }
        Err(e) => {
            app.config_editor.error = Some(format!("Failed to launch '{bin}': {e}"));
        }
    }

    Ok(())
}

fn apply_reloaded_config(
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

fn process_input_event(
    app: &mut AppState,
    ev: Event,
    storage: &Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    match ev {
        Event::Key(key) => handle_key(app, key, storage, registry, quota, bg_tx),
        Event::Mouse(mouse) => handle_mouse(app, mouse, storage),
        Event::Paste(text) => {
            if app.config_editor.open {
                app.config_editor.buffer.insert(&text);
                app.config_editor.dirty = true;
                app.config_editor.error = None;
            } else {
                app.focus = FocusPane::Center;
                app.input.insert(&text);
            }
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
                text: format!(
                    "[compacted {turn_count} turn(s) via {via}]\n{summary}"
                ),
            });
        }
        BgMsg::PermissionRequest { run_id, request } => {
            if run_id != app.current_run_id {
                let _ = request.reply.send(PermissionDecision::Deny);
                return;
            }
            let tool_key = format!("{}:{}", request.provider, request.tool_name);
            if app.allowed_session_tools.contains(&tool_key) {
                let _ = request.reply.send(PermissionDecision::AllowSession);
                return;
            }
            app.status_message = format!(
                "Permission requested for {} ({}) — y: allow, a: session, n: deny",
                request.tool_name, request.provider
            );
            app.pending_permission = Some(request);
        }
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
        }
        },
    }
}

fn handle_mouse(app: &mut AppState, mouse: MouseEvent, storage: &Storage) {
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if app.setup_wizard.open || app.pending_permission.is_some() {
                return;
            }
            if app.config_editor.open {
                if !UiRegions::contains(app.regions.config_editor_modal, col, row) {
                    app.config_editor.open = false;
                }
                return;
            }

            if let Some(ref mut plan) = app.pending_plan {
                if !UiRegions::contains(app.regions.consent_modal, col, row) {
                    cancel_pending_plan(app);
                    return;
                }
                if UiRegions::contains(app.regions.consent_list_pane, col, row) {
                    let total_opts = 1 + plan.alternatives.len();
                    let visible_rows = app
                        .regions
                        .consent_list_pane
                        .height
                        .saturating_sub(2)
                        .max(1) as usize;
                    let sel = plan.selected_option.min(total_opts.saturating_sub(1));
                    let start_idx = sel.saturating_sub(visible_rows / 2);
                    let inner_y = row.saturating_sub(app.regions.consent_list_pane.y + 1) as usize;
                    let clicked = start_idx + inner_y;
                    if clicked < total_opts {
                        plan.selected_option = clicked;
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
                } else if UiRegions::contains(app.regions.mode_tier_row, col, row) {
                    let mut probe = app.config.clone();
                    probe.tier = app.mode_picker.tier.clone();
                    app.mode_picker.tier = probe.next_tier();
                    app.mode_picker
                        .rebuild_targets(&app.config, &app.discovered_models);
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

            if app.diff_zoomed {
                if !UiRegions::contains(app.regions.diff_zoom_modal, col, row) {
                    app.diff_zoomed = false;
                    return;
                }
                if UiRegions::contains(app.regions.diff_back_bar, col, row) {
                    app.diff_selected_file = None;
                    app.diff_scroll = 0;
                    app.diff_hscroll = 0;
                } else if UiRegions::contains(app.regions.diff_files_pane, col, row) {
                    select_diff_file_at_row(app, row);
                }
                return;
            }

            // Check if clicking near Left|Center or Center|Right pane borders to drag-resize
            if UiRegions::contains(app.regions.body_area, col, row) {
                if app.regions.left_pane.width > 0
                    && col.abs_diff(app.regions.left_pane.right()) <= 1
                {
                    app.dragging_divider = Some(DividerDrag::LeftCenter);
                    return;
                }
                if app.regions.right_pane.width > 0 && col.abs_diff(app.regions.right_pane.x) <= 1 {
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
                if app.busy {
                    app.status_message =
                        "Stop current run (Esc) before switching sessions".to_string();
                    return;
                }
                let sess_visible_rows = app
                    .regions
                    .sessions_pane
                    .height
                    .saturating_sub(2)
                    .max(1) as usize;
                let sel = app
                    .active_session_idx
                    .min(app.sessions.len().saturating_sub(1));
                let start_idx = sel.saturating_sub(sess_visible_rows / 2);
                let inner_y = row.saturating_sub(app.regions.sessions_pane.y + 1) as usize;
                let clicked = start_idx + inner_y;
                if clicked < app.sessions.len() {
                    app.active_session_idx = clicked;
                    app.confirm_delete_session_id = None;
                    if let Some(s) = app.sessions.get(clicked).cloned() {
                        let turns = storage.list_turns(&s.id).unwrap_or_default();
                        let cost = storage.session_cost(&s.id).unwrap_or(0.0);
                        app.load_session_turns(s, turns, cost);
                    }
                }
                // Keep focus on Center so typing immediately after clicking a session enters the prompt!
                app.focus = FocusPane::Center;
            } else if UiRegions::contains(app.regions.quotas_pane, col, row) {
                app.focus = FocusPane::Left;
            } else if UiRegions::contains(app.regions.chat_pane, col, row)
                || UiRegions::contains(app.regions.input_pane, col, row)
            {
                app.focus = FocusPane::Center;
            } else if UiRegions::contains(app.regions.diff_back_bar, col, row) {
                app.focus = FocusPane::Right;
                app.diff_selected_file = None;
                app.diff_scroll = 0;
                app.diff_hscroll = 0;
            } else if UiRegions::contains(app.regions.diff_files_pane, col, row) {
                app.focus = FocusPane::Right;
                select_diff_file_at_row(app, row);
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
            if app.config_editor.open {
                app.config_editor.buffer.page_up(3);
            } else if let Some(ref mut plan) = app.pending_plan {
                plan.selected_option = plan.selected_option.saturating_sub(1);
            } else if app.mode_picker.open {
                app.mode_picker.selected_target_idx =
                    app.mode_picker.selected_target_idx.saturating_sub(1);
            } else if UiRegions::contains(app.regions.chat_pane, col, row) {
                app.auto_scroll_chat = false;
                app.chat_scroll = app.chat_scroll.saturating_sub(3);
            } else if app.diff_zoomed
                || UiRegions::contains(app.regions.diff_pane, col, row)
            {
                if app.diff_selected_file.is_none() {
                    app.diff_file_cursor = app.diff_file_cursor.saturating_sub(1);
                } else {
                    app.diff_scroll = app.diff_scroll.saturating_sub(3);
                }
            } else if UiRegions::contains(app.regions.sessions_pane, col, row) {
                app.active_session_idx = app.active_session_idx.saturating_sub(1);
            }
        }
        MouseEventKind::ScrollDown => {
            if app.config_editor.open {
                app.config_editor.buffer.page_down(3);
            } else if let Some(ref mut plan) = app.pending_plan {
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
            } else if app.diff_zoomed
                || UiRegions::contains(app.regions.diff_pane, col, row)
            {
                if app.diff_selected_file.is_none() {
                    if app.diff_file_cursor + 1 < app.git.files.len() {
                        app.diff_file_cursor += 1;
                    }
                } else {
                    app.diff_scroll = app.diff_scroll.saturating_add(3).min(app.diff_max_scroll);
                }
            } else if UiRegions::contains(app.regions.sessions_pane, col, row)
                && app.active_session_idx + 1 < app.sessions.len()
            {
                app.active_session_idx += 1;
            }
        }
        _ => {}
    }
}

fn select_diff_file_at_row(app: &mut AppState, row: u16) {
    let total_files = app.git.files.len();
    if total_files == 0 {
        return;
    }
    let visible_rows = app.regions.diff_files_pane.height.max(1) as usize;
    let sel = app.diff_file_cursor.min(total_files - 1);
    let start_row = sel.saturating_sub(visible_rows / 2);
    let inner_y = row.saturating_sub(app.regions.diff_files_pane.y) as usize;
    let clicked = start_row + inner_y;
    if clicked < total_files {
        app.diff_file_cursor = clicked;
        app.diff_selected_file = Some(clicked);
        app.diff_scroll = 0;
        app.diff_hscroll = 0;
    }
}

fn cancel_pending_plan(app: &mut AppState) {
    if let Some(plan) = app.pending_plan.take() {
        // Remove the uncommitted trailing user bubble and restore it to the input box so the user can edit/resend.
        if matches!(app.entries.last(), Some(e) if matches!(e.kind, ChatEntryKind::User) && e.text == plan.user_prompt) {
            app.entries.pop();
        }
        if app.input.is_empty() {
            app.input.insert(&plan.user_prompt);
        }
        app.status_message = "Plan cancelled — prompt restored to input box".to_string();
    }
}

fn consent_reason_for(app: &AppState, decision: &RouteDecision) -> Option<(ConsentKind, String)> {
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

fn handle_key(
    app: &mut AppState,
    key: KeyEvent,
    storage: &Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    if key.kind == KeyEventKind::Release {
        return;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    if app.pending_permission.is_some() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some(req) = app.pending_permission.take() {
                    app.status_message = format!("Allowed {}", req.tool_name);
                    let _ = req.reply.send(PermissionDecision::AllowOnce);
                }
            }
            KeyCode::Char('a') => {
                if let Some(req) = app.pending_permission.take() {
                    let key = format!("{}:{}", req.provider, req.tool_name);
                    app.allowed_session_tools.insert(key);
                    app.status_message = format!("Allowed {} for this session", req.tool_name);
                    let _ = req.reply.send(PermissionDecision::AllowSession);
                }
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                if let Some(req) = app.pending_permission.take() {
                    app.status_message = format!("Denied {}", req.tool_name);
                    let _ = req.reply.send(PermissionDecision::Deny);
                }
            }
            _ => {}
        }
        return;
    }

    if app.config_editor.open {
        handle_config_editor_key(app, key, storage, registry, quota, bg_tx);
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
                    cfg.tier = app.config.tier.clone();
                    cfg.model_tiers = app.config.model_tiers.clone();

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
            KeyCode::F(4) => {
                let mut probe = app.config.clone();
                probe.tier = app.mode_picker.tier.clone();
                app.mode_picker.tier = probe.next_tier();
                app.mode_picker
                    .rebuild_targets(&app.config, &app.discovered_models);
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
                let _ = app.config.save_global();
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
            _ => {}
        }
        return;
    }

    if app.diff_zoomed {
        match key.code {
            KeyCode::Char('z') | KeyCode::F(7) => {
                app.diff_zoomed = false;
            }
            KeyCode::Esc => {
                if app.diff_selected_file.is_some() {
                    app.diff_selected_file = None;
                    app.diff_scroll = 0;
                    app.diff_hscroll = 0;
                } else {
                    app.diff_zoomed = false;
                }
            }
            _ => handle_diff_key(app, key, quota, bg_tx),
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

    // Global shortcut: F4 cycles the model tier
    if key.code == KeyCode::F(4) {
        let next = app.config.next_tier();
        set_tier(app, next);
        return;
    }

    // Global shortcut: F5 toggles Left pane (Sessions / Limits)
    if key.code == KeyCode::F(5) {
        app.show_left_pane = !app.show_left_pane;
        if !app.show_left_pane && app.focus == FocusPane::Left {
            app.focus = FocusPane::Center;
        }
        app.status_message = if app.show_left_pane {
            "Left pane shown (F5 to hide)".to_string()
        } else {
            "Left pane hidden (F5 to show)".to_string()
        };
        return;
    }

    // Global shortcut: F6 toggles Right pane (Workers / Diff)
    if key.code == KeyCode::F(6) {
        app.show_right_pane = !app.show_right_pane;
        if !app.show_right_pane && app.focus == FocusPane::Right {
            app.focus = FocusPane::Center;
        }
        app.status_message = if app.show_right_pane {
            "Right pane shown (F6 to hide)".to_string()
        } else {
            "Right pane hidden (F6 to show)".to_string()
        };
        return;
    }

    // Global shortcut: F7 toggles zoomed Diff viewer
    if key.code == KeyCode::F(7) {
        app.diff_zoomed = !app.diff_zoomed;
        return;
    }

    // Global shortcut: Ctrl+Y copies latest assistant reply (or open file diff in Right pane)
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('y') {
        copy_active_content(app, bg_tx);
        return;
    }

    // Global shortcut: F8 opens in-app config.toml editor
    if key.code == KeyCode::F(8) {
        app.config_editor = ConfigEditorState::open_from_config(&app.config);
        return;
    }

    // Global shortcut: Shift+Tab quick-cycles permission mode (PLAN -> CODE -> YOLO)
    if key.code == KeyCode::BackTab
        || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
    {
        app.permission_mode = app.permission_mode.next();
        app.config.default_mode = app.permission_mode;
        let _ = storage.update_session_mode(&app.active_session_id, app.permission_mode);
        let _ = app.config.save_global();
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
            KeyCode::Char('a') => {
                let chosen = app.pending_plan.take().unwrap();
                match chosen.consent_kind {
                    ConsentKind::ModelSwitch => app.config.router.confirm_model_switch = false,
                    ConsentKind::Expensive => app.config.router.confirm_expensive = false,
                    ConsentKind::ExpensiveAndSwitch => {
                        app.config.router.confirm_expensive = false;
                        app.config.router.confirm_model_switch = false;
                    }
                    ConsentKind::MultiCli => app.config.router.confirm_multi_cli = false,
                }
                let _ = app.config.save_global();
                dispatch_execution(
                    app,
                    chosen.user_prompt,
                    chosen.decision,
                    storage,
                    registry,
                    quota,
                    bg_tx,
                );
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
                cancel_pending_plan(app);
                return;
            }
            _ => return,
        }
    }

    if key.code == KeyCode::Tab {
        if app.focus == FocusPane::Center && app.autocomplete.is_some() {
            app.accept_autocomplete();
            app.refresh_autocomplete();
            return;
        }
        app.confirm_delete_session_id = None;
        let mut next = app.focus.next();
        for _ in 0..3 {
            let visible = match next {
                FocusPane::Center => true,
                FocusPane::Left => app.regions.left_pane.width > 0,
                FocusPane::Right => app.regions.right_pane.width > 0,
            };
            if visible {
                break;
            }
            next = next.next();
        }
        app.focus = next;
        return;
    }

    match app.focus {
        FocusPane::Left => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.confirm_delete_session_id = None;
                app.active_session_idx = app.active_session_idx.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.confirm_delete_session_id = None;
                if app.active_session_idx + 1 < app.sessions.len() {
                    app.active_session_idx += 1;
                }
            }
            KeyCode::Enter => {
                app.confirm_delete_session_id = None;
                if app.busy {
                    app.status_message =
                        "Stop current run (Esc) before switching sessions".to_string();
                } else if let Some(s) = app.sessions.get(app.active_session_idx).cloned() {
                    let turns = storage.list_turns(&s.id).unwrap_or_default();
                    let cost = storage.session_cost(&s.id).unwrap_or(0.0);
                    app.load_session_turns(s, turns, cost);
                    app.focus = FocusPane::Center;
                }
            }
            KeyCode::Delete | KeyCode::Char('d') => {
                if app.busy {
                    app.status_message =
                        "Stop current run (Esc) before deleting sessions".to_string();
                } else if let Some(target) = app.sessions.get(app.active_session_idx) {
                    if app.confirm_delete_session_id.as_deref() == Some(target.id.as_str()) {
                        app.confirm_delete_session_id = None;
                        delete_selected_session(app, storage);
                    } else {
                        app.confirm_delete_session_id = Some(target.id.clone());
                        app.status_message = format!(
                            "Press d/Delete again to delete '{}' (Esc to cancel)",
                            target.title
                        );
                    }
                }
            }
            KeyCode::Esc => {
                app.confirm_delete_session_id = None;
                app.focus = FocusPane::Center;
            }
            _ => {
                app.confirm_delete_session_id = None;
            }
        },
        FocusPane::Right => handle_diff_key(app, key, quota, bg_tx),
        FocusPane::Center => {
            if let Some(ref mut ac) = app.autocomplete {
                match key.code {
                    KeyCode::Esc => {
                        app.autocomplete = None;
                        return;
                    }
                    KeyCode::Up => {
                        ac.selected_idx = ac.selected_idx.saturating_sub(1);
                        return;
                    }
                    KeyCode::Down => {
                        if ac.selected_idx + 1 < ac.items.len() {
                            ac.selected_idx += 1;
                        }
                        return;
                    }
                    KeyCode::Enter => {
                        let exact_slash = ac.kind
                            == crate::tui::state::AutocompleteKind::SlashCommand
                            && ac
                                .items
                                .get(ac.selected_idx)
                                .is_some_and(|i| i.label == app.input.text().trim());
                        if !exact_slash {
                            app.accept_autocomplete();
                            app.refresh_autocomplete();
                            return;
                        }
                        app.autocomplete = None;
                    }
                    _ => {}
                }
            }
            if edit_prompt(app, key) {
                app.refresh_autocomplete();
            } else if key.code == KeyCode::Enter {
                app.autocomplete = None;
                send_prompt(app, storage, registry, quota, bg_tx);
            }
        }
    }
}

fn handle_diff_key(
    app: &mut AppState,
    key: KeyEvent,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    // View 1: Source Control file list
    if app.diff_selected_file.is_none() {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                app.diff_file_cursor = app.diff_file_cursor.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.diff_file_cursor + 1 < app.git.files.len() {
                    app.diff_file_cursor += 1;
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if !app.git.files.is_empty() {
                    let idx = app.diff_file_cursor.min(app.git.files.len() - 1);
                    app.diff_selected_file = Some(idx);
                    app.diff_scroll = 0;
                    app.diff_hscroll = 0;
                }
            }
            KeyCode::Char('z') => {
                app.diff_zoomed = !app.diff_zoomed;
            }
            KeyCode::Char('r') => {
                spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
                app.status_message = "Refreshing git diff & quotas...".to_string();
            }
            KeyCode::Esc => {
                app.focus = FocusPane::Center;
            }
            _ => {}
        }
        return;
    }

    // View 2: Single-file Diff viewer
    match key.code {
        KeyCode::Backspace => {
            app.diff_selected_file = None;
            app.diff_scroll = 0;
            app.diff_hscroll = 0;
        }
        KeyCode::Esc => {
            app.diff_selected_file = None;
            app.diff_scroll = 0;
            app.diff_hscroll = 0;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.diff_scroll = app.diff_scroll.saturating_sub(2);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.diff_scroll = app.diff_scroll.saturating_add(2).min(app.diff_max_scroll);
        }
        KeyCode::PageUp => {
            app.diff_scroll = app.diff_scroll.saturating_sub(15);
        }
        KeyCode::PageDown => {
            app.diff_scroll = app.diff_scroll.saturating_add(15).min(app.diff_max_scroll);
        }
        KeyCode::Home | KeyCode::Char('g') => {
            app.diff_scroll = 0;
            app.diff_hscroll = 0;
        }
        KeyCode::End | KeyCode::Char('G') => {
            app.diff_scroll = app.diff_max_scroll;
        }
        KeyCode::Left | KeyCode::Char('h') => {
            app.diff_wrap = false;
            app.diff_hscroll = app.diff_hscroll.saturating_sub(4);
        }
        KeyCode::Right | KeyCode::Char('l') => {
            app.diff_wrap = false;
            app.diff_hscroll = app.diff_hscroll.saturating_add(4);
        }
        KeyCode::Char('w') => {
            app.diff_wrap = !app.diff_wrap;
            app.diff_hscroll = 0;
            app.status_message = if app.diff_wrap {
                "Diff line wrap: ON".to_string()
            } else {
                "Diff line wrap: OFF (use h/l or ←/→ to pan)".to_string()
            };
        }
        KeyCode::Char('z') => {
            app.diff_zoomed = !app.diff_zoomed;
        }
        KeyCode::Char(']') | KeyCode::Char('n') => {
            app.select_next_diff_file();
        }
        KeyCode::Char('[') | KeyCode::Char('p') => {
            app.select_prev_diff_file();
        }
        KeyCode::Char('r') => {
            spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
            app.status_message = "Refreshing git diff & quotas...".to_string();
        }
        _ => {}
    }
}

fn handle_config_editor_key(
    app: &mut AppState,
    key: KeyEvent,
    storage: &Storage,
    registry: &mut Arc<ProviderRegistry>,
    quota: &mut Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        KeyCode::Esc => {
            app.config_editor.open = false;
            app.status_message = "Closed config editor".to_string();
        }
        KeyCode::Char('s') if ctrl => {
            let raw = app.config_editor.buffer.text().to_string();
            match toml::from_str::<Config>(&raw) {
                Ok(new_cfg) => {
                    let path = app.config_editor.path.clone();
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    match std::fs::write(&path, &raw) {
                        Ok(()) => {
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
        KeyCode::Char('e') if ctrl => {
            app.config_editor.open_external_requested = true;
        }
        KeyCode::PageUp => app.config_editor.buffer.page_up(12),
        KeyCode::PageDown => app.config_editor.buffer.page_down(12),
        KeyCode::Home => app.config_editor.buffer.home(),
        KeyCode::End => app.config_editor.buffer.end(),
        KeyCode::Left if ctrl || alt => app.config_editor.buffer.word_left(),
        KeyCode::Right if ctrl || alt => app.config_editor.buffer.word_right(),
        KeyCode::Left => app.config_editor.buffer.left(),
        KeyCode::Right => app.config_editor.buffer.right(),
        KeyCode::Up => app.config_editor.buffer.up(),
        KeyCode::Down => app.config_editor.buffer.down(),
        KeyCode::Delete => {
            app.config_editor.buffer.delete();
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Backspace if ctrl || alt => {
            app.config_editor.buffer.delete_word();
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Backspace => {
            app.config_editor.buffer.backspace();
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Char('a') if ctrl && !alt => app.config_editor.buffer.home(),
        KeyCode::Char('k') if ctrl && !alt => {
            app.config_editor.buffer.delete_to_line_end();
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Char('u') if ctrl && !alt => {
            app.config_editor.buffer.delete_to_line_start();
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Char('w') if ctrl && !alt => {
            app.config_editor.buffer.delete_word();
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Tab => {
            app.config_editor.buffer.insert("  ");
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Enter => {
            app.config_editor.buffer.insert_char('\n');
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        KeyCode::Char(c) if ctrl == alt => {
            app.config_editor.buffer.insert_char(c);
            app.config_editor.dirty = true;
            app.config_editor.error = None;
        }
        _ => {}
    }
}

/// Applies an editing or scrolling key to the chat pane. Returns false if the key was not used.
fn edit_prompt(app: &mut AppState, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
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
        KeyCode::End if ctrl || app.input.is_empty() => app.auto_scroll_chat = true,
        KeyCode::End => app.input.end(),
        KeyCode::Home => app.input.home(),
        KeyCode::Left if ctrl || alt => app.input.word_left(),
        KeyCode::Right if ctrl || alt => app.input.word_right(),
        KeyCode::Left => app.input.left(),
        KeyCode::Right => app.input.right(),
        KeyCode::Up => {
            if app.input.is_empty()
                || (app.history_cursor.is_some() && !app.input.text().contains('\n'))
            {
                if !app.history_prev() {
                    app.input.up();
                }
            } else {
                app.input.up();
            }
        }
        KeyCode::Down => {
            if app.history_cursor.is_some() && !app.input.text().contains('\n') {
                app.history_next();
            } else {
                app.input.down();
            }
        }
        KeyCode::Delete => {
            app.history_cursor = None;
            app.input.delete();
        }
        KeyCode::Backspace if ctrl || alt => {
            app.history_cursor = None;
            app.input.delete_word();
        }
        KeyCode::Backspace => {
            app.history_cursor = None;
            app.input.backspace();
        }
        KeyCode::Char('a') if ctrl && !alt => app.input.home(),
        KeyCode::Char('e') if ctrl && !alt => app.input.end(),
        // Legacy terminals send Ctrl+Backspace as Ctrl+H.
        KeyCode::Char('w' | 'h') if ctrl && !alt => {
            app.history_cursor = None;
            app.input.delete_word();
        }
        KeyCode::Char('u') if ctrl && !alt => {
            app.history_cursor = None;
            app.input.delete_to_line_start();
        }
        KeyCode::Char('k') if ctrl && !alt => {
            app.history_cursor = None;
            app.input.delete_to_line_end();
        }
        KeyCode::Char('b') if alt && !ctrl => app.input.word_left(),
        KeyCode::Char('f') if alt && !ctrl => app.input.word_right(),
        KeyCode::Char('j') if ctrl => {
            app.history_cursor = None;
            app.input.insert_char('\n');
        }
        KeyCode::Enter if shift || alt => {
            app.history_cursor = None;
            app.input.insert_char('\n');
        }
        // Ctrl+Alt together is AltGr on some layouts and types a real character.
        KeyCode::Char(c) if ctrl == alt => {
            app.history_cursor = None;
            app.input.insert_char(c);
        }
        KeyCode::Enter => return app.input.continue_line(),
        _ => return false,
    }
    true
}

fn send_prompt(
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
    app.push_prompt_history(&raw);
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
        handle_slash_command(app, &raw, storage, registry, quota, bg_tx);
    } else {
        submit_prompt(app, raw, storage, registry, quota, bg_tx);
    }
}

fn set_tier(app: &mut AppState, tier: Option<String>) {
    app.config.tier = tier;
    let saved = app.config.save_global();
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
                        let _ = app.config.save_global();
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
            let mut msg = format!(
                "Switched to SINGLE-CLI wrapper mode -> {} (saved to config).",
                app.config.single_target.display_id()
            );
            if let Some(ref tier_name) = app.config.tier {
                if !app
                    .config
                    .allows(&app.config.single_target.provider, &app.config.single_target.model)
                {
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

fn spawn_compact_session(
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
        let target = crate::orchestrator::router::select_balanced_target(
            &cfg,
            &quotas,
            EffortLevel::Low,
        );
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
            };
            match adapter.run_turn("compact", req, stx).await {
                Ok(out) if out.error_message.is_none() && !out.final_text.trim().is_empty() => {
                    let _ = st.record_usage(&target.provider, &target.model, Some(&sid), &out.usage);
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

fn submit_prompt(
    app: &mut AppState,
    prompt: String,
    _storage: &Storage,
    registry: &Arc<ProviderRegistry>,
    quota: &Arc<QuotaManager>,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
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

fn stop_active_execution(app: &mut AppState) {
    app.current_run_id = app.current_run_id.wrapping_add(1);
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
                let _ = perm_fwd_tx.send(BgMsg::PermissionRequest { run_id, request });
            }
        });

        let exec = Executor::new(cfg, st, reg, qm).with_permission_tx(Some(ptx));
        if let Err(e) = exec
            .execute_decision(decision, &sid, &user_prompt, mode, ws, &changed, &quotas, etx)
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

fn copy_active_content(app: &mut AppState, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let (label, text_opt) = if let (true, Some(idx)) = (
        app.focus == FocusPane::Right || app.diff_zoomed,
        app.diff_selected_file,
    ) {
        let diff_text = app.git.files.get(idx).map(|f| {
            f.lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });
        ("file diff", diff_text)
    } else {
        let last_reply = app.entries.iter().rev().find_map(|e| match e.kind {
            ChatEntryKind::Assistant { .. } => Some(e.text.clone()),
            _ => None,
        });
        ("reply", last_reply)
    };

    match text_opt {
        Some(text) if !text.is_empty() => {
            let len = text.len();
            app.status_message = format!("Copying {label} ({len} chars)...");
            let tx = bg_tx.clone();
            tokio::task::spawn_blocking(move || {
                let msg = match copy_to_clipboard(&text) {
                    Ok(tool) => format!("Copied {label} ({len} chars) via {tool}"),
                    Err(e) => format!("Copy failed: {e}"),
                };
                let _ = tx.send(BgMsg::Status(msg));
            });
        }
        _ => {
            app.status_message = format!("No {label} to copy yet (press F3 to drag-select text)");
        }
    }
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
