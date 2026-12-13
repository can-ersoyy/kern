//! The desktop window. It draws the same `AppState` the terminal UI does and drives it
//! through `app::controller`, so the two behave alike.

mod changes;
mod chat;
mod chrome;
mod markdown;
mod overlays;
mod sidebar;
mod text_field;
mod theme;
mod widgets;

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{
    div, prelude::*, px, size, App, Bounds, ClipboardItem, Context, FocusHandle, Focusable,
    KeyDownEvent, LinuxWindowBackground, MouseButton, QuitMode, ScrollHandle, TitlebarOptions,
    Window, WindowBounds, WindowDecorations, WindowOptions,
};
use tokio::sync::mpsc;

use self::text_field::{Field, FieldLayout};
use crate::agents::{AgentEntry, AgentState};
use crate::app::agents;
use crate::app::controller::{self as ctl, BgMsg};
use crate::app::input::InputBuffer;
use crate::app::state::{AppState, ChatEntryKind, ConfigEditorState, ModePickerState};
use crate::config::{Config, PermissionMode};
use crate::providers::{PermissionDecision, ProviderRegistry};
use crate::quota::QuotaManager;
use crate::storage::Storage;

pub struct KernGui {
    app: AppState,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
    bg_tx: mpsc::UnboundedSender<BgMsg>,
    focus: FocusHandle,
    /// Text the input method is still composing, as a byte range of the active field.
    marked: Option<Range<usize>>,
    layouts: Vec<FieldLayout>,
    reveal_caret: Option<Field>,
    dragging: Option<Field>,
    palette: Option<Palette>,
    show_sidebar: bool,
    show_inspector: bool,
    chat_scroll: ScrollHandle,
    composer_scroll: ScrollHandle,
    config_scroll: ScrollHandle,
    diff_scroll: ScrollHandle,
}

/// The command palette, Zed style: type to filter, Enter to run.
pub struct Palette {
    pub query: InputBuffer,
    pub selected: usize,
    pub models_only: bool,
    pub scroll: ScrollHandle,
}

pub fn run(
    workspace: PathBuf,
    config: Config,
    first_run: bool,
    resume_query: Option<String>,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
) -> Result<()> {
    anyhow::ensure!(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        "`kern gui` needs a Wayland session; run `kern` for the terminal UI"
    );
    let app = ctl::load_state(&workspace, &config, first_run, resume_query, &storage)?;

    gpui_platform::application()
        .with_assets(widgets::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            theme::install_fonts(cx);
            let bounds = Bounds::centered(None, size(px(1360.), px(860.)), cx);
            let title = workspace
                .file_name()
                .and_then(|n| n.to_str())
                .map_or_else(|| "kern".to_string(), |n| format!("kern — {n}"));
            let opened = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(760.), px(520.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some(title.into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_decorations: Some(WindowDecorations::Client),
                    linux_window_background: LinuxWindowBackground::Transparent,
                    app_id: Some("kern".to_string()),
                    ..Default::default()
                },
                move |window, cx| {
                    cx.new(|cx| KernGui::new(app, storage, registry, quota, window, cx))
                },
            );
            if let Err(e) = opened {
                eprintln!("kern: could not open a window: {e}");
                cx.quit();
            }
            cx.activate(true);
        });
    Ok(())
}

