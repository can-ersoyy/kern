mod views;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{
    App, Bounds, ClipboardItem, Context, FocusHandle, Focusable, KeyDownEvent, QuitMode,
    TitlebarOptions, Window, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode, RoutingMode};
use crate::git::{GitSnapshot, capture_git_snapshot, list_workspace_files};
use crate::orchestrator::executor::{ExecEvent, Executor, WorkerState, WorkerUpdate};
use crate::orchestrator::router::{RouteDecision, Router};
use crate::providers::{
    PermissionDecision, ProviderRegistry, StreamEvent, ToolPermissionRequest, discover_models,
};
use crate::quota::{ProviderQuotaStatus, QuotaManager};
use crate::setup::inspect_providers;
use crate::storage::{SessionRecord, Storage, TurnRecord, UsageStats};
use crate::tui::input::InputBuffer;
use crate::tui::state::{
    AutocompleteKind, AutocompleteState, ChatEntry, ChatEntryKind, ConfigEditorState, ConsentKind,
    LiveWorkerStream, PendingPlan, is_expensive_model,
};

pub(crate) enum GuiMsg {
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
}

#[allow(clippy::too_many_arguments)]
pub fn run_gui(
    rt: Arc<Runtime>,
    workspace: PathBuf,
    config: Config,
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

    application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        let ws_name = workspace
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace");
        let title = format!("kern — {ws_name}");

        let _ = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    KernGui::new(
                        window,
                        cx,
                        rt,
                        workspace,
                        config,
                        sessions,
                        active_session,
                        turns,
                        session_cost,
                        storage,
                        registry,
                        quota,
                    )
                })
            },
        );
        cx.activate(true);
    });

    Ok(())
}

pub(crate) struct KernGui {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) rt: Arc<Runtime>,
    pub(crate) workspace: PathBuf,
    pub(crate) config: Config,
    pub(crate) storage: Storage,
    pub(crate) registry: Arc<ProviderRegistry>,
    pub(crate) quota: Arc<QuotaManager>,
    pub(crate) bg_tx: mpsc::UnboundedSender<GuiMsg>,

    pub(crate) sessions: Vec<SessionRecord>,
    pub(crate) active_session_id: String,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) manual_override: Option<ModelTarget>,
    pub(crate) forced_effort: Option<EffortLevel>,
    pub(crate) last_routed_label: String,
    pub(crate) last_used_target: Option<String>,
    pub(crate) session_cost_usd: f64,

    pub(crate) quotas: Vec<ProviderQuotaStatus>,
    pub(crate) discovered_models: Vec<ModelTarget>,
    pub(crate) git: GitSnapshot,
    pub(crate) workspace_files: Vec<String>,
    pub(crate) diff_selected_file: Option<usize>,

    pub(crate) entries: Vec<ChatEntry>,
    pub(crate) live_streams: Vec<LiveWorkerStream>,
    pub(crate) live_stream_index: HashMap<String, usize>,
    pub(crate) workers: Vec<WorkerUpdate>,
    pub(crate) worker_index: HashMap<String, usize>,

    pub(crate) input: InputBuffer,
    pub(crate) prompt_history: Vec<String>,
    pub(crate) history_cursor: Option<usize>,
    pub(crate) history_draft: String,
    pub(crate) autocomplete: Option<AutocompleteState>,

    pub(crate) pending_plan: Option<PendingPlan>,
    pub(crate) pending_permission: Option<ToolPermissionRequest>,
    pub(crate) allowed_session_tools: HashSet<String>,
    pub(crate) config_editor: ConfigEditorState,

    pub(crate) queued_prompts: VecDeque<String>,
    pub(crate) active_abort: Option<AbortHandle>,
    pub(crate) current_run_id: u64,
    pub(crate) busy: bool,
    pub(crate) busy_started_at: Option<Instant>,
    pub(crate) status_message: String,

    pub(crate) show_left_pane: bool,
    pub(crate) show_right_pane: bool,
    pub(crate) single_picker_open: bool,
}

impl Focusable for KernGui {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl KernGui {
    #[allow(clippy::too_many_arguments)]
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        rt: Arc<Runtime>,
        workspace: PathBuf,
        config: Config,
        sessions: Vec<SessionRecord>,
        active_session: SessionRecord,
        turns: Vec<TurnRecord>,
        session_cost_usd: f64,
        storage: Storage,
        registry: Arc<ProviderRegistry>,
        quota: Arc<QuotaManager>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<GuiMsg>();

        // Poll background Tokio messages into GPUI on a smooth 33ms cadence
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let mut batch = Vec::new();
                while let Ok(msg) = bg_rx.try_recv() {
                    batch.push(msg);
                }
                if !batch.is_empty() {
                    let ok = this.update(cx, |gui, cx| {
                        for msg in batch {
                            gui.handle_bg_msg(msg);
                        }
                        cx.notify();
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            }
        })
        .detach();

        let setup_infos = inspect_providers(&config);
        let mut entries = Vec::new();
        if turns.is_empty() {
            entries.push(ChatEntry {
                kind: ChatEntryKind::System,
                text: crate::tui::state::build_usage_guide(&config, &setup_infos),
            });
        } else {
            for t in turns {
                let kind = if t.role == "user" {
                    ChatEntryKind::User
                } else {
                    ChatEntryKind::Assistant {
                        provider: t.provider.unwrap_or_else(|| "kern".to_string()),
                        model: t.model.unwrap_or_default(),
                        usage: Some(UsageStats {
                            input_tokens: t.input_tokens,
                            output_tokens: t.output_tokens,
                            thinking_tokens: 0,
                            cache_read_tokens: t.cache_read_tokens,
                            cost_usd: t.cost_usd,
                        }),
                    }
                };
                entries.push(ChatEntry {
                    kind,
                    text: t.content,
                });
            }
        }

