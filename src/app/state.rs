use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use ratatui::layout::Rect;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::agents::{AgentState, AgentTask};
use crate::app::input::InputBuffer;
use crate::config::{Config, EffortLevel, ModelTarget, PermissionMode, RoutingMode};
use crate::git::{DiffFile, GitSnapshot};
use crate::orchestrator::executor::{WorkerState, WorkerUpdate};
use crate::orchestrator::router::RouteDecision;
use crate::providers::control::ControlHub;
use crate::providers::{AgentQuestion, PermissionDecision, ToolPermissionRequest};
use crate::quota::ProviderQuotaStatus;
use crate::setup::ProviderSetupInfo;
use crate::storage::{SessionRecord, TurnRecord, UsageStats};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Center,
    Left,
    Right,
}

impl FocusPane {
    pub fn next(self) -> Self {
        match self {
            Self::Center => Self::Left,
            Self::Left => Self::Right,
            Self::Right => Self::Center,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ChatEntryKind {
    User,
    Assistant {
        provider: String,
        model: String,
        usage: Option<UsageStats>,
    },
    System,
    Tool {
        name: String,
    },
    Error,
}

#[derive(Debug, Clone)]
pub struct ChatEntry {
    pub kind: ChatEntryKind,
    pub text: String,
}

/// A tool permission waiting for the user. `owner` is the agent that asked, or `None` for
/// the main chat.
pub struct PendingPermission {
    pub owner: Option<String>,
    pub request: ToolPermissionRequest,
}

/// Where a question came from, and what answering it does.
pub enum QuestionSource {
    /// Asked by a running turn, which waits on `reply`. `owner` is as for permissions.
    MidTurn {
        owner: Option<String>,
        reply: oneshot::Sender<Option<Vec<Vec<String>>>>,
    },
    /// A choice a finished plan-mode reply offered. Picking one sends it as the next prompt to
    /// the same model, so the agent carries on in the session it has.
    PostTurn { target: ModelTarget },
}

/// The options of a list of `count` that fit in `rows`, kept around `cursor`. The picker draws
/// this window and clicks find their row in it, so both use this one function.
pub fn option_window(cursor: usize, count: usize, rows: usize) -> std::ops::Range<usize> {
    let rows = rows.max(1).min(count.max(1));
    let start = cursor
        .saturating_sub(rows / 2)
        .min(count.saturating_sub(rows));
    start..(start + rows).min(count)
}

/// A question the user answers in the picker. Answers collect one question at a time.
pub struct PendingQuestion {
    pub source: QuestionSource,
    pub provider: String,
    pub questions: Vec<AgentQuestion>,
    /// Which of `questions` is on screen.
    pub step: usize,
    /// The highlighted option of the question on screen.
    pub cursor: usize,
    /// Multi-select ticks for the question on screen.
    pub ticked: Vec<bool>,
    /// The labels chosen for each finished question.
    pub answers: Vec<Vec<String>>,
}

impl PendingQuestion {
    pub fn new(source: QuestionSource, provider: String, questions: Vec<AgentQuestion>) -> Self {
        let mut pending = Self {
            source,
            provider,
            questions,
            step: 0,
            cursor: 0,
            ticked: Vec::new(),
            answers: Vec::new(),
        };
        pending.reset_step();
        pending
    }

    pub fn current(&self) -> Option<&AgentQuestion> {
        self.questions.get(self.step)
    }

    /// Clears the highlight and ticks for the question now on screen.
    pub fn reset_step(&mut self) {
        self.cursor = 0;
        self.ticked = vec![false; self.current().map_or(0, |q| q.options.len())];
    }

    /// Moves the highlight by `delta` rows, stopping at the first and last option.
    pub fn move_cursor(&mut self, delta: isize) {
        let count = self.ticked.len();
        if count == 0 {
            return;
        }
        self.cursor = (self.cursor as isize + delta).clamp(0, count as isize - 1) as usize;
    }

    /// Ticks or unticks an option of a multi-select question.
    pub fn toggle(&mut self, index: usize) {
        if let Some(ticked) = self.ticked.get_mut(index) {
            *ticked = !*ticked;
        }
    }

    /// The options that fit in `rows`, kept around the highlight.
    pub fn visible_range(&self, rows: usize) -> std::ops::Range<usize> {
        option_window(self.cursor, self.ticked.len(), rows)
    }

    /// The labels the user has picked for the question on screen. A multi-select with nothing
    /// ticked takes the highlighted option, so Enter always answers.
    pub fn picked_labels(&self) -> Vec<String> {
        let Some(question) = self.current() else {
            return Vec::new();
        };
        if question.multi_select && self.ticked.iter().any(|t| *t) {
            question
                .options
                .iter()
                .zip(&self.ticked)
                .filter(|(_, ticked)| **ticked)
                .map(|(o, _)| o.label.clone())
                .collect()
        } else {
            question
                .options
                .get(self.cursor)
                .map(|o| vec![o.label.clone()])
                .unwrap_or_default()
        }
    }
}

/// Something in the top bar that reacts to a click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopChip {
    Mode(RoutingMode),
    Tier,
    Permission,
}

/// What one row of the sidebar shows, for clicks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarRow {
    Main,
    Agent(String),
    Session(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentKind {
    ModelSwitch,
    Expensive,
    ExpensiveAndSwitch,
    MultiCli,
}

#[derive(Debug, Clone)]
pub struct PendingPlan {
    pub user_prompt: String,
    pub decision: RouteDecision,
    pub consent_kind: ConsentKind,
    pub consent_reason: String,
    pub alternatives: Vec<ModelTarget>,
    /// `0` = accept router's proposed decision; `1..=alternatives.len()` = pick that alternative model.
    pub selected_option: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DividerDrag {
    LeftCenter,
    CenterRight,
}

#[derive(Debug, Clone)]
pub struct LiveWorkerStream {
    #[allow(dead_code)]
    pub worker_id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub text: String,
    pub thinking_chars: usize,
    pub state: WorkerState,
    pub detail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SetupWizardState {
    pub open: bool,
    /// 0 = CLI check & install guide, 1 = Execution & Permission mode, 2 = Router & Consent rules
    pub step: usize,
    pub routing_mode: RoutingMode,
    pub permission_mode: PermissionMode,
    pub router_candidates: Vec<ModelTarget>,
    pub selected_router_idx: usize,
    pub confirm_model_switch: bool,
    pub confirm_expensive: bool,
    pub confirm_multi_cli: bool,
}

impl SetupWizardState {
    pub fn from_config(config: &Config, open: bool) -> Self {
        let router_candidates = config.router.candidates();
        Self {
            open,
            step: 0,
            routing_mode: config.routing_mode,
            permission_mode: config.default_mode,
            router_candidates,
            selected_router_idx: 0,
            confirm_model_switch: config.router.confirm_model_switch,
            confirm_expensive: config.router.confirm_expensive,
            confirm_multi_cli: config.router.confirm_multi_cli,
        }
    }

    pub fn refresh_router_candidates(&mut self, discovered: &[ModelTarget]) {
        let agy_models: Vec<String> = discovered
            .iter()
            .filter(|t| t.provider == "agy")
            .map(|t| t.model.clone())
            .collect();
        let oc_models: Vec<String> = discovered
            .iter()
            .filter(|t| t.provider == "opencode")
            .map(|t| t.model.clone())
            .collect();
        let agy_best = crate::setup::pick_cheapest_agy_medium(&agy_models);
        let oc_free = crate::setup::pick_opencode_free_model(&oc_models)
            .unwrap_or_else(|| "opencode/muse-ember-1.1-free".to_string());
        self.router_candidates = vec![
            ModelTarget::new("agy", agy_best, EffortLevel::Medium),
            ModelTarget::new("opencode", oc_free, EffortLevel::Medium),
            ModelTarget::new("claude", "haiku", EffortLevel::Low),
        ];
        self.selected_router_idx = self
            .selected_router_idx
            .min(self.router_candidates.len().saturating_sub(1));
    }
}

#[derive(Debug, Clone)]
pub struct ModePickerState {
    pub open: bool,
    pub routing_mode: RoutingMode,
    pub permission_mode: PermissionMode,
    pub tier: Option<String>,
    pub all_targets: Vec<ModelTarget>,
    pub filter: String,
    pub selected_target_idx: usize,
}

impl ModePickerState {
    pub fn from_config(
        config: &Config,
        permission_mode: PermissionMode,
        discovered: &[ModelTarget],
    ) -> Self {
        let mut picker = Self {
            open: false,
            routing_mode: config.routing_mode,
            permission_mode,
            tier: config.tier.clone(),
            all_targets: Vec::new(),
            filter: String::new(),
            selected_target_idx: 0,
        };
        picker.rebuild_targets(config, discovered);
        picker
    }

    pub fn rebuild_targets(&mut self, config: &Config, discovered: &[ModelTarget]) {
        let mut probe_cfg = config.clone();
        probe_cfg.tier = self.tier.clone();

        let mut all_targets: Vec<ModelTarget> = Vec::new();
        let mut push_unique = |t: ModelTarget| {
            if !all_targets
                .iter()
                .any(|x| x.provider == t.provider && x.model == t.model)
            {
                all_targets.push(t);
            }
        };

        push_unique(probe_cfg.single_target.clone());
        for level in [
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::Deep,
        ] {
            for t in probe_cfg.tiers.targets_for(level) {
                push_unique(t.clone());
            }
        }
        for (name, pcfg) in &probe_cfg.providers {
            if pcfg.enabled {
                push_unique(ModelTarget::new(
                    name,
                    &pcfg.default_model,
                    EffortLevel::Medium,
                ));
            }
        }
        for t in discovered {
            push_unique(t.clone());
        }

        all_targets.retain(|t| probe_cfg.allows(&t.provider, &t.model));

        let selected_target_idx = all_targets
            .iter()
            .position(|t| {
                t.provider == config.single_target.provider && t.model == config.single_target.model
            })
            .unwrap_or(0);

        self.all_targets = all_targets;
        self.selected_target_idx = selected_target_idx;
    }

    pub fn filtered_targets(&self) -> Vec<&ModelTarget> {
        let q = self.filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.all_targets.iter().collect();
        }
        self.all_targets
            .iter()
            .filter(|t| t.display_id().to_ascii_lowercase().contains(&q))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutocompleteKind {
    SlashCommand,
    FileMention,
}

#[derive(Debug, Clone)]
pub struct AutocompleteItem {
    pub label: String,
    pub description: String,
    pub insert: String,
}

#[derive(Debug, Clone)]
pub struct AutocompleteState {
    pub kind: AutocompleteKind,
    pub token_start: usize,
    pub token_end: usize,
    pub items: Vec<AutocompleteItem>,
    pub selected_idx: usize,
}

pub(crate) const SLASH_COMMANDS: &[(&str, &str)] = &[
    (
        "/task",
        "Run on a parallel agent (/task [cli[:model]] <task>)",
    ),
    (
        "/merge",
        "Merge the viewed agent's changes into the workspace",
    ),
    ("/discard", "Delete the viewed agent and its worktree"),
    ("/main", "Back to the main chat"),
    ("/clear-queue", "Drop queued messages"),
    ("/multi", "Switch to MULTI specialist + quota routing"),
    (
        "/council",
        "Switch to COUNCIL parallel multi-CLI + synthesis",
    ),
    (
        "/pipeline",
        "Switch to PIPELINE build -> cross-provider review",
    ),
    (
        "/single",
        "Switch to SINGLE-CLI wrapper (/single cli[:model])",
    ),
    (
        "/tier",
        "Set or inspect model tier (/tier cheap|mid|expensive|off)",
    ),
    ("/cheap", "Switch to cheap model tier"),
    ("/mid", "Switch to mid model tier"),
    ("/expensive", "Switch to expensive model tier"),
    (
        "/mode",
        "Open Mode/Tier picker or set perms (/mode ask|code|yolo)",
    ),
    (
        "/use",
        "Manual override for next turns (/use cli[:model] | auto)",
    ),
    (
        "/effort",
        "Force effort level (/effort low|medium|high|deep|auto)",
    ),
    (
        "/compact",
        "Summarize session history into a compact checkpoint",
    ),
    ("/config", "Open live config.toml editor (F8)"),
    ("/diff", "Open zoomed Git Diff viewer (F7)"),
    ("/new", "Start a new session (/new [title])"),
    ("/resume", "Resume a saved session (/resume <id|title>)"),
    ("/delete", "Delete the active session"),
    ("/copy", "Copy latest assistant reply to clipboard"),
    (
        "/refresh",
        "Refresh provider quotas, models, and git status",
    ),
    (
        "/mouse",
        "Toggle mouse capture vs free terminal text selection (F3)",
    ),
    ("/setup", "Open the 3-step CLI setup wizard"),
    ("/clear", "Clear visible chat stream"),
    (
        "/stop",
        "Stop everything (Esc), or one worker/agent (/stop <agent|cli>)",
    ),
    (
        "/btw",
        "Message a running agent mid-turn (/btw [agent|cli|all] <text>)",
    ),
    (
        "/voice",
        "Hands-free voice-to-text (Ctrl+Space), or /voice setup",
    ),
    ("/help", "Shortcuts, or ask about kern (/help <question>)"),
    ("/quit", "Exit kern"),
];

#[derive(Debug, Clone, Default)]
pub struct ConfigEditorState {
    pub open: bool,
    pub path: PathBuf,
    pub buffer: InputBuffer,
    pub scroll: usize,
    pub error: Option<String>,
    pub dirty: bool,
    pub open_external_requested: bool,
}

impl ConfigEditorState {
    pub fn open_from_config(config: &Config) -> Self {
        let path = Config::global_config_path().unwrap_or_else(|_| PathBuf::from("config.toml"));
        let raw = if path.exists() {
            std::fs::read_to_string(&path)
                .unwrap_or_else(|_| toml::to_string_pretty(config).unwrap_or_default())
        } else {
            toml::to_string_pretty(config).unwrap_or_default()
        };
        let mut buffer = InputBuffer::default();
        buffer.insert(&raw);
        buffer.move_to_start();
        Self {
            open: true,
            path,
            buffer,
            scroll: 0,
            error: None,
            dirty: false,
            open_external_requested: false,
        }
    }
}

/// A mouse selection in the transcript. Points are (column in the text area, transcript line
/// counted from the top of the transcript), so the selection stays on its text while it scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatSelection {
    pub anchor: (u16, usize),
    pub head: (u16, usize),
    /// The button is still down.
    pub dragging: bool,
    /// The button came up: copy the selection on the next frame.
    pub copy: bool,
}

impl ChatSelection {
    /// The two ends, first one first, ordered by line and then column.
    pub fn ordered(&self) -> ((u16, usize), (u16, usize)) {
        let key = |p: (u16, usize)| (p.1, p.0);
        if key(self.anchor) <= key(self.head) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Whether the cell at `col` on transcript line `line` is selected.
    pub fn contains(&self, col: u16, line: usize) -> bool {
        let ((c0, l0), (c1, l1)) = self.ordered();
        if line < l0 || line > l1 {
            return false;
        }
        (line > l0 || col >= c0) && (line < l1 || col <= c1)
    }
}

#[derive(Debug, Clone, Default)]
pub struct UiRegions {
    pub top_bar: Rect,
    pub body_area: Rect,
    pub left_pane: Rect,
    pub center_pane: Rect,
    pub right_pane: Rect,
    pub sessions_pane: Rect,
    pub quotas_pane: Rect,
    pub chat_pane: Rect,
    /// Where the transcript's text is drawn, inside the chat pane's margins.
    pub chat_text: Rect,
    pub input_pane: Rect,
    pub workers_pane: Rect,
    pub diff_pane: Rect,
    pub diff_files_pane: Rect,
    pub diff_back_bar: Rect,
    pub diff_content_pane: Rect,
    pub diff_zoom_modal: Rect,
    pub mode_modal: Rect,
    pub mode_routing_row: Rect,
    pub mode_tier_row: Rect,
    pub mode_perm_row: Rect,
    pub mode_list_pane: Rect,
    pub consent_modal: Rect,
    pub consent_list_pane: Rect,
    pub question_modal: Rect,
    pub question_list_pane: Rect,
    pub config_editor_modal: Rect,
    pub top_chips: Vec<(Rect, TopChip)>,
    pub sidebar_rows: Vec<(u16, SidebarRow)>,
    pub merge_button: Rect,
    pub discard_button: Rect,
}

impl UiRegions {
    pub fn contains(rect: Rect, col: u16, row: u16) -> bool {
        col >= rect.x
            && col < rect.x.saturating_add(rect.width)
            && row >= rect.y
            && row < rect.y.saturating_add(rect.height)
    }
}

pub struct AppState {
    pub workspace: PathBuf,
    /// Hands-free (voice-to-text) state, and the recorder while a clip is being captured.
    pub voice: super::voice::VoiceState,
    pub voice_recorder: Option<super::voice::Recorder>,
    pub voice_live: Option<super::voice::VoiceLiveSpan>,
    pub next_voice_session_id: u64,
    pub voice_setup: super::voice_setup::VoiceSetupState,
    /// Whether the terminal reports key release, which hold-to-talk needs.
    pub keyboard_release_events: bool,
    pub config: Config,
    pub focus: FocusPane,
    pub sessions: Vec<SessionRecord>,
    pub active_session_idx: usize,
    pub active_session_id: String,
    pub permission_mode: PermissionMode,
    pub manual_override: Option<ModelTarget>,
    pub forced_effort: Option<EffortLevel>,
    pub last_routed_label: String,
    pub last_used_target: Option<String>,
    pub session_cost_usd: f64,
    pub quotas: Vec<ProviderQuotaStatus>,
    /// When limits were last asked for, so they are refreshed neither too rarely nor twice.
    pub quotas_requested_at: Option<Instant>,
    pub discovered_models: Vec<ModelTarget>,
    pub setup_infos: Vec<ProviderSetupInfo>,
    pub setup_wizard: SetupWizardState,
    pub mode_picker: ModePickerState,
    pub config_editor: ConfigEditorState,
    pub git: GitSnapshot,
    pub workspace_files: Vec<String>,
    pub autocomplete: Option<AutocompleteState>,
    pub entries: Vec<ChatEntry>,
    pub live_streams: Vec<LiveWorkerStream>,
    pub live_stream_index: HashMap<String, usize>,
    pub spinner_frame: usize,
    pub busy_started_at: Option<Instant>,
    pub workers: Vec<WorkerUpdate>,
    pub worker_index: HashMap<String, usize>,
    pub pending_plan: Option<PendingPlan>,
    pub permissions: VecDeque<PendingPermission>,
    /// Questions waiting for an answer; the picker shows the front one.
    pub questions: VecDeque<PendingQuestion>,
    /// The run whose turn asked a question mid-turn, so its final reply does not ask again.
    pub mid_turn_asked_run: Option<u64>,
    pub agents: Vec<AgentTask>,
    pub agent_root: Option<PathBuf>,
    pub agent_aborts: HashMap<String, AbortHandle>,
    pub agent_live: HashMap<String, String>,
    pub agent_diffs: HashMap<String, Vec<DiffFile>>,
    /// Agent whose transcript and diff are on screen; `None` is the main chat.
    pub selected_agent: Option<String>,
    pub merging: Option<String>,
    /// Agent awaiting a second discard.
    pub discard_armed: Option<String>,
    /// Last keystroke into the composer; approval keys are ignored right after one.
    pub last_typed: Option<Instant>,
    /// Text to hand to the terminal's own clipboard (OSC 52) on the next frame.
    pub osc52: Option<String>,
    pub allowed_session_tools: HashSet<String>,
    pub queued_prompts: VecDeque<String>,
    pub active_abort: Option<AbortHandle>,
    /// Live control of running turns: btw messages, and stopping one worker or agent.
    pub control: ControlHub,
    /// Workers and agents asked to stop that have not finished yet.
    pub stopping: HashSet<String>,
    /// btw messages for agents whose CLI cannot read them mid-turn; sent when the turn ends.
    pub agent_followups: HashMap<String, Vec<String>>,
    /// The main-chat worker that Enter (btw) and Ctrl+X (stop) aim at while a run is busy.
    pub stream_target: Option<String>,
    pub current_run_id: u64,
    pub busy: bool,
    pub status_message: String,
    pub input: InputBuffer,
    pub prompt_history: Vec<String>,
    pub history_cursor: Option<usize>,
    pub history_draft: String,
    pub chat_scroll: u16,
    pub chat_max_scroll: u16,
    pub diff_scroll: u16,
    pub diff_max_scroll: u16,
    pub diff_hscroll: u16,
    pub diff_wrap: bool,
    pub diff_zoomed: bool,
    /// Cursor index inside the Source Control changed-files list.
    pub diff_file_cursor: usize,
    /// `None` = Source Control file list view; `Some(idx)` = viewing ONLY that file's diff.
    pub diff_selected_file: Option<usize>,
    pub auto_scroll_chat: bool,
    pub mouse_capture: bool,
    pub show_left_pane: bool,
    pub show_right_pane: bool,
    pub confirm_delete_session_id: Option<String>,
    pub left_pct: u16,
    pub right_pct: u16,
    pub dragging_divider: Option<DividerDrag>,
    /// Text being selected with the mouse in the transcript.
    pub chat_selection: Option<ChatSelection>,
    /// Text of a finished selection, read off the screen while drawing, waiting to be copied.
    pub selection_to_copy: Option<String>,
    pub regions: UiRegions,
    pub should_quit: bool,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workspace: PathBuf,
        config: Config,
        sessions: Vec<SessionRecord>,
        active_session: SessionRecord,
        turns: Vec<TurnRecord>,
        session_cost_usd: f64,
        setup_infos: Vec<ProviderSetupInfo>,
        first_run: bool,
    ) -> Self {
        let mut entries = Vec::new();
        let any_missing = setup_infos.iter().any(|i| !i.installed);
        let none_installed = setup_infos.iter().all(|i| !i.installed);
        let setup_wizard = SetupWizardState::from_config(&config, first_run || none_installed);

        if turns.is_empty() {
            // An empty transcript shows the welcome screen; only a first run needs more.
            if first_run && any_missing {
                entries.push(ChatEntry {
                    kind: ChatEntryKind::System,
                    text: crate::setup::format_setup_guide(&setup_infos),
                });
            }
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

        let active_session_id = active_session.id.clone();
        let permission_mode = active_session.permission_mode;
        let active_session_idx = sessions
            .iter()
            .position(|s| s.id == active_session_id)
            .unwrap_or(0);
        let mode_picker = ModePickerState::from_config(&config, permission_mode, &[]);

        let last_used_target = entries.iter().rev().find_map(|e| match &e.kind {
            ChatEntryKind::Assistant {
                provider, model, ..
            } if provider != "multi" && !model.is_empty() => Some(format!("{provider}:{model}")),
            _ => None,
        });

        Self {
            workspace,
            config,
            focus: FocusPane::Center,
            sessions,
            active_session_idx,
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
            quotas_requested_at: None,
            discovered_models: Vec::new(),
            setup_infos,
            setup_wizard,
            mode_picker,
            config_editor: ConfigEditorState::default(),
            git: GitSnapshot::default(),
            workspace_files: Vec::new(),
            autocomplete: None,
            entries,
            live_streams: Vec::new(),
            live_stream_index: HashMap::new(),
            spinner_frame: 0,
            voice: super::voice::VoiceState::Off,
            voice_recorder: None,
            voice_live: None,
            next_voice_session_id: 1,
            voice_setup: super::voice_setup::VoiceSetupState::default(),
            keyboard_release_events: false,
            busy_started_at: None,
            workers: Vec::new(),
            worker_index: HashMap::new(),
            pending_plan: None,
            permissions: VecDeque::new(),
            questions: VecDeque::new(),
            mid_turn_asked_run: None,
            agents: Vec::new(),
            agent_root: None,
            agent_aborts: HashMap::new(),
            agent_live: HashMap::new(),
            agent_diffs: HashMap::new(),
            selected_agent: None,
            merging: None,
            discard_armed: None,
            last_typed: None,
            osc52: None,
            allowed_session_tools: HashSet::new(),
            queued_prompts: VecDeque::new(),
            active_abort: None,
            control: ControlHub::default(),
            stopping: HashSet::new(),
            agent_followups: HashMap::new(),
            stream_target: None,
            current_run_id: 0,
            busy: false,
            status_message: "Ready".to_string(),
            input: InputBuffer::default(),
            prompt_history: Vec::new(),
            history_cursor: None,
            history_draft: String::new(),
            chat_scroll: 0,
            chat_max_scroll: 0,
            diff_scroll: 0,
            diff_max_scroll: 0,
            diff_hscroll: 0,
            diff_wrap: true,
            diff_zoomed: false,
            diff_file_cursor: 0,
            diff_selected_file: None,
            auto_scroll_chat: true,
            mouse_capture: true,
            show_left_pane: true,
            show_right_pane: true,
            confirm_delete_session_id: None,
            left_pct: 22,
            right_pct: 30,
            dragging_divider: None,
            chat_selection: None,
            selection_to_copy: None,
            regions: UiRegions::default(),
            should_quit: false,
        }
    }

    pub fn push_prompt_history(&mut self, prompt: &str) {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.prompt_history.last().map(String::as_str) != Some(trimmed) {
            self.prompt_history.push(trimmed.to_string());
            if self.prompt_history.len() > 100 {
                self.prompt_history.remove(0);
            }
        }
        self.history_cursor = None;
        self.history_draft.clear();
    }

    pub fn history_prev(&mut self) -> bool {
        if self.prompt_history.is_empty() {
            return false;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.history_draft = self.input.text().to_string();
                self.prompt_history.len() - 1
            }
            Some(0) => return true,
            Some(i) => i - 1,
        };
        self.history_cursor = Some(next_idx);
        let text = self.prompt_history[next_idx].clone();
        self.input.clear();
        self.input.insert(&text);
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(idx) = self.history_cursor else {
            return false;
        };
        if idx + 1 >= self.prompt_history.len() {
            self.history_cursor = None;
            let draft = std::mem::take(&mut self.history_draft);
            self.input.clear();
            self.input.insert(&draft);
        } else {
            let next_idx = idx + 1;
            self.history_cursor = Some(next_idx);
            let text = self.prompt_history[next_idx].clone();
            self.input.clear();
            self.input.insert(&text);
        }
        true
    }

    pub fn agent(&self, id: &str) -> Option<&AgentTask> {
        self.agents.iter().find(|a| a.id == id)
    }

    pub fn viewed_agent(&self) -> Option<&AgentTask> {
        self.selected_agent.as_deref().and_then(|id| self.agent(id))
    }

    pub fn agents_running(&self) -> bool {
        self.agents.iter().any(|a| a.state == AgentState::Running)
    }

    /// The files the diff panel shows: the viewed agent's, or the workspace's.
    pub fn diff_files(&self) -> &[DiffFile] {
        match self.selected_agent.as_deref() {
            Some(id) => self.agent_diffs.get(id).map_or(&[], Vec::as_slice),
            None => &self.git.files,
        }
    }

    /// Switches between the main chat (`None`) and an agent.
    pub fn view(&mut self, agent: Option<String>) {
        self.selected_agent = agent;
        self.discard_armed = None;
        self.diff_selected_file = None;
        self.diff_file_cursor = 0;
        self.diff_scroll = 0;
        self.diff_hscroll = 0;
        self.chat_scroll = 0;
        self.auto_scroll_chat = true;
    }

    /// Moves the view one step through main chat and agents, wrapping around.
    pub fn cycle_view(&mut self, step: isize) {
        let count = self.agents.len() as isize + 1;
        let at = self
            .selected_agent
            .as_deref()
            .and_then(|id| self.agents.iter().position(|a| a.id == id))
            .map_or(0, |i| i as isize + 1);
        let next = (at + step).rem_euclid(count) as usize;
        let id = next.checked_sub(1).map(|i| self.agents[i].id.clone());
        self.view(id);
    }

    /// Denies every permission request still waiting for `owner`, and leaves unanswered every
    /// mid-turn question from it. Post-turn choices belong to no run, so `None` drops them too.
    pub fn deny_permissions(&mut self, owner: Option<&str>) {
        let (denied, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.permissions)
            .into_iter()
            .partition(|p| p.owner.as_deref() == owner);
        self.permissions = kept;
        for p in denied {
            let _ = p.request.reply.send(PermissionDecision::Deny);
        }

        let (dropped, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.questions)
            .into_iter()
            .partition(|q| match &q.source {
                QuestionSource::MidTurn { owner: o, .. } => o.as_deref() == owner,
                QuestionSource::PostTurn { .. } => owner.is_none(),
            });
        self.questions = kept;
        for q in dropped {
            if let QuestionSource::MidTurn { reply, .. } = q.source {
                let _ = reply.send(None);
            }
        }
    }

    pub fn select_next_diff_file(&mut self) {
        if self.diff_files().is_empty() {
            self.diff_selected_file = None;
            self.diff_file_cursor = 0;
            return;
        }
        let len = self.diff_files().len();
        let next = match self.diff_selected_file {
            Some(i) => (i + 1) % len,
            None => self.diff_file_cursor.min(len - 1),
        };
        self.diff_file_cursor = next;
        self.diff_selected_file = Some(next);
        self.diff_scroll = 0;
        self.diff_hscroll = 0;
    }

    pub fn select_prev_diff_file(&mut self) {
        if self.diff_files().is_empty() {
            self.diff_selected_file = None;
            self.diff_file_cursor = 0;
            return;
        }
        let len = self.diff_files().len();
        let prev = match self.diff_selected_file {
            Some(0) => len - 1,
            Some(i) => i - 1,
            None => self.diff_file_cursor.min(len - 1),
        };
        self.diff_file_cursor = prev;
        self.diff_selected_file = Some(prev);
        self.diff_scroll = 0;
        self.diff_hscroll = 0;
    }

    /// Recomputes live `/` slash-command or `@file` autocomplete suggestions at the cursor.
    pub fn refresh_autocomplete(&mut self) {
        let text = self.input.text();
        let cursor = self.input.cursor().min(text.len());
        let before = &text[..cursor];

        // 1. Slash command completion when typing a command at the start of the prompt
        if before.starts_with('/') && !before.contains(char::is_whitespace) {
            let query = before.to_ascii_lowercase();
            let items: Vec<AutocompleteItem> = SLASH_COMMANDS
                .iter()
                .filter(|(cmd, _)| cmd.starts_with(&query) || cmd.contains(&query[1..]))
                .take(8)
                .map(|(cmd, desc)| AutocompleteItem {
                    label: (*cmd).to_string(),
                    description: (*desc).to_string(),
                    insert: format!("{cmd} "),
                })
                .collect();
            if items.is_empty() {
                self.autocomplete = None;
            } else {
                let prev_sel = self
                    .autocomplete
                    .as_ref()
                    .filter(|a| a.kind == AutocompleteKind::SlashCommand)
                    .map_or(0, |a| a.selected_idx);
                self.autocomplete = Some(AutocompleteState {
                    kind: AutocompleteKind::SlashCommand,
                    token_start: 0,
                    token_end: cursor,
                    selected_idx: prev_sel.min(items.len() - 1),
                    items,
                });
            }
            return;
        }

        // 2. `@file` fuzzy completion on the current whitespace-delimited token
        let token_start = before.rfind(char::is_whitespace).map_or(0, |i| i + 1);
        let token = &before[token_start..];
        if let Some(raw_q) = token.strip_prefix('@') {
            let q = raw_q.to_ascii_lowercase();
            let mut scored: Vec<(usize, &String)> = self
                .workspace_files
                .iter()
                .filter_map(|path| fuzzy_file_score(path, &q).map(|s| (s, path)))
                .collect();
            scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.len().cmp(&b.1.len())));
            let items: Vec<AutocompleteItem> = scored
                .into_iter()
                .take(8)
                .map(|(_, path)| AutocompleteItem {
                    label: format!("@{path}"),
                    description: String::new(),
                    insert: format!("@{path} "),
                })
                .collect();
            if items.is_empty() {
                self.autocomplete = None;
            } else {
                let prev_sel = self
                    .autocomplete
                    .as_ref()
                    .filter(|a| a.kind == AutocompleteKind::FileMention)
                    .map_or(0, |a| a.selected_idx);
                self.autocomplete = Some(AutocompleteState {
                    kind: AutocompleteKind::FileMention,
                    token_start,
                    token_end: cursor,
                    selected_idx: prev_sel.min(items.len() - 1),
                    items,
                });
            }
            return;
        }

        self.autocomplete = None;
    }

    /// Applies the currently selected autocomplete suggestion into `self.input`.
    pub fn accept_autocomplete(&mut self) -> bool {
        let Some(ac) = self.autocomplete.take() else {
            return false;
        };
        let Some(item) = ac.items.get(ac.selected_idx) else {
            return false;
        };
        self.input
            .replace_range(ac.token_start, ac.token_end, &item.insert);
        true
    }

    /// Main-chat workers whose turn is running now and can take a btw or be stopped.
    pub fn live_workers(&self) -> Vec<&WorkerUpdate> {
        self.workers
            .iter()
            .filter(|w| w.state == WorkerState::Running && self.control.is_live(&w.worker_id))
            .collect()
    }

    /// The worker Enter and Ctrl+X aim at, if it is still running.
    pub fn target_worker(&self) -> Option<&WorkerUpdate> {
        let id = self.stream_target.as_deref()?;
        self.live_workers().into_iter().find(|w| w.worker_id == id)
    }

    /// Steps the btw/stop target through the running workers, then back to none.
    pub fn cycle_stream_target(&mut self) {
        let live: Vec<String> = self
            .live_workers()
            .iter()
            .map(|w| w.worker_id.clone())
            .collect();
        let at = self
            .stream_target
            .as_deref()
            .and_then(|id| live.iter().position(|w| w == id));
        self.stream_target = match at {
            None => live.first().cloned(),
            Some(i) => live.get(i + 1).cloned(),
        };
    }

    pub fn upsert_worker(&mut self, update: WorkerUpdate) {
        if update.state != WorkerState::Running {
            self.stopping.remove(&update.worker_id);
            if self.stream_target.as_deref() == Some(update.worker_id.as_str()) {
                self.stream_target = None;
            }
        }
        if let Some(&idx) = self.worker_index.get(&update.worker_id) {
            self.workers[idx] = update.clone();
        } else {
            let idx = self.workers.len();
            self.worker_index.insert(update.worker_id.clone(), idx);
            self.workers.push(update.clone());
        }

        if let Some(&sidx) = self.live_stream_index.get(&update.worker_id) {
            let s = &mut self.live_streams[sidx];
            s.state = update.state;
            s.detail = update.detail;
        } else {
            let sidx = self.live_streams.len();
            self.live_stream_index
                .insert(update.worker_id.clone(), sidx);
            self.live_streams.push(LiveWorkerStream {
                worker_id: update.worker_id,
                title: update.title,
                provider: update.provider,
                model: update.model,
                text: String::new(),
                thinking_chars: 0,
                state: update.state,
                detail: update.detail,
            });
        }
    }

    pub fn append_stream_delta(&mut self, worker_id: &str, delta: &str) {
        if let Some(&idx) = self.live_stream_index.get(worker_id) {
            let s = &mut self.live_streams[idx];
            s.thinking_chars = 0;
            s.text.push_str(delta);
        } else {
            let idx = self.live_streams.len();
            self.live_stream_index.insert(worker_id.to_string(), idx);
            self.live_streams.push(LiveWorkerStream {
                worker_id: worker_id.to_string(),
                title: worker_id.to_string(),
                provider: "worker".to_string(),
                model: String::new(),
                text: delta.to_string(),
                thinking_chars: 0,
                state: WorkerState::Running,
                detail: None,
            });
        }
    }

    pub fn append_thinking_delta(&mut self, worker_id: &str, chars: usize) {
        if let Some(&idx) = self.live_stream_index.get(worker_id) {
            self.live_streams[idx].thinking_chars += chars;
        }
    }

    pub fn clear_workers(&mut self) {
        for w in &self.workers {
            self.stopping.remove(&w.worker_id);
        }
        self.stream_target = None;
        self.workers.clear();
        self.worker_index.clear();
        self.live_streams.clear();
        self.live_stream_index.clear();
    }

    pub fn load_session_turns(
        &mut self,
        session: SessionRecord,
        turns: Vec<TurnRecord>,
        cost: f64,
    ) {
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
        self.busy_started_at = None;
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
        self.view(None);
    }

    pub fn available_alternatives(&self) -> Vec<ModelTarget> {
        let mut list = Vec::new();
        let Ok(config) = self.config.scoped(&self.discovered_models) else {
            return list;
        };
        let mut push_unique = |t: ModelTarget| {
            if !list
                .iter()
                .any(|x: &ModelTarget| x.provider == t.provider && x.model == t.model)
            {
                list.push(t);
            }
        };
        for level in [
            EffortLevel::Low,
            EffortLevel::Medium,
            EffortLevel::High,
            EffortLevel::Deep,
        ] {
            for t in config.tiers.targets_for(level) {
                let eligible = self.quotas.is_empty()
                    || self
                        .quotas
                        .iter()
                        .any(|q| q.provider == t.provider && q.eligible);
                if eligible {
                    push_unique(t.clone());
                }
            }
        }
        list
    }
}

pub fn is_expensive_model(model: &str, effort: EffortLevel) -> bool {
    if matches!(effort, EffortLevel::High | EffortLevel::Deep) {
        return true;
    }
    let m = model.to_ascii_lowercase();
    m.contains("opus")
        || m.contains("neon")
        || m.contains("xhigh")
        || m.contains("gpt-5")
        || m.contains("gpt-6")
}

fn fuzzy_file_score(path: &str, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    if basename.starts_with(query) {
        return Some(1);
    }
    if basename.contains(query) {
        return Some(2);
    }
    if lower.contains(query) {
        return Some(3);
    }
    let mut qi = query.chars().peekable();
    for c in lower.chars() {
        if qi.peek() == Some(&c) {
            qi.next();
        }
    }
    if qi.peek().is_none() {
        Some(4)
    } else {
        None
    }
}

pub fn build_usage_guide(config: &Config, setup_infos: &[ProviderSetupInfo]) -> String {
    let installed: Vec<&str> = setup_infos
        .iter()
        .filter(|i| i.installed)
        .map(|i| i.name)
        .collect();
    let missing: Vec<&str> = setup_infos
        .iter()
        .filter(|i| !i.installed)
        .map(|i| i.name)
        .collect();

    let status_line = if missing.is_empty() {
        format!("CLIs ready: {}", installed.join(", "))
    } else if installed.is_empty() {
        "No provider CLIs detected — run /setup for install instructions.".to_string()
    } else {
        format!(
            "CLIs ready: {} | Missing: {} (run /setup to install)",
            installed.join(", "),
            missing.join(", ")
        )
    };

    let fallbacks = config
        .router
        .fallbacks
        .iter()
        .map(|f| f.display_id())
        .collect::<Vec<_>>()
        .join(" -> ");

    let mode_line = match config.routing_mode {
        RoutingMode::Multi => format!(
            "Mode: MULTI (Specialist + Quota-Balanced)  |  Router: {}  (fallbacks: {fallbacks})",
            config.router.primary.display_id()
        ),
        RoutingMode::Council => {
            "Mode: COUNCIL (Parallel Multi-Provider Compare & Synthesize)".to_string()
        }
        RoutingMode::Pipeline => {
            "Mode: PIPELINE (Build with Specialist -> Cross-Provider Review)".to_string()
        }
        RoutingMode::Single => format!(
            "Mode: SINGLE-CLI WRAPPER  |  Target: {}",
            config.single_target.display_id()
        ),
    };

    format!(
        "kern: {status_line}\n\
         {mode_line}\n\n\
         Parallel agents (each in its own git worktree)\n\
           Ctrl+P            run the typed task on a new agent\n\
           /task [cli] …     same, on a chosen provider\n\
           Alt+↑ ↓           switch main chat / agents\n\
           Ctrl+G, /merge    merge the agent into your files\n\
           /discard          delete the viewed agent\n\n\
         While work runs\n\
           /btw [who] …      tell a running agent something mid-turn\n\
           Ctrl+T            pick a worker; Enter then sends it a btw\n\
           Ctrl+X, /stop who stop one worker or agent, not the rest\n\n\
         Modes\n\
           /multi /council /pipeline /single [cli:model]\n\
           F2 picker · F4 tier · Shift+Tab permissions\n\n\
         Keys\n\
           Enter             send, queues while busy\n\
           Shift+Enter       newline (also Ctrl+J)\n\
           Esc               stop everything\n\
           drag · Ctrl+Y     select and copy text · copy last reply\n\
           F3                hand the mouse to the terminal\n\
           F5 F6 · F7        side panels · zoom diff\n\
           F8 · Tab          settings · move focus\n\
           @ and /           complete files and commands\n\
           /help <question>  ask how to do something in kern"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::inspect_providers;
    use crate::storage::Storage;

    #[test]
    fn autocomplete_matches_slash_commands_and_workspace_files() {
        let db = Storage::open_in_memory().unwrap();
        let cfg = Config::default();
        let session = db
            .create_session("Auto", "/tmp", PermissionMode::Code)
            .unwrap();
        let infos = inspect_providers(&cfg);
        let mut app = AppState::new(
            PathBuf::from("/tmp"),
            cfg,
            vec![session.clone()],
            session,
            vec![],
            0.0,
            infos,
            false,
        );
        app.workspace_files = vec![
            "src/main.rs".to_string(),
            "src/tui/ui.rs".to_string(),
            "Cargo.toml".to_string(),
        ];

        app.input.insert("/comp");
        app.refresh_autocomplete();
        let ac = app.autocomplete.as_ref().unwrap();
        assert_eq!(ac.kind, AutocompleteKind::SlashCommand);
        assert_eq!(ac.items[0].label, "/compact");
        assert!(app.accept_autocomplete());
        assert_eq!(app.input.text(), "/compact ");

        app.input.clear();
        app.input.insert("inspect @ui");
        app.refresh_autocomplete();
        let ac = app.autocomplete.as_ref().unwrap();
        assert_eq!(ac.kind, AutocompleteKind::FileMention);
        assert_eq!(ac.items[0].label, "@src/tui/ui.rs");
        assert!(app.accept_autocomplete());
        assert_eq!(app.input.text(), "inspect @src/tui/ui.rs ");
    }
}