impl Render for KernGui {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // `/mode` with no argument opens the TUI's picker; here that is the model palette.
        if self.app.mode_picker.open {
            self.app.mode_picker.open = false;
            self.open_palette(true);
        }
        let fonts = cx.global::<theme::Fonts>().clone();
        let narrow = window.viewport_size().width < px(1040.);
        let zoomed = self.app.diff_zoomed;
        let main = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::hex(theme::BG))
            .child(self.transcript(cx))
            .child(self.composer(window, cx));
        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .when(self.show_sidebar, |d| d.child(self.sidebar(cx)))
            .when(!zoomed, |d| d.child(main))
            // A narrow window has room for the diff only when it is widened.
            .when(zoomed || (self.show_inspector && !narrow), |d| {
                d.child(self.changes(cx))
            });
        let content = div()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme::hex(theme::BG))
            .font_family(fonts.ui)
            .text_size(px(13.))
            .line_height(px(20.))
            .text_color(theme::hex(theme::TEXT))
            .child(self.title_bar(window, cx))
            .child(body)
            .child(self.status_bar())
            .children(self.overlays(cx));
        self.frame(content, window)
            .key_context("Kern")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = None),
            )
    }
}

impl Focusable for KernGui {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl KernGui {
    fn new(
        app: AppState,
        storage: Storage,
        registry: Arc<ProviderRegistry>,
        quota: Arc<QuotaManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgMsg>();
        ctl::spawn_refresh(quota.clone(), app.workspace.clone(), bg_tx.clone());
        ctl::spawn_model_discovery(registry.clone(), bg_tx.clone());

        cx.spawn(async move |this, cx| {
            while let Some(msg) = bg_rx.recv().await {
                let mut batch = vec![msg];
                while let Ok(more) = bg_rx.try_recv() {
                    batch.push(more);
                }
                let applied = this.update(cx, |this, cx| {
                    for msg in batch {
                        ctl::handle_bg_msg(
                            &mut this.app,
                            msg,
                            &this.storage,
                            &this.registry,
                            &this.quota,
                            &this.bg_tx,
                        );
                    }
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Spinners and elapsed timers only move while something runs.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let alive = this.update(cx, |this, cx| {
                if this.app.busy || this.app.agents_running() {
                    this.app.spinner_frame = this.app.spinner_frame.wrapping_add(1);
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        cx.observe_window_activation(window, |_, _, cx| cx.notify())
            .detach();

        Self {
            app,
            storage,
            registry,
            quota,
            bg_tx,
            focus,
            marked: None,
            layouts: Vec::new(),
            reveal_caret: None,
            dragging: None,
            palette: None,
            show_sidebar: true,
            show_inspector: true,
            chat_scroll: ScrollHandle::new(),
            composer_scroll: ScrollHandle::new(),
            config_scroll: ScrollHandle::new(),
            diff_scroll: ScrollHandle::new(),
        }
    }

    fn active_field(&self) -> Field {
        if self.palette.is_some() {
            Field::Palette
        } else if self.app.config_editor.open {
            Field::Config
        } else {
            Field::Composer
        }
    }

    fn buffer(&self, field: Field) -> &InputBuffer {
        match (field, &self.palette) {
            (Field::Palette, Some(palette)) => &palette.query,
            (Field::Config, _) => &self.app.config_editor.buffer,
            _ => &self.app.input,
        }
    }

    fn buffer_mut(&mut self, field: Field) -> &mut InputBuffer {
        match (field, &mut self.palette) {
            (Field::Palette, Some(palette)) => &mut palette.query,
            (Field::Config, _) => &mut self.app.config_editor.buffer,
            _ => &mut self.app.input,
        }
    }

    /// A dialog that takes no typing is on screen.
    fn modal(&self) -> bool {
        !self.app.permissions.is_empty()
            || self.app.pending_plan.is_some()
            || self.app.setup_wizard.open
    }

    /// Changes the active field's text and updates everything that follows from it.
    fn edit(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut InputBuffer)) {
        let field = self.active_field();
        if self.modal() && field == Field::Composer {
            return;
        }
        change(self.buffer_mut(field));
        self.after_edit(field);
        cx.notify();
    }

    fn after_edit(&mut self, field: Field) {
        self.reveal_caret = Some(field);
        match field {
            Field::Composer => {
                self.app.last_typed = Some(Instant::now());
                self.app.history_cursor = None;
                self.app.refresh_autocomplete();
            }
            Field::Palette => {
                if let Some(palette) = &mut self.palette {
                    palette.selected = 0;
                    palette.scroll.scroll_to_item(0);
                }
            }
            Field::Config => {
                self.app.config_editor.dirty = true;
                self.app.config_editor.error = None;
            }
        }
    }

    fn open_palette(&mut self, models_only: bool) {
        self.palette = Some(Palette {
            query: InputBuffer::default(),
            selected: 0,
            models_only,
            scroll: ScrollHandle::new(),
        });
        self.marked = None;
    }

    fn open_settings(&mut self) {
        self.app.config_editor = ConfigEditorState::open_from_config(&self.app.config);
        self.palette = None;
        self.marked = None;
        self.reveal_caret = Some(Field::Config);
    }

    fn open_setup(&mut self) {
        self.command("/setup");
    }

    /// Runs a slash command without touching the draft in the composer.
    fn command(&mut self, command: &str) {
        match command {
            "/copy" => return,
            // There is no mouse capture to toggle in a window.
            "/mouse" => return,
            "/config" => return self.open_settings(),
            "/quit" => {
                self.app.should_quit = true;
                return;
            }
            _ => {}
        }
        if command.starts_with("/merge") || command.starts_with("/discard") {
            let Some(id) = self.app.selected_agent.clone() else {
                return;
            };
            if command == "/merge" {
                agents::merge(&mut self.app, &id, &self.bg_tx);
            } else {
                agents::discard(&mut self.app, &id, &self.bg_tx);
            }
            return;
        }
        if command == "/main" {
            return self.app.view(None);
        }
        self.app.view(None);
        ctl::handle_slash_command(
            &mut self.app,
            command,
            &self.storage,
            &self.registry,
            &self.quota,
            &self.bg_tx,
        );
        self.app.auto_scroll_chat = true;
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let typed = self.app.input.text().trim().to_string();
        match typed.as_str() {
            "/copy" => {
                self.app.input.clear();
                self.copy_reply(cx);
            }
            "/mouse" => self.app.input.clear(),
            "/config" | "/options" | "/settings" => {
                self.app.input.clear();
                self.open_settings();
            }
            _ => ctl::send_prompt(
                &mut self.app,
                &self.storage,
                &self.registry,
                &self.quota,
                &self.bg_tx,
            ),
        }
        self.app.autocomplete = None;
    }

    fn run_as_agent(&mut self) {
        ctl::start_task(
            &mut self.app,
            &self.storage,
            &self.registry,
            &self.quota,
            &self.bg_tx,
        );
    }

    /// Stops whatever the view on screen is running.
    fn stop(&mut self) {
        match self.app.selected_agent.clone() {
            Some(id) => agents::stop(&mut self.app, &id, &self.bg_tx),
            None => ctl::stop_active_execution(&mut self.app),
        }
    }

    fn view_agent(&mut self, id: Option<String>) {
        self.app.view(id.clone());
        if let Some(id) = id {
            agents::refresh_diff(&self.app, &id, &self.bg_tx);
        }
    }

    fn open_session(&mut self, index: usize) {
        self.app.active_session_idx = index;
        self.app.confirm_delete_session_id = None;
        ctl::open_selected_session(&mut self.app, &self.storage);
    }

    /// The first click arms, the second deletes.
    fn delete_session(&mut self, index: usize) {
        let Some(session) = self.app.sessions.get(index) else {
            return;
        };
        if self.app.busy {
            self.app.status_message = "Stop the current run before deleting sessions".to_string();
        } else if self.app.confirm_delete_session_id.as_deref() == Some(session.id.as_str()) {
            self.app.confirm_delete_session_id = None;
            self.app.active_session_idx = index;
            ctl::delete_selected_session(&mut self.app, &self.storage);
        } else {
            self.app.confirm_delete_session_id = Some(session.id.clone());
            self.app.status_message =
                format!("Click again to delete '{}' (Esc cancels)", session.title);
        }
    }

    fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.command(match mode {
            PermissionMode::Ask => "/mode ask",
            PermissionMode::Code => "/mode code",
            PermissionMode::Yolo => "/mode yolo",
        });
    }

    fn pick_model(&mut self, index: usize) {
        let mut picker = ModePickerState::from_config(
            &self.app.config,
            self.app.permission_mode,
            &self.app.discovered_models,
        );
        picker.selected_target_idx = index;
        picker.routing_mode = crate::config::RoutingMode::Single;
        self.app.mode_picker = picker;
        ctl::apply_mode_picker(&mut self.app, &self.storage);
    }

    fn resolve_permission(&mut self, decision: PermissionDecision) {
        ctl::resolve_permission(&mut self.app, decision);
    }

    fn accept_plan(&mut self, always: bool) {
        let accept = if always {
            ctl::accept_plan_always
        } else {
            ctl::accept_plan
        };
        accept(
            &mut self.app,
            &self.storage,
            &self.registry,
            &self.quota,
            &self.bg_tx,
        );
    }

    fn save_settings(&mut self) {
        ctl::save_config_editor(
            &mut self.app,
            &self.storage,
            &mut self.registry,
            &mut self.quota,
            &self.bg_tx,
        );
    }

    fn finish_setup(&mut self) {
        ctl::finish_setup(&mut self.app, &self.storage);
    }

    fn copy_reply(&mut self, cx: &mut Context<Self>) {
        let reply = match self.app.viewed_agent() {
            Some(agent) => agent.entries.iter().rev().find_map(|e| match e {
                AgentEntry::Reply(text) => Some(text.clone()),
                _ => None,
            }),
            None => self.app.entries.iter().rev().find_map(|e| match e.kind {
                ChatEntryKind::Assistant { .. } => Some(e.text.clone()),
                _ => None,
            }),
        };
        self.app.status_message = match reply {
            Some(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                "Copied the latest reply".to_string()
            }
            None => "No reply to copy yet".to_string(),
        };
    }

    /// Closes the innermost thing, and only then stops a run.
    fn escape(&mut self) {
        if self.palette.take().is_some() {
        } else if self.app.config_editor.open {
            self.app.config_editor.open = false;
        } else if self.app.setup_wizard.open {
            self.app.setup_wizard.open = false;
        } else if self.app.pending_plan.is_some() {
            ctl::cancel_pending_plan(&mut self.app);
        } else if self.app.autocomplete.is_some() {
            self.app.autocomplete = None;
        } else if self.app.confirm_delete_session_id.is_some() {
            self.app.confirm_delete_session_id = None;
        } else if self.app.diff_zoomed {
            self.app.diff_zoomed = false;
        } else if let Some(id) = self.app.selected_agent.clone() {
            if self.app.agent(&id).map(|a| a.state) == Some(AgentState::Running) {
                self.stop();
            } else {
                self.app.view(None);
            }
        } else if self.app.busy {
            self.stop();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys left unhandled here reach the input method, which types them.
        if self.handle_key(event, window, cx) {
            cx.stop_propagation();
            window.prevent_default();
            cx.notify();
        }
        if self.app.should_quit {
            cx.quit();
        }
    }

    fn handle_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let command = mods.control || mods.platform;
        let plain = !command && !mods.alt;

        if command && key == "q" {
            cx.quit();
            return true;
        }

        if !self.app.permissions.is_empty() {
            // A dialog can appear mid-sentence, so a letter typed in flow must not approve it.
            let typing = self
                .app
                .last_typed
                .is_some_and(|t| t.elapsed() < Duration::from_millis(800));
            match key {
                "y" | "a" | "n" if typing => {
                    self.app.last_typed = Some(Instant::now());
                    self.app.status_message =
                        "Permission waiting: pause, then press y, a or n".to_string();
                }
                "y" => self.resolve_permission(PermissionDecision::AllowOnce),
                "a" => self.resolve_permission(PermissionDecision::AllowSession),
                "n" | "escape" => self.resolve_permission(PermissionDecision::Deny),
                _ => {}
            }
            return true;
        }

        if key == "escape" {
            self.escape();
            return true;
        }

        if self.app.pending_plan.is_some() {
            let Some(plan) = &mut self.app.pending_plan else {
                return true;
            };
            match key {
                "up" => plan.selected_option = plan.selected_option.saturating_sub(1),
                "down" => {
                    plan.selected_option = (plan.selected_option + 1).min(plan.alternatives.len());
                }
                "enter" => self.accept_plan(false),
                "a" => self.accept_plan(true),
                _ => {}
            }
            return true;
        }

        if self.app.setup_wizard.open {
            if key == "enter" {
                self.finish_setup();
            }
            return true;
        }

        if command {
            match key {
                "k" if !mods.shift => {
                    if self.palette.take().is_none() {
                        self.open_palette(false);
                    }
                    return true;
                }
                "p" if mods.shift => {
                    self.open_palette(false);
                    return true;
                }
                "o" => {
                    self.open_palette(true);
                    return true;
                }
                "," => {
                    self.open_settings();
                    return true;
                }
                "b" => {
                    self.show_sidebar = !self.show_sidebar;
                    return true;
                }
                "j" => {
                    self.show_inspector = !self.show_inspector;
                    return true;
                }
                "s" if self.app.config_editor.open => {
                    self.save_settings();
                    return true;
                }
                _ => {}
            }
        }

        match self.active_field() {
            Field::Palette => {
                if self.palette_key(key, window, cx) {
                    return true;
                }
            }
            Field::Config => {
                if key == "tab" {
                    self.edit(cx, |b| b.insert("  "));
                    return true;
                }
                if key == "enter" {
                    self.edit(cx, |b| b.insert("\n"));
                    return true;
                }
            }
            Field::Composer => {
                if self.composer_key(key, event, cx) {
                    return true;
                }
            }
        }
        if plain
            && !matches!(
                key,
                "backspace" | "delete" | "left" | "right" | "up" | "down"
            )
        {
            // Home, End and typing.
            if !matches!(key, "home" | "end") {
                return false;
            }
        }
        self.edit_key(key, command, mods.alt, mods.shift, cx)
    }

    fn palette_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let count = self.palette_items().len();
        let Some(palette) = &mut self.palette else {
            return false;
        };
        match key {
            "up" => palette.selected = palette.selected.saturating_sub(1),
            "down" => palette.selected = (palette.selected + 1).min(count.saturating_sub(1)),
            "enter" => {
                let selected = palette.selected;
                self.run_palette_item(selected, window, cx);
                return true;
            }
            _ => return false,
        }
        palette.scroll.scroll_to_item(palette.selected);
        true
    }

    fn composer_key(&mut self, key: &str, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let mods = event.keystroke.modifiers;
        let command = mods.control || mods.platform;

        if mods.alt && matches!(key, "up" | "down") {
            self.app.cycle_view(if key == "up" { -1 } else { 1 });
            let id = self.app.selected_agent.clone();
            self.view_agent(id);
            return true;
        }
        if command {
            match key {
                "enter" | "p" => {
                    self.run_as_agent();
                    return true;
                }
                "g" => {
                    self.command("/merge");
                    return true;
                }
                "n" => {
                    self.command("/new");
                    return true;
                }
                "c" if mods.shift => {
                    self.copy_reply(cx);
                    return true;
                }
                _ => {}
            }
        }
        if key == "tab" && mods.shift {
            self.set_permission_mode(self.app.permission_mode.next());
            return true;
        }

        if let Some(completion) = &mut self.app.autocomplete {
            match key {
                "up" => {
                    completion.selected_idx = completion.selected_idx.saturating_sub(1);
                    return true;
                }
                "down" => {
                    completion.selected_idx =
                        (completion.selected_idx + 1).min(completion.items.len() - 1);
                    return true;
                }
                "tab" => {
                    self.app.accept_autocomplete();
                    self.app.refresh_autocomplete();
                    return true;
                }
                "enter" if !mods.shift => {
                    // A fully typed command runs; anything else completes first.
                    let exact = completion
                        .items
                        .get(completion.selected_idx)
                        .is_some_and(|i| i.label == self.app.input.text().trim());
                    if !exact {
                        self.app.accept_autocomplete();
                        self.app.refresh_autocomplete();
                        return true;
                    }
                }
                _ => {}
            }
        }

        match key {
            "tab" => true,
            "enter" if mods.shift || mods.alt => {
                self.edit(cx, |b| b.insert("\n"));
                true
            }
            "enter" => {
                if !self.app.input.continue_line() {
                    self.submit(cx);
                }
                true
            }
            "up" if !mods.shift
                && (self.app.input.is_empty()
                    || (self.app.history_cursor.is_some()
                        && !self.app.input.text().contains('\n'))) =>
            {
                self.app.history_prev();
                true
            }
            "down"
                if !mods.shift
                    && self.app.history_cursor.is_some()
                    && !self.app.input.text().contains('\n') =>
            {
                self.app.history_next();
                true
            }
            _ => false,
        }
    }

    /// Caret movement, deletion and the clipboard, in whichever field is active.
    fn edit_key(
        &mut self,
        key: &str,
        command: bool,
        alt: bool,
        shift: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let field = self.active_field();
        let by_word = command || alt;
        let layout = self.layouts.iter().find(|l| l.field == field);
        let cursor = self.buffer(field).cursor();
        let vertical = match key {
            "up" => Some(layout.and_then(|l| l.vertical(cursor, false)).unwrap_or(0)),
            "down" => Some(
                layout
                    .and_then(|l| l.vertical(cursor, true))
                    .unwrap_or(usize::MAX),
            ),
            _ => None,
        };
        match key {
            "c" | "x" if command => {
                let buffer = self.buffer(field);
                let Some((start, end)) = buffer.selection() else {
                    return false;
                };
                cx.write_to_clipboard(ClipboardItem::new_string(
                    buffer.text()[start..end].to_string(),
                ));
                if key == "x" {
                    self.edit(cx, |b| {
                        b.delete_selection();
                    });
                }
            }
            "v" if command => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.edit(cx, |b| b.insert(&text));
                }
            }
            "a" if command => self.buffer_mut(field).select_all(),
            "backspace" if by_word => self.edit(cx, InputBuffer::delete_word),
            "backspace" => self.edit(cx, InputBuffer::backspace),
            "delete" => self.edit(cx, InputBuffer::delete),
            "left" | "right" | "up" | "down" | "home" | "end" => {
                let buffer = self.buffer_mut(field);
                // Where the key would take the caret, then move there, extending on Shift.
                let mut probe = buffer.clone();
                probe.set_cursor(cursor, false);
                match (key, vertical) {
                    (_, Some(to)) => probe.set_cursor(to, false),
                    ("left", _) if by_word => probe.word_left(),
                    ("left", _) => probe.left(),
                    ("right", _) if by_word => probe.word_right(),
                    ("right", _) => probe.right(),
                    ("home", _) => probe.home(),
                    _ => probe.end(),
                }
                // Plain Left and Right leave a selection from its near end.
                let to = match buffer.selection() {
                    Some((start, _)) if !shift && !by_word && key == "left" => start,
                    Some((_, end)) if !shift && !by_word && key == "right" => end,
                    _ => probe.cursor(),
                };
                buffer.set_cursor(to, shift);
                self.reveal_caret = Some(field);
                if field == Field::Composer {
                    self.app.refresh_autocomplete();
                }
            }
            _ => return false,
        }
        true
    }
}