        let last_used_target = entries.iter().rev().find_map(|e| match &e.kind {
            ChatEntryKind::Assistant {
                provider, model, ..
            } if provider != "multi"
                && provider != "council"
                && provider != "pipeline"
                && !model.is_empty() =>
            {
                Some(format!("{provider}:{model}"))
            }
            _ => None,
        });

        let active_session_id = active_session.id.clone();
        let permission_mode = active_session.permission_mode;

        let gui = Self {
            focus_handle,
            rt,
            workspace,
            config,
            storage,
            registry,
            quota,
            bg_tx,
            sessions,
            active_session_id,
            permission_mode,
            manual_override: None,
            forced_effort: None,
            last_routed_label: last_used_target
                .clone()
                .unwrap_or_else(|| "auto".to_string()),
            last_used_target,
            session_cost_usd,
            quotas: Vec::new(),
            discovered_models: Vec::new(),
            git: GitSnapshot::default(),
            workspace_files: Vec::new(),
            diff_selected_file: None,
            entries,
            live_streams: Vec::new(),
            live_stream_index: HashMap::new(),
            workers: Vec::new(),
            worker_index: HashMap::new(),
            input: InputBuffer::default(),
            prompt_history: Vec::new(),
            history_cursor: None,
            history_draft: String::new(),
            autocomplete: None,
            pending_plan: None,
            pending_permission: None,
            allowed_session_tools: HashSet::new(),
            config_editor: ConfigEditorState::default(),
            queued_prompts: VecDeque::new(),
            active_abort: None,
            current_run_id: 0,
            busy: false,
            busy_started_at: None,
            status_message: "Ready — Enter to send, Shift+Enter for newline".to_string(),
            show_left_pane: true,
            show_right_pane: true,
            single_picker_open: false,
        };

        gui.spawn_refresh();
        gui.spawn_model_discovery();
        gui
    }

    pub(crate) fn spawn_refresh(&self) {
        let qm = self.quota.clone();
        let tx_q = self.bg_tx.clone();
        self.rt.spawn(async move {
            let snap = qm.snapshot().await;
            let _ = tx_q.send(GuiMsg::Quotas(snap));
        });

        let ws = self.workspace.clone();
        let tx_g = self.bg_tx.clone();
        self.rt.spawn(async move {
            let git = capture_git_snapshot(&ws).await;
            let _ = tx_g.send(GuiMsg::Git(git));
        });

        let ws_f = self.workspace.clone();
        let tx_f = self.bg_tx.clone();
        self.rt.spawn(async move {
            let files = list_workspace_files(&ws_f, 2000).await;
            let _ = tx_f.send(GuiMsg::WorkspaceFiles(files));
        });
    }

    pub(crate) fn spawn_model_discovery(&self) {
        let reg = self.registry.clone();
        let tx = self.bg_tx.clone();
        self.rt.spawn(async move {
            let models = discover_models(&reg).await;
            let _ = tx.send(GuiMsg::DiscoveredModels(models));
        });
    }

    pub(crate) fn set_routing_mode(&mut self, mode: RoutingMode) {
        self.config.routing_mode = mode;
        self.manual_override = None;
        let _ = self.config.save_global();
        self.status_message = format!("Routing mode: {}", mode.as_str().to_uppercase());
    }

    pub(crate) fn set_tier(&mut self, tier: Option<String>) {
        self.config.tier = tier.clone();
        let _ = self.config.save_global();
        self.status_message = match tier {
            Some(t) => format!("Model tier: {}", t.to_uppercase()),
            None => "Model tier: ALL (unrestricted)".to_string(),
        };
    }

    pub(crate) fn cycle_permission_mode(&mut self) {
        self.permission_mode = self.permission_mode.next();
        self.config.default_mode = self.permission_mode;
        let _ = self
            .storage
            .update_session_mode(&self.active_session_id, self.permission_mode);
        let _ = self.config.save_global();
        self.status_message = format!("Permission mode: {}", self.permission_mode.label());
    }

    pub(crate) fn create_new_session(&mut self) {
        if self.busy {
            self.status_message = "Stop current run before creating a new session".to_string();
            return;
        }
        let title = format!("Session {}", self.sessions.len() + 1);
        if let Ok(s) = self.storage.create_session(
            &title,
            &self.workspace.to_string_lossy(),
            self.permission_mode,
        ) {
            self.sessions.insert(0, s.clone());
            self.load_session(s);
            self.status_message = format!("Created {title}");
        }
    }

    pub(crate) fn switch_session(&mut self, session_id: &str) {
        if self.busy {
            self.status_message = "Stop current run before switching sessions".to_string();
            return;
        }
        if let Some(s) = self.sessions.iter().find(|s| s.id == session_id).cloned() {
            self.load_session(s);
        }
    }

    pub(crate) fn delete_session(&mut self, session_id: &str) {
        if self.busy {
            self.status_message = "Stop current run before deleting sessions".to_string();
            return;
        }
        if self.storage.delete_session(session_id).is_err() {
            return;
        }
        let was_active = self.active_session_id == session_id;
        self.sessions.retain(|s| s.id != session_id);
        if self.sessions.is_empty() {
            self.create_new_session();
        } else if was_active {
            let next = self.sessions[0].clone();
            self.load_session(next);
        }
        self.status_message = "Deleted session".to_string();
    }

