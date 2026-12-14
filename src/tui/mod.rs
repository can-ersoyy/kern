mod markdown;
mod theme;
pub mod ui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command as StdCommand;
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

use crate::agents::AgentState;
use crate::app::agents;
use crate::app::controller::*;
use crate::app::state::{
    AppState, ChatSelection, ConfigEditorState, DividerDrag, FocusPane, ModePickerState, SidebarRow, TopChip,
    UiRegions,
};
use crate::app::steer;
use crate::config::{Config, RoutingMode};
use crate::providers::{PermissionDecision, ProviderRegistry};
use crate::quota::QuotaManager;
use crate::setup::inspect_providers;
use crate::storage::Storage;

pub async fn run_tui(
    workspace: PathBuf,
    config: Config,
    first_run: bool,
    resume_query: Option<String>,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
) -> Result<()> {
    let mut app = load_state(&workspace, &config, first_run, resume_query, &storage)?;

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
    app.keyboard_release_events = enhanced_keys;
    if enhanced_keys {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(enhanced_key_flags())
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

/// Keyboard enhancements pushed at startup: Shift+Enter detection, plus key release events
/// that hands-free hold-to-talk relies on.
fn enhanced_key_flags() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        // Without this, Space and modifier (Ctrl) releases are never reported, so
        // push-to-talk could not detect the key being let go.
        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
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
    // Limits drift while CLIs work, here and elsewhere; check them now and then.
    let mut quota_tick = tokio::time::interval(Duration::from_secs(10));
    quota_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;

    loop {
        if dirty {
            terminal.draw(|f| ui::render(f, app))?;
            dirty = false;
            if let Some(text) = app.selection_to_copy.take() {
                copy_text(app, &bg_tx, "selection", text);
                dirty = true;
            }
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
            _ = quota_tick.tick() => {
                let max_age = quota_max_age(app);
                refresh_quotas_if_older(app, quota, &bg_tx, max_age);
            }
            _ = spinner_tick.tick() => {
                crate::app::voice::enforce_limit(app, &bg_tx);
                if app.busy
                    || app.agents_running()
                    || app.voice.is_active()
                    || app.voice_setup.installing
                {
                    app.spinner_frame = app.spinner_frame.wrapping_add(1);
                    dirty = true;
                }
            }
        }

        if let Some(text) = app.osc52.take() {
            write!(
                terminal.backend_mut(),
                "\x1b]52;c;{}\x07",
                base64(text.as_bytes())
            )?;
            io::Write::flush(terminal.backend_mut())?;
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
            PushKeyboardEnhancementFlags(enhanced_key_flags())
        );
    }
    let _ = terminal.clear();
    input_paused.store(false, std::sync::atomic::Ordering::Release);

    match status {
        Ok(st) if st.success() => match std::fs::read_to_string(&path) {
            Ok(raw) => match toml::from_str::<Config>(&raw)
                .map_err(anyhow::Error::from)
                .and_then(|_| Config::load(&app.workspace))
            {
                Ok((new_cfg, _)) => {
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
        Event::Mouse(mouse) => handle_mouse(app, mouse, storage, bg_tx),
        Event::Paste(text) => {
            if app.config_editor.open {
                app.config_editor.buffer.insert(&text);
                app.config_editor.dirty = true;
                app.config_editor.error = None;
            } else if app.mode_picker.open {
                app.mode_picker.filter.push_str(text.trim());
                app.mode_picker.selected_target_idx = 0;
            } else if app.permissions.is_empty()
                && app.questions.is_empty()
                && app.pending_plan.is_none()
                && !app.setup_wizard.open
            {
                app.focus = FocusPane::Center;
                app.input.insert(&text);
            }
        }
        Event::Resize(_, _) => {}
        _ => {}
    }
}

fn handle_mouse(
    app: &mut AppState,
    mouse: MouseEvent,
    storage: &Storage,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            app.chat_selection = None;
            if !app.questions.is_empty() {
                click_question(app, col, row, bg_tx);
                return;
            }
            if app.setup_wizard.open || !app.permissions.is_empty() {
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
                click_top_bar(app, col, row, storage);
            } else if UiRegions::contains(app.regions.sessions_pane, col, row)
                || UiRegions::contains(app.regions.quotas_pane, col, row)
            {
                click_sidebar(app, row, storage, bg_tx);
            } else if UiRegions::contains(app.regions.merge_button, col, row) {
                if let Some(id) = app.selected_agent.clone() {
                    agents::merge(app, &id, bg_tx);
                }
            } else if UiRegions::contains(app.regions.discard_button, col, row) {
                if let Some(id) = app.selected_agent.clone() {
                    agents::discard(app, &id, bg_tx);
                }
            } else if UiRegions::contains(app.regions.chat_text, col, row) {
                app.focus = FocusPane::Center;
                let at = chat_point(app, col, row);
                app.chat_selection = Some(ChatSelection {
                    anchor: at,
                    head: at,
                    dragging: true,
                    copy: false,
                });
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
            if app.chat_selection.is_some_and(|s| s.dragging) {
                // Past the top or bottom edge, scroll so the selection can keep going.
                let text = app.regions.chat_text;
                if row < text.y {
                    app.auto_scroll_chat = false;
                    app.chat_scroll = app.chat_scroll.saturating_sub(1);
                } else if row >= text.bottom() {
                    app.chat_scroll = app.chat_scroll.saturating_add(1).min(app.chat_max_scroll);
                }
                let at = chat_point(app, col, row);
                if let Some(sel) = app.chat_selection.as_mut() {
                    sel.head = at;
                }
            } else if let Some(div) = app.dragging_divider {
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
            if let Some(sel) = app.chat_selection.as_mut().filter(|s| s.dragging) {
                sel.dragging = false;
                if sel.anchor == sel.head {
                    // A plain click selects nothing.
                    app.chat_selection = None;
                } else {
                    sel.copy = true;
                }
            }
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
            } else if app.diff_zoomed || UiRegions::contains(app.regions.diff_pane, col, row) {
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
            } else if app.diff_zoomed || UiRegions::contains(app.regions.diff_pane, col, row) {
                if app.diff_selected_file.is_none() {
                    if app.diff_file_cursor + 1 < app.diff_files().len() {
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

/// The transcript point under the mouse, clamped to the transcript's text area.
fn chat_point(app: &AppState, col: u16, row: u16) -> (u16, usize) {
    let text = app.regions.chat_text;
    let x = col.clamp(text.x, text.right().saturating_sub(1)) - text.x;
    let y = row.clamp(text.y, text.bottom().saturating_sub(1)) - text.y;
    (x, app.chat_scroll as usize + y as usize)
}

fn click_top_bar(app: &mut AppState, col: u16, row: u16, storage: &Storage) {
    let chip = app
        .regions
        .top_chips
        .iter()
        .find(|(rect, _)| UiRegions::contains(*rect, col, row))
        .map(|(_, chip)| chip.clone());
    match chip {
        Some(TopChip::Mode(mode)) => {
            app.config.routing_mode = mode;
            app.manual_override = None;
            let _ = app.config.persist(&["routing_mode"]);
            app.status_message = format!("Mode: {mode}");
        }
        Some(TopChip::Tier) => {
            let next = app.config.next_tier();
            set_tier(app, next);
        }
        Some(TopChip::Permission) => cycle_permission_mode(app, storage),
        None => {
            app.mode_picker = ModePickerState::from_config(
                &app.config,
                app.permission_mode,
                &app.discovered_models,
            );
            app.mode_picker.open = true;
        }
    }
}

fn click_sidebar(
    app: &mut AppState,
    row: u16,
    storage: &Storage,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let clicked = app
        .regions
        .sidebar_rows
        .iter()
        .find(|(y, _)| *y == row)
        .map(|(_, item)| item.clone());
    match clicked {
        Some(SidebarRow::Main) => app.view(None),
        Some(SidebarRow::Agent(id)) => {
            app.view(Some(id.clone()));
            agents::refresh_diff(app, &id, bg_tx);
        }
        Some(SidebarRow::Session(index)) => {
            app.active_session_idx = index;
            app.confirm_delete_session_id = None;
            open_selected_session(app, storage);
        }
        None => {
            app.focus = FocusPane::Left;
            return;
        }
    }
    // Keep typing going to the prompt right after a click.
    app.focus = FocusPane::Center;
}

/// Picks the option under a click. A click outside the picker does nothing, so it cannot
/// dismiss a question by accident.
fn click_question(app: &mut AppState, col: u16, row: u16, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let list = app.regions.question_list_pane;
    if !UiRegions::contains(list, col, row) || row <= list.y || row + 1 >= list.y + list.height {
        return;
    }
    let Some(pending) = app.questions.front_mut() else {
        return;
    };
    let visible = list.height.saturating_sub(2) as usize;
    let index = pending.visible_range(visible).start + (row - list.y - 1) as usize;
    if index >= pending.ticked.len() {
        return;
    }
    pending.cursor = index;
    answer_or_tick(app, index, bg_tx);
}

/// What a pick does: a multi-select ticks the option, a single choice answers at once.
fn answer_or_tick(app: &mut AppState, index: usize, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    let multi = app
        .questions
        .front()
        .and_then(|p| p.current())
        .is_some_and(|q| q.multi_select);
    if multi {
        if let Some(pending) = app.questions.front_mut() {
            pending.toggle(index);
        }
    } else {
        answer_question(app, bg_tx);
    }
}

fn select_diff_file_at_row(app: &mut AppState, row: u16) {
    let total_files = app.diff_files().len();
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

/// Keys for the question picker: move with ↑/↓ or j/k, pick with a number, Enter or a click,
/// Space ticks a multi-select option, Esc skips.
fn handle_question_key(app: &mut AppState, key: KeyEvent, bg_tx: &mpsc::UnboundedSender<BgMsg>) {
    // A digit typed into the prompt a moment ago must not answer the picker.
    if matches!(key.code, KeyCode::Char(_))
        && app
            .last_typed
            .is_some_and(|t| t.elapsed() < Duration::from_millis(800))
    {
        app.status_message = "Question waiting: pause, then pick an option".to_string();
        return;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(p) = app.questions.front_mut() {
                p.move_cursor(-1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(p) = app.questions.front_mut() {
                p.move_cursor(1);
            }
        }
        KeyCode::Char(' ') => {
            let multi = app
                .questions
                .front()
                .and_then(|p| p.current())
                .is_some_and(|q| q.multi_select);
            if let (true, Some(p)) = (multi, app.questions.front_mut()) {
                let cursor = p.cursor;
                p.toggle(cursor);
            }
        }
        KeyCode::Char(c @ '1'..='9') => {
            let index = c as usize - '1' as usize;
            let count = app
                .questions
                .front()
                .and_then(|p| p.current())
                .map_or(0, |q| q.options.len());
            if index < count {
                if let Some(p) = app.questions.front_mut() {
                    p.cursor = index;
                }
                answer_or_tick(app, index, bg_tx);
            }
        }
        KeyCode::Enter => answer_question(app, bg_tx),
        KeyCode::Esc => dismiss_question(app),
        _ => {}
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
    // Hands-free mode sees releases too (hold-to-talk), so it runs before the release check.
    if crate::app::voice::handle_key(app, key, bg_tx) {
        return;
    }
    if key.kind == KeyEventKind::Release {
        return;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    if !app.questions.is_empty() {
        handle_question_key(app, key, bg_tx);
        return;
    }

    if !app.permissions.is_empty() {
        // A dialog can appear mid-sentence, so a letter typed in flow must not approve it.
        if matches!(key.code, KeyCode::Char(_))
            && app
                .last_typed
                .is_some_and(|t| t.elapsed() < Duration::from_millis(800))
        {
            app.last_typed = Some(Instant::now());
            app.status_message = "Permission waiting: pause, then press y, a or n".to_string();
            return;
        }
        match key.code {
            KeyCode::Char('y') => resolve_permission(app, PermissionDecision::AllowOnce),
            KeyCode::Char('a') => resolve_permission(app, PermissionDecision::AllowSession),
            KeyCode::Char('n') | KeyCode::Esc => resolve_permission(app, PermissionDecision::Deny),
            _ => {}
        }
        return;
    }

    if app.config_editor.open {
        handle_config_editor_key(app, key, storage, registry, quota, bg_tx);
        return;
    }

    if app.voice_setup.open {
        handle_voice_setup_key(app, key, bg_tx);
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
                    finish_setup(app, storage);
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
            KeyCode::Enter => apply_mode_picker(app, storage),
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

    // Esc closes the innermost thing first: completion popup, consent prompt, agent view,
    // and only then stops the main chat.
    if key.code == KeyCode::Esc && app.focus == FocusPane::Center && app.pending_plan.is_none() {
        if app.autocomplete.is_some() {
            app.autocomplete = None;
            return;
        }
        if let Some(id) = app.selected_agent.clone() {
            if app
                .agent(&id)
                .is_some_and(|a| a.state == AgentState::Running)
            {
                agents::stop(app, &id, bg_tx);
            } else {
                app.view(None);
            }
            return;
        }
        if app.busy {
            stop_active_execution(app);
            return;
        }
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if key.modifiers.contains(KeyModifiers::ALT) && matches!(key.code, KeyCode::Up | KeyCode::Down)
    {
        app.cycle_view(if key.code == KeyCode::Up { -1 } else { 1 });
        if let Some(id) = app.selected_agent.clone() {
            agents::refresh_diff(app, &id, bg_tx);
        }
        return;
    }
    // Ctrl+T picks which running worker a btw (Enter) or Ctrl+X goes to.
    if ctrl && key.code == KeyCode::Char('t') && app.selected_agent.is_none() {
        app.cycle_stream_target();
        app.status_message = match app.target_worker() {
            Some(w) => format!(
                "Enter sends a btw to {} ({}), Ctrl+X stops it",
                w.title, w.provider
            ),
            None if app.busy => "Enter queues for after the run".to_string(),
            None => "Nothing is running".to_string(),
        };
        return;
    }
    // Ctrl+X stops only the picked worker, or the agent on screen.
    if ctrl && key.code == KeyCode::Char('x') {
        let targets = steer::default_targets(app);
        let one =
            app.selected_agent.is_some() || app.target_worker().is_some() || targets.len() == 1;
        steer::stop(app, if one { targets } else { Vec::new() }, bg_tx);
        return;
    }
    if ctrl && key.code == KeyCode::Char('g') {
        match app.selected_agent.clone() {
            Some(id) => agents::merge(app, &id, bg_tx),
            None => app.status_message = "Ctrl+G merges the viewed agent".to_string(),
        }
        return;
    }
    if app.pending_plan.is_none()
        && ((ctrl && key.code == KeyCode::Char('p')) || (ctrl && key.code == KeyCode::Enter))
    {
        start_task(app, storage, registry, quota, bg_tx);
        return;
    }

    // Global shortcut: F2 or Ctrl+O opens interactive Mode & Model selector
    if key.code == KeyCode::F(2)
        || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o'))
    {
        app.mode_picker =
            ModePickerState::from_config(&app.config, app.permission_mode, &app.discovered_models);
        app.mode_picker.open = true;
        return;
    }

    // Global shortcut: F3 toggles mouse capture vs free terminal text selection
    if key.code == KeyCode::F(3) {
        toggle_mouse(app);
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
        cycle_permission_mode(app, storage);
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
                accept_plan_always(app, storage, registry, quota, bg_tx);
                return;
            }
            KeyCode::Enter => {
                accept_plan(app, storage, registry, quota, bg_tx);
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
                open_selected_session(app, storage);
                app.focus = FocusPane::Center;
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
                            == crate::app::state::AutocompleteKind::SlashCommand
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
                if app.diff_file_cursor + 1 < app.diff_files().len() {
                    app.diff_file_cursor += 1;
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if !app.diff_files().is_empty() {
                    let last = app.diff_files().len() - 1;
                    let idx = app.diff_file_cursor.min(last);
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

fn handle_voice_setup_key(
    app: &mut AppState,
    key: KeyEvent,
    bg_tx: &mpsc::UnboundedSender<BgMsg>,
) {
    let presets = &crate::app::voice_setup::MODEL_PRESETS;
    match key.code {
        KeyCode::Esc => {
            app.voice_setup.open = false;
        }
        KeyCode::Up | KeyCode::Char('k') if !app.voice_setup.installing => {
            app.voice_setup.selected_model_idx =
                app.voice_setup.selected_model_idx.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') if !app.voice_setup.installing => {
            if app.voice_setup.selected_model_idx + 1 < presets.len() {
                app.voice_setup.selected_model_idx += 1;
            }
        }
        KeyCode::Char(c @ '1'..='4') if !app.voice_setup.installing => {
            let idx = (c as usize) - ('1' as usize);
            if idx < presets.len() {
                app.voice_setup.selected_model_idx = idx;
            }
        }
        KeyCode::Char('r') if !app.voice_setup.installing => {
            app.voice_setup.refresh(&app.config.voice);
            app.voice_setup.error = None;
            app.status_message = if app.voice_setup.diagnostics.is_ready() {
                "Hands free ready! Press [s] to start".to_string()
            } else {
                "Re-scanned voice dependencies".to_string()
            };
        }
        KeyCode::Char('s') if !app.voice_setup.installing && app.voice_setup.diagnostics.is_ready() => {
            app.voice_setup.open = false;
            crate::app::voice::start(app, crate::app::voice::VoiceMode::Toggle, bg_tx);
        }
        KeyCode::Enter | KeyCode::Char('i') if !app.voice_setup.installing => {
            let diag = &app.voice_setup.diagnostics;
            if diag.is_ready() {
                app.voice_setup.open = false;
                crate::app::voice::start(app, crate::app::voice::VoiceMode::Toggle, bg_tx);
            } else {
                app.voice_setup.installing = true;
                app.voice_setup.error = None;
                app.voice_setup.progress_lines.clear();
                crate::app::voice_setup::spawn_install(
                    app.config.voice.clone(),
                    app.voice_setup.selected_model_idx,
                    bg_tx.clone(),
                );
            }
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
        KeyCode::Char('s') if ctrl => save_config_editor(app, storage, registry, quota, bg_tx),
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
    if matches!(key.code, KeyCode::Char(_)) {
        app.last_typed = Some(Instant::now());
    }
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