    fn load_session(&mut self, session: SessionRecord) {
        let turns = self.storage.list_turns(&session.id).unwrap_or_default();
        let cost = self.storage.session_cost(&session.id).unwrap_or(0.0);
        self.active_session_id = session.id;
        self.permission_mode = session.permission_mode;
        self.session_cost_usd = cost;
        self.entries.clear();
        for t in turns {
            let kind = if t.role == "user" {
                ChatEntryKind::User
            } else {
                ChatEntryKind::Assistant {
                    provider: t.provider.unwrap_or_else(|| "kern".to_string()),
                    model: t.model.unwrap_or_default(),
                    usage: Some(UsageStats {
                        input_tokens: t.input_tokens,
                        output_tokens: t.output_tokens,
                        thinking_tokens: 0,
                        cache_read_tokens: t.cache_read_tokens,
                        cost_usd: t.cost_usd,
                    }),
                }
            };
            self.entries.push(ChatEntry {
                kind,
                text: t.content,
            });
        }
        self.last_used_target = self.entries.iter().rev().find_map(|e| match &e.kind {
            ChatEntryKind::Assistant {
                provider, model, ..
            } if provider != "multi"
                && provider != "council"
                && provider != "pipeline"
                && !model.is_empty() =>
            {
                Some(format!("{provider}:{model}"))
            }
            _ => None,
        });
        self.clear_workers();
    }

    fn clear_workers(&mut self) {
        self.workers.clear();
        self.worker_index.clear();
        self.live_streams.clear();
        self.live_stream_index.clear();
    }

    pub(crate) fn copy_text(&mut self, text: &str, label: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        self.status_message = format!("Copied {label} ({} chars)", text.len());
    }

    pub(crate) fn stop_active(&mut self) {
        self.current_run_id = self.current_run_id.wrapping_add(1);
        if let Some(abort) = self.active_abort.take() {
            abort.abort();
        }
        if let Some(req) = self.pending_permission.take() {
            let _ = req.reply.send(PermissionDecision::Deny);
        }
        let partial: Vec<String> = self
            .live_streams
            .iter()
            .filter(|s| !s.text.trim().is_empty())
            .map(|s| format!("### {} ({}:{})\n{}", s.title, s.provider, s.model, s.text.trim()))
            .collect();
        if !partial.is_empty() {
            self.entries.push(ChatEntry {
                kind: ChatEntryKind::Assistant {
                    provider: "stopped".to_string(),
                    model: "partial".to_string(),
                    usage: None,
                },
                text: format!("{}\n\n[stopped by user]", partial.join("\n\n")),
            });
        }
        self.live_streams.clear();
        self.live_stream_index.clear();
        self.busy = false;
        self.busy_started_at = None;
        self.status_message = "Stopped execution".to_string();
    }

    pub(crate) fn send_input(&mut self) {
        let raw = self.input.text().trim().to_string();
        if raw.is_empty() {
            return;
        }
        self.input.clear();
        self.autocomplete = None;
        if self.prompt_history.last().map(String::as_str) != Some(raw.as_str()) {
            self.prompt_history.push(raw.clone());
        }
        self.history_cursor = None;
        self.history_draft.clear();

        if raw == "/stop" {
            self.stop_active();
            return;
        }
        if self.busy {
            self.queued_prompts.push_back(raw);
            self.status_message = format!("Queued message ({})", self.queued_prompts.len());
            return;
        }
        if raw.starts_with('/') {
            self.handle_slash_command(&raw);
        } else {
            self.submit_prompt(raw);
        }
    }

    fn handle_slash_command(&mut self, cmd: &str) {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        match parts[0] {
            "/multi" => self.set_routing_mode(RoutingMode::Multi),
            "/council" => self.set_routing_mode(RoutingMode::Council),
            "/pipeline" => self.set_routing_mode(RoutingMode::Pipeline),
            "/single" => {
                if let Some(arg) = parts.get(1) {
                    self.config.single_target = self
                        .config
                        .parse_target_spec(arg, self.forced_effort.unwrap_or(EffortLevel::Medium));
                }
                self.set_routing_mode(RoutingMode::Single);
            }
            "/tier" => match parts.get(1).copied() {
                Some("off") => self.set_tier(None),
                Some(name) if self.config.model_tiers.contains_key(name) => {
                    self.set_tier(Some(name.to_string()));
                }
                _ => {
                    self.entries.push(ChatEntry {
                        kind: ChatEntryKind::System,
                        text: self.config.describe_tiers(&self.discovered_models),
                    });
                }
            },
            "/cheap" => self.set_tier(Some("cheap".to_string())),
            "/mid" => self.set_tier(Some("mid".to_string())),
            "/expensive" => self.set_tier(Some("expensive".to_string())),
            "/compact" => self.spawn_compact(),
            "/config" | "/options" | "/settings" => {
                self.config_editor = ConfigEditorState::open_from_config(&self.config);
            }
            "/refresh" => {
                self.spawn_refresh();
                self.spawn_model_discovery();
                self.status_message = "Refreshing quotas, models & git diff...".to_string();
            }
            "/new" => self.create_new_session(),
            "/clear" => self.entries.clear(),
            "/mode" => {
                if let Some(arg) = parts.get(1) {
                    if let Ok(m) = arg.parse::<PermissionMode>() {
                        self.permission_mode = m;
                        self.config.default_mode = m;
                        let _ = self
                            .storage
                            .update_session_mode(&self.active_session_id, m);
                        let _ = self.config.save_global();
                        self.status_message = format!("Permission mode: {}", m.label());
                    }
                } else {
                    self.cycle_permission_mode();
                }
            }
            "/use" => {
                if let Some(arg) = parts.get(1) {
                    if *arg == "auto" {
                        self.manual_override = None;
                        self.status_message = "Routing reset to automatic".to_string();
                    } else {
                        let t = self.config.parse_target_spec(
                            arg,
                            self.forced_effort.unwrap_or(EffortLevel::Medium),
                        );
                        self.status_message = format!("Manual override: {}", t.display_id());
                        self.manual_override = Some(t);
                    }
                }
            }
            "/help" => {
                let infos = inspect_providers(&self.config);
                self.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: crate::tui::state::build_usage_guide(&self.config, &infos),
                });
            }
            other => {
                self.entries.push(ChatEntry {
                    kind: ChatEntryKind::Error,
                    text: format!("Unknown command '{other}'. Type /help."),
                });
            }
        }
    }

    pub(crate) fn spawn_compact(&mut self) {
        let turns = self
            .storage
            .list_turns(&self.active_session_id)
            .unwrap_or_default();
        if turns.len() < 2 {
            self.status_message = "Not enough history to compact yet".to_string();
            return;
        }
        let existing = self
            .storage
            .get_compaction(&self.active_session_id)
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
            self.status_message = "Session is already compacted".to_string();
            return;
        }

        let up_to_turn_id = uncompacted.last().map(|t| t.id).unwrap_or(0);
        let turn_count = uncompacted.len();
        let compact_prompt = crate::orchestrator::context::build_compaction_prompt(
            existing.as_ref().map(|c| c.summary.as_str()),
            &uncompacted,
        );
        let fallback_summary =
            crate::orchestrator::context::fallback_extractive_summary(&uncompacted);

        self.current_run_id = self.current_run_id.wrapping_add(1);
        let run_id = self.current_run_id;
        self.busy = true;
        self.busy_started_at = Some(Instant::now());
        self.status_message = format!("Compacting {turn_count} turns...");

        let cfg = self.config.clone();
        let reg = self.registry.clone();
        let qm = self.quota.clone();
        let st = self.storage.clone();
        let sid = self.active_session_id.clone();
        let ws = self.workspace.clone();
        let quotas_cached = self.quotas.clone();
        let tx = self.bg_tx.clone();

        let handle = self.rt.spawn(async move {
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
                        let _ =
                            st.record_usage(&target.provider, &target.model, Some(&sid), &out.usage);
                        (out.final_text.trim().to_string(), target.display_id())
                    }
                    _ => (fallback_summary, "local fallback".to_string()),
                }
            } else {
                (fallback_summary, "local fallback".to_string())
            };
            let _ = st.save_compaction(&sid, up_to_turn_id, &summary);
            let _ = st.clear_all_native_sessions(&sid);
            let _ = tx.send(GuiMsg::Compacted {
                run_id,
                summary,
                turn_count,
                via,
            });
        });
        self.active_abort = Some(handle.abort_handle());
    }

    pub(crate) fn submit_prompt(&mut self, prompt: String) {
        let recent_ctx = self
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

        self.entries.push(ChatEntry {
            kind: ChatEntryKind::User,
            text: prompt.clone(),
        });
        self.current_run_id = self.current_run_id.wrapping_add(1);
        let run_id = self.current_run_id;
        self.busy = true;
        self.busy_started_at = Some(Instant::now());
        self.clear_workers();
        self.status_message = "Routing prompt...".to_string();

        let cfg = self.config.clone();
        let reg = self.registry.clone();
        let qm = self.quota.clone();
        let tx = self.bg_tx.clone();
        let manual = self.manual_override.clone();
        let forced_effort = self.forced_effort;
        let perm_mode = self.permission_mode;
        let quotas_cached = self.quotas.clone();
        let discovered_cached = self.discovered_models.clone();

        let handle = self.rt.spawn(async move {
            let quotas = if quotas_cached.is_empty() {
                qm.snapshot().await
            } else {
                quotas_cached
            };
            let discovered = if cfg.tier.is_some() && discovered_cached.is_empty() {
                let found = discover_models(&reg).await;
                let _ = tx.send(GuiMsg::DiscoveredModels(found.clone()));
                found
            } else {
                discovered_cached
            };
            let cfg = match cfg.scoped(&discovered) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(GuiMsg::Exec {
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
            let _ = tx.send(GuiMsg::PlanReady {
                run_id,
                user_prompt: prompt,
                decision,
            });
        });
        self.active_abort = Some(handle.abort_handle());
    }

    pub(crate) fn dispatch_execution(&mut self, user_prompt: String, decision: RouteDecision) {
        let run_id = self.current_run_id;
        let cfg = match self.config.scoped(&self.discovered_models) {
            Ok(c) => c,
            Err(e) => {
                self.entries.push(ChatEntry {
                    kind: ChatEntryKind::Error,
                    text: e.to_string(),
                });
                self.busy = false;
                return;
            }
        };

        let existing = self
            .storage
            .list_turns(&self.active_session_id)
            .unwrap_or_default();
        if existing.iter().all(|t| t.role != "user") {
            let title: String = user_prompt.chars().take(36).collect();
            let _ = self
                .storage
                .update_session_title(&self.active_session_id, &title);
            if let Some(s) = self
                .sessions
                .iter_mut()
                .find(|s| s.id == self.active_session_id)
            {
                s.title = title;
            }
        }
        let _ = self.storage.append_turn(
            &self.active_session_id,
            "user",
            &user_prompt,
            None,
            None,
            None,
            &UsageStats::default(),
            0,
        );

        self.busy = true;
        if self.busy_started_at.is_none() {
            self.busy_started_at = Some(Instant::now());
        }
        self.status_message = "Executing...".to_string();

        let st = self.storage.clone();
        let reg = self.registry.clone();
        let qm = self.quota.clone();
        let sid = self.active_session_id.clone();
        let mode = self.permission_mode;
        let ws = self.workspace.clone();
        let changed = self.git.changed_files.clone();
        let quotas = self.quotas.clone();
        let tx = self.bg_tx.clone();

        let handle = self.rt.spawn(async move {
            let (etx, mut erx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd = tokio::spawn(async move {
                while let Some(ev) = erx.recv().await {
                    let _ = fwd_tx.send(GuiMsg::Exec { run_id, event: ev });
                }
            });

            let (ptx, mut prx) = mpsc::unbounded_channel();
            let perm_fwd_tx = tx.clone();
            let perm_fwd = tokio::spawn(async move {
                while let Some(request) = prx.recv().await {
                    let _ = perm_fwd_tx.send(GuiMsg::PermissionRequest { run_id, request });
                }
            });

            let exec = Executor::new(cfg, st, reg, qm).with_permission_tx(Some(ptx));
            if let Err(e) = exec
                .execute_decision(decision, &sid, &user_prompt, mode, ws, &changed, &quotas, etx)
                .await
            {
                let _ = tx.send(GuiMsg::Exec {
                    run_id,
                    event: ExecEvent::Error(e.to_string()),
                });
            }
            drop(exec);
            let _ = fwd.await;
            let _ = perm_fwd.await;
        });
        self.active_abort = Some(handle.abort_handle());
    }

    pub(crate) fn save_config_editor(&mut self) {
        let raw = self.config_editor.buffer.text().to_string();
        match toml::from_str::<Config>(&raw) {
            Ok(new_cfg) => {
                let path = self.config_editor.path.clone();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(&path, &raw) {
                    Ok(()) => {
                        self.permission_mode = new_cfg.default_mode;
                        let _ = self
                            .storage
                            .update_session_mode(&self.active_session_id, self.permission_mode);
                        self.config = new_cfg.clone();
                        self.registry = Arc::new(ProviderRegistry::from_config(&new_cfg));
                        self.quota = Arc::new(QuotaManager::new(
                            new_cfg,
                            self.storage.clone(),
                            self.registry.clone(),
                        ));
                        self.manual_override = None;
                        self.config_editor.dirty = false;
                        self.config_editor.error = None;
                        self.config_editor.open = false;
                        self.spawn_refresh();
                        self.spawn_model_discovery();
                        self.status_message = "Config saved & hot-reloaded".to_string();
                    }
                    Err(e) => {
                        self.config_editor.error = Some(format!("Write error: {e}"));
                    }
                }
            }
            Err(e) => {
                self.config_editor.error = Some(e.to_string());
            }
        }
    }

    pub(crate) fn resolve_permission(&mut self, decision: PermissionDecision) {
        if let Some(req) = self.pending_permission.take() {
            if decision == PermissionDecision::AllowSession {
                self.allowed_session_tools
                    .insert(format!("{}:{}", req.provider, req.tool_name));
            }
            self.status_message = match decision {
                PermissionDecision::AllowOnce => format!("Allowed {}", req.tool_name),
                PermissionDecision::AllowSession => {
                    format!("Allowed {} for session", req.tool_name)
                }
                PermissionDecision::Deny => format!("Denied {}", req.tool_name),
            };
            let _ = req.reply.send(decision);
        }
    }

    pub(crate) fn accept_pending_plan(&mut self, always_allow: bool) {
        let Some(chosen) = self.pending_plan.take() else {
            return;
        };
        if always_allow {
            match chosen.consent_kind {
                ConsentKind::ModelSwitch => self.config.router.confirm_model_switch = false,
                ConsentKind::Expensive => self.config.router.confirm_expensive = false,
                ConsentKind::ExpensiveAndSwitch => {
                    self.config.router.confirm_expensive = false;
                    self.config.router.confirm_model_switch = false;
                }
                ConsentKind::MultiCli => self.config.router.confirm_multi_cli = false,
            }
            let _ = self.config.save_global();
        }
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
        self.dispatch_execution(chosen.user_prompt, final_decision);
    }

    pub(crate) fn cancel_pending_plan(&mut self) {
        if let Some(plan) = self.pending_plan.take() {
            if matches!(self.entries.last(), Some(e) if matches!(e.kind, ChatEntryKind::User) && e.text == plan.user_prompt)
            {
                self.entries.pop();
            }
            if self.input.is_empty() {
                self.input.insert(&plan.user_prompt);
            }
            self.status_message = "Plan cancelled — prompt restored".to_string();
        }
    }

    fn consent_reason_for(&self, decision: &RouteDecision) -> Option<(ConsentKind, String)> {
        if self.config.routing_mode == RoutingMode::Single || self.manual_override.is_some() {
            return None;
        }
        match decision {
            RouteDecision::Decomposed { subtasks, .. } if self.config.router.confirm_multi_cli => {
                Some((
                    ConsentKind::MultiCli,
                    format!(
                        "Multi-CLI plan wants to run {} subtasks across providers",
                        subtasks.len()
                    ),
                ))
            }
            RouteDecision::Single { effort, target, .. } => {
                let expensive = self.config.tier.is_none()
                    && self.config.router.confirm_expensive
                    && is_expensive_model(&target.model, *effort);
                let switched = self.config.router.confirm_model_switch
                    && self
                        .last_used_target
                        .as_deref()
                        .is_some_and(|prev| prev != target.display_id());
                match (expensive, switched) {
                    (true, true) => Some((
                        ConsentKind::ExpensiveAndSwitch,
                        format!("Switch to {} ({effort} / expensive)", target.display_id()),
                    )),
                    (true, false) => Some((
                        ConsentKind::Expensive,
                        format!("High-effort/expensive model: {} ({effort})", target.display_id()),
                    )),
                    (false, true) => Some((
                        ConsentKind::ModelSwitch,
                        format!("Switch model to {}", target.display_id()),
                    )),
                    (false, false) => None,
                }
            }
            _ => None,
        }
    }

    fn available_alternatives(&self) -> Vec<ModelTarget> {
        let mut list = Vec::new();
        let Ok(cfg) = self.config.scoped(&self.discovered_models) else {
            return list;
        };
        for level in [
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::Deep,
        ] {
            for t in cfg.tiers.targets_for(level) {
                let eligible = self.quotas.is_empty()
                    || self
                        .quotas
                        .iter()
                        .any(|q| q.provider == t.provider && q.eligible);
                if eligible
                    && !list
                        .iter()
                        .any(|x: &ModelTarget| x.provider == t.provider && x.model == t.model)
                {
                    list.push(t.clone());
                }
            }
        }
        list
    }

    fn handle_bg_msg(&mut self, msg: GuiMsg) {
        match msg {
            GuiMsg::Quotas(q) => self.quotas = q,
            GuiMsg::Git(g) => {
                if let Some(idx) = self.diff_selected_file {
                    if idx >= g.files.len() {
                        self.diff_selected_file = None;
                    }
                }
                self.git = g;
            }
            GuiMsg::WorkspaceFiles(f) => self.workspace_files = f,
            GuiMsg::DiscoveredModels(m) => self.discovered_models = m,
            GuiMsg::Compacted {
                run_id,
                summary,
                turn_count,
                via,
            } => {
                if run_id != self.current_run_id {
                    return;
                }
                self.busy = false;
                self.busy_started_at = None;
                self.active_abort = None;
                self.status_message = format!("Compacted {turn_count} turns ({via})");
                self.entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: format!("[compacted {turn_count} turn(s) via {via}]\n{summary}"),
                });
            }
            GuiMsg::PermissionRequest { run_id, request } => {
                if run_id != self.current_run_id {
                    let _ = request.reply.send(PermissionDecision::Deny);
                    return;
                }
                let key = format!("{}:{}", request.provider, request.tool_name);
                if self.allowed_session_tools.contains(&key) {
                    let _ = request.reply.send(PermissionDecision::AllowSession);
                    return;
                }
                self.status_message = format!(
                    "Permission requested: {} ({})",
                    request.tool_name, request.provider
                );
                self.pending_permission = Some(request);
            }
            GuiMsg::PlanReady {
                run_id,
                user_prompt,
                decision,
            } => {
                if run_id != self.current_run_id {
                    return;
                }
                if let Some((consent_kind, consent_reason)) = self.consent_reason_for(&decision) {
                    let alternatives = self.available_alternatives();
                    self.pending_plan = Some(PendingPlan {
                        user_prompt,
                        decision,
                        consent_kind,
                        consent_reason,
                        alternatives,
                        selected_option: 0,
                    });
                    self.busy = false;
                    self.busy_started_at = None;
                    self.status_message = "Model consent required".to_string();
                } else {
                    self.dispatch_execution(user_prompt, decision);
                }
            }
            GuiMsg::Exec { run_id, event } => {
                if run_id != self.current_run_id {
                    return;
                }
                match event {
                    ExecEvent::Routed(decision) => match &decision {
                        RouteDecision::Single {
                            effort,
                            target,
                            reason,
                            routed_by,
                        } => {
                            self.last_routed_label = target.display_id();
                            self.entries.push(ChatEntry {
                                kind: ChatEntryKind::System,
                                text: format!(
                                    "[routed by {routed_by}] {} (effort: {effort}) — {reason}",
                                    target.display_id()
                                ),
                            });
                        }
                        RouteDecision::Decomposed {
                            reason,
                            subtasks,
                            routed_by,
                        } => {
                            self.last_routed_label = format!("multi ({} tasks)", subtasks.len());
                            self.entries.push(ChatEntry {
                                kind: ChatEntryKind::System,
                                text: format!(
                                    "[decomposed by {routed_by}] {} subtasks — {reason}",
                                    subtasks.len()
                                ),
                            });
                        }
                        RouteDecision::Council {
                            reason, members, ..
                        } => {
                            self.last_routed_label = format!("council ({})", members.len());
                            self.entries.push(ChatEntry {
                                kind: ChatEntryKind::System,
                                text: format!("[council] {reason}"),
                            });
                        }
                        RouteDecision::Pipeline {
                            reason,
                            builder,
                            reviewer,
                        } => {
                            self.last_routed_label =
                                format!("{} -> {}", builder.provider, reviewer.provider);
                            self.entries.push(ChatEntry {
                                kind: ChatEntryKind::System,
                                text: format!("[pipeline] {reason}"),
                            });
                        }
                    },
                    ExecEvent::Worker(wu) => {
                        if let Some(&idx) = self.worker_index.get(&wu.worker_id) {
                            self.workers[idx] = wu.clone();
                        } else {
                            let idx = self.workers.len();
                            self.worker_index.insert(wu.worker_id.clone(), idx);
                            self.workers.push(wu.clone());
                        }
                        if let Some(&sidx) = self.live_stream_index.get(&wu.worker_id) {
                            self.live_streams[sidx].state = wu.state;
                            self.live_streams[sidx].detail = wu.detail;
                        } else {
                            let sidx = self.live_streams.len();
                            self.live_stream_index.insert(wu.worker_id.clone(), sidx);
                            self.live_streams.push(LiveWorkerStream {
                                worker_id: wu.worker_id,
                                title: wu.title,
                                provider: wu.provider,
                                model: wu.model,
                                text: String::new(),
                                thinking_chars: 0,
                                state: wu.state,
                                detail: wu.detail,
                            });
                        }
                    }
                    ExecEvent::Stream(sev) => match sev {
                        StreamEvent::TextDelta { worker_id, delta } => {
                            if let Some(&idx) = self.live_stream_index.get(&worker_id) {
                                self.live_streams[idx].thinking_chars = 0;
                                self.live_streams[idx].text.push_str(&delta);
                            } else {
                                let idx = self.live_streams.len();
                                self.live_stream_index.insert(worker_id.clone(), idx);
                                self.live_streams.push(LiveWorkerStream {
                                    worker_id: worker_id.clone(),
                                    title: worker_id,
                                    provider: "worker".to_string(),
                                    model: String::new(),
                                    text: delta,
                                    thinking_chars: 0,
                                    state: WorkerState::Running,
                                    detail: None,
                                });
                            }
                        }
                        StreamEvent::ThinkingDelta { worker_id, delta } => {
                            if let Some(&idx) = self.live_stream_index.get(&worker_id) {
                                self.live_streams[idx].thinking_chars += delta.len();
                            }
                        }
                        StreamEvent::ToolActivity { name, summary, .. } => {
                            self.entries.push(ChatEntry {
                                kind: ChatEntryKind::Tool { name },
                                text: summary,
                            });
                        }
                        StreamEvent::RateLimited {
                            provider, message, ..
                        } => {
                            self.entries.push(ChatEntry {
                                kind: ChatEntryKind::System,
                                text: format!("[rate-limit] {provider}: {message}"),
                            });
                        }
                        _ => {}
                    },
                    ExecEvent::Failover { from, to, reason } => {
                        self.last_routed_label = to.clone();
                        self.entries.push(ChatEntry {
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
                        self.live_streams.clear();
                        self.live_stream_index.clear();
                        self.busy = false;
                        self.busy_started_at = None;
                        self.active_abort = None;
                        if provider != "multi"
                            && provider != "council"
                            && provider != "pipeline"
                            && !model.is_empty()
                        {
                            self.last_used_target = Some(format!("{provider}:{model}"));
                        }
                        self.session_cost_usd = self
                            .storage
                            .session_cost(&self.active_session_id)
                            .unwrap_or(self.session_cost_usd + usage.cost_usd);
                        self.entries.push(ChatEntry {
                            kind: ChatEntryKind::Assistant {
                                provider,
                                model,
                                usage: Some(usage),
                            },
                            text: final_text,
                        });
                        self.status_message = format!("Done in {duration_ms}ms");
                        self.spawn_refresh();
                        if let Some(next) = self.queued_prompts.pop_front() {
                            self.submit_prompt(next);
                        }
                    }
                    ExecEvent::Error(err) => {
                        self.live_streams.clear();
                        self.live_stream_index.clear();
                        self.busy = false;
                        self.busy_started_at = None;
                        self.active_abort = None;
                        self.entries.push(ChatEntry {
                            kind: ChatEntryKind::Error,
                            text: err,
                        });
                        self.status_message = "Error occurred".to_string();
                        self.spawn_refresh();
                    }
                }
            }
        }
    }

    pub(crate) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let shift = ks.modifiers.shift;
        let key = ks.key.as_str();

        // 1. Permission modal keys
        if self.pending_permission.is_some() {
            match key {
                "y" | "enter" => self.resolve_permission(PermissionDecision::AllowOnce),
                "a" => self.resolve_permission(PermissionDecision::AllowSession),
                "n" | "escape" => self.resolve_permission(PermissionDecision::Deny),
                _ => {}
            }
            cx.notify();
            return;
        }

        // 2. Config editor modal keys
        if self.config_editor.open {
            match key {
                "escape" => {
                    self.config_editor.open = false;
                }
                "s" if ctrl => self.save_config_editor(),
                "v" if ctrl => {
                    if let Some(item) = cx.read_from_clipboard() {
                        if let Some(txt) = item.text() {
                            self.config_editor.buffer.insert(&txt);
                            self.config_editor.dirty = true;
                            self.config_editor.error = None;
                        }
                    }
                }
                "backspace" => {
                    self.config_editor.buffer.backspace();
                    self.config_editor.dirty = true;
                }
                "delete" => {
                    self.config_editor.buffer.delete();
                    self.config_editor.dirty = true;
                }
                "left" => self.config_editor.buffer.left(),
                "right" => self.config_editor.buffer.right(),
                "up" => self.config_editor.buffer.up(),
                "down" => self.config_editor.buffer.down(),
                "home" => self.config_editor.buffer.home(),
                "end" => self.config_editor.buffer.end(),
                "enter" => {
                    self.config_editor.buffer.insert_char('\n');
                    self.config_editor.dirty = true;
                }
                "tab" => {
                    self.config_editor.buffer.insert("  ");
                    self.config_editor.dirty = true;
                }
                _ if !ctrl => {
                    if let Some(ref ch) = ks.key_char {
                        self.config_editor.buffer.insert(ch);
                        self.config_editor.dirty = true;
                        self.config_editor.error = None;
                    }
                }
                _ => {}
            }
            cx.notify();
            return;
        }

        // 3. Consent modal keys
        if self.pending_plan.is_some() {
            match key {
                "escape" => self.cancel_pending_plan(),
                "enter" => self.accept_pending_plan(false),
                "a" => self.accept_pending_plan(true),
                "up" => {
                    if let Some(ref mut p) = self.pending_plan {
                        p.selected_option = p.selected_option.saturating_sub(1);
                    }
                }
                "down" => {
                    if let Some(ref mut p) = self.pending_plan {
                        if p.selected_option < p.alternatives.len() {
                            p.selected_option += 1;
                        }
                    }
                }
                _ => {}
            }
            cx.notify();
            return;
        }

        // 4. Global shortcuts
        if key == "escape" {
            if self.autocomplete.is_some() {
                self.autocomplete = None;
            } else if self.single_picker_open {
                self.single_picker_open = false;
            } else if self.busy {
                self.stop_active();
            }
            cx.notify();
            return;
        }
        if key == "tab" && shift {
            self.cycle_permission_mode();
            cx.notify();
            return;
        }
        if ctrl && key == "y" {
            if let Some(reply) = self.entries.iter().rev().find_map(|e| match e.kind {
                ChatEntryKind::Assistant { .. } => Some(e.text.clone()),
                _ => None,
            }) {
                self.copy_text(&reply, "latest reply", cx);
            }
            cx.notify();
            return;
        }
        if ctrl && key == "v" {
            if let Some(item) = cx.read_from_clipboard() {
                if let Some(txt) = item.text() {
                    self.input.insert(&txt);
                    self.refresh_autocomplete();
                }
            }
            cx.notify();
            return;
        }

        // 5. Autocomplete navigation
        if let Some(ref mut ac) = self.autocomplete {
            match key {
                "up" => {
                    ac.selected_idx = ac.selected_idx.saturating_sub(1);
                    cx.notify();
                    return;
                }
                "down" => {
                    if ac.selected_idx + 1 < ac.items.len() {
                        ac.selected_idx += 1;
                    }
                    cx.notify();
                    return;
                }
                "tab" => {
                    self.accept_autocomplete();
                    self.refresh_autocomplete();
                    cx.notify();
                    return;
                }
                "enter" if !shift => {
                    let exact_slash = ac.kind == AutocompleteKind::SlashCommand
                        && ac
                            .items
                            .get(ac.selected_idx)
                            .is_some_and(|i| i.label == self.input.text().trim());
                    if !exact_slash {
                        self.accept_autocomplete();
                        self.refresh_autocomplete();
                        cx.notify();
                        return;
                    }
                    self.autocomplete = None;
                }
                _ => {}
            }
        }

        // 6. Prompt composer editing
        match key {
            "enter" if shift => {
                self.input.insert_char('\n');
                self.refresh_autocomplete();
            }
            "enter" => self.send_input(),
            "backspace" if ctrl => {
                self.input.delete_word();
                self.refresh_autocomplete();
            }
            "backspace" => {
                self.input.backspace();
                self.refresh_autocomplete();
            }
            "delete" => {
                self.input.delete();
                self.refresh_autocomplete();
            }
            "left" if ctrl => self.input.word_left(),
            "right" if ctrl => self.input.word_right(),
            "left" => self.input.left(),
            "right" => self.input.right(),
            "home" => self.input.home(),
            "end" => self.input.end(),
            "up" => {
                if self.input.is_empty()
                    || (self.history_cursor.is_some() && !self.input.text().contains('\n'))
                {
                    if !self.prompt_history.is_empty() {
                        let next_idx = match self.history_cursor {
                            None => {
                                self.history_draft = self.input.text().to_string();
                                self.prompt_history.len() - 1
                            }
                            Some(0) => 0,
                            Some(i) => i - 1,
                        };
                        self.history_cursor = Some(next_idx);
                        let txt = self.prompt_history[next_idx].clone();
                        self.input.clear();
                        self.input.insert(&txt);
                    }
                } else {
                    self.input.up();
                }
            }
            "down" => {
                if let Some(idx) = self.history_cursor {
                    if idx + 1 >= self.prompt_history.len() {
                        self.history_cursor = None;
                        let draft = std::mem::take(&mut self.history_draft);
                        self.input.clear();
                        self.input.insert(&draft);
                    } else {
                        let next_idx = idx + 1;
                        self.history_cursor = Some(next_idx);
                        let txt = self.prompt_history[next_idx].clone();
                        self.input.clear();
                        self.input.insert(&txt);
                    }
                } else {
                    self.input.down();
                }
            }
            _ if !ctrl => {
                if let Some(ref ch) = ks.key_char {
                    self.history_cursor = None;
                    self.input.insert(ch);
                    self.refresh_autocomplete();
                }
            }
            _ => {}
        }
        cx.notify();
    }

    pub(crate) fn refresh_autocomplete(&mut self) {
        let text = self.input.text();
        let cursor = self.input.cursor().min(text.len());
        let before = &text[..cursor];

        if before.starts_with('/') && !before.contains(char::is_whitespace) {
            let query = before.to_ascii_lowercase();
            let cmds: &[(&str, &str)] = &[
                ("/multi", "Specialist + quota routing"),
                ("/council", "Parallel multi-CLI + synthesis"),
                ("/pipeline", "Build -> cross-provider review"),
                ("/single", "Direct single-CLI wrapper"),
                ("/tier", "Set model tier (cheap|mid|expensive|off)"),
                ("/compact", "Summarize session into checkpoint"),
                ("/config", "Open live config.toml editor"),
                ("/refresh", "Refresh quotas, models & git"),
                ("/new", "New session"),
                ("/clear", "Clear visible stream"),
                ("/help", "Show help"),
            ];
            let items: Vec<_> = cmds
                .iter()
                .filter(|(c, _)| c.starts_with(&query) || c.contains(&query[1..]))
                .take(8)
                .map(|(c, d)| crate::tui::state::AutocompleteItem {
                    label: (*c).to_string(),
                    description: (*d).to_string(),
                    insert: format!("{c} "),
                })
                .collect();
            self.autocomplete = if items.is_empty() {
                None
            } else {
                Some(AutocompleteState {
                    kind: AutocompleteKind::SlashCommand,
                    token_start: 0,
                    token_end: cursor,
                    items,
                    selected_idx: 0,
                })
            };
            return;
        }

        let token_start = before.rfind(char::is_whitespace).map_or(0, |i| i + 1);
        let token = &before[token_start..];
        if let Some(raw_q) = token.strip_prefix('@') {
            let q = raw_q.to_ascii_lowercase();
            let items: Vec<_> = self
                .workspace_files
                .iter()
                .filter(|p| q.is_empty() || p.to_ascii_lowercase().contains(&q))
                .take(8)
                .map(|p| crate::tui::state::AutocompleteItem {
                    label: format!("@{p}"),
                    description: String::new(),
                    insert: format!("@{p} "),
                })
                .collect();
            self.autocomplete = if items.is_empty() {
                None
            } else {
                Some(AutocompleteState {
                    kind: AutocompleteKind::FileMention,
                    token_start,
                    token_end: cursor,
                    items,
                    selected_idx: 0,
                })
            };
            return;
        }
        self.autocomplete = None;
    }

    pub(crate) fn accept_autocomplete(&mut self) {
        if let Some(ac) = self.autocomplete.take() {
            if let Some(item) = ac.items.get(ac.selected_idx) {
                self.input
                    .replace_range(ac.token_start, ac.token_end, &item.insert);
            }
        }
    }
}
