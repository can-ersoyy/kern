use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Widget, Wrap,
};
use ratatui::Frame;

use crate::agents::{AgentEntry, AgentState, AgentTask};
use crate::app::state::{
    option_window, AppState, AutocompleteKind, ChatEntryKind, ChatSelection, DividerDrag,
    FocusPane, QuestionSource, SidebarRow, TopChip,
};
use crate::config::{PermissionMode, RoutingMode};
use crate::git::{DiffLineKind, FileStatus};
use crate::orchestrator::executor::WorkerState;
use crate::orchestrator::router::RouteDecision;
use crate::setup::format_setup_guide;
use crate::tui::markdown;
use crate::tui::theme::*;

pub fn render(frame: &mut Frame, app: &mut AppState) {
    frame.render_widget(
        Block::default().style(Style::default().bg(BG).fg(TEXT)),
        frame.area(),
    );
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // top status bar
            Constraint::Min(8),    // 3-pane body
            Constraint::Length(1), // footer hint bar
        ])
        .split(frame.area());

    app.regions.top_bar = root[0];
    render_top_bar(frame, root[0], app);

    app.regions.body_area = root[1];
    app.regions.left_pane = Rect::default();
    app.regions.center_pane = Rect::default();
    app.regions.right_pane = Rect::default();
    app.regions.sessions_pane = Rect::default();
    app.regions.quotas_pane = Rect::default();
    app.regions.workers_pane = Rect::default();
    app.regions.diff_pane = Rect::default();
    app.regions.diff_files_pane = Rect::default();
    app.regions.diff_back_bar = Rect::default();
    app.regions.diff_content_pane = Rect::default();
    app.regions.diff_zoom_modal = Rect::default();
    app.regions.config_editor_modal = Rect::default();

    let (left_w, center_w, right_w) = compute_body_widths(
        root[1].width,
        app.show_left_pane,
        app.show_right_pane,
        app.left_pct,
        app.right_pct,
    );

    let mut constraints = Vec::with_capacity(3);
    if left_w > 0 {
        constraints.push(Constraint::Length(left_w));
    }
    constraints.push(Constraint::Length(center_w));
    if right_w > 0 {
        constraints.push(Constraint::Length(right_w));
    }

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(root[1]);

    let mut idx = 0usize;
    if left_w > 0 {
        app.regions.left_pane = body[idx];
        render_left_pane(frame, body[idx], app);
        idx += 1;
    }
    app.regions.center_pane = body[idx];
    render_center_pane(frame, body[idx], app);
    idx += 1;
    if right_w > 0 {
        app.regions.right_pane = body[idx];
        render_right_pane(frame, body[idx], app);
    }

    render_footer(frame, root[2], app);

    if !app.questions.is_empty() {
        render_question_modal(frame, frame.area(), app);
    } else if !app.permissions.is_empty() {
        render_permission_modal(frame, frame.area(), app);
    } else if app.voice_setup.open {
        render_voice_setup_modal(frame, frame.area(), app);
    } else if app.setup_wizard.open {
        render_setup_wizard_modal(frame, frame.area(), app);
    } else if app.config_editor.open {
        render_config_editor_modal(frame, frame.area(), app);
    } else if app.mode_picker.open {
        render_mode_picker_modal(frame, frame.area(), app);
    } else if app.pending_plan.is_some() {
        render_consent_modal(frame, frame.area(), app);
    } else if app.diff_zoomed {
        render_diff_zoom_modal(frame, frame.area(), app);
    }
}

/// Computes exact `(left, center, right)` column widths that always sum to `total_w`
/// and guarantee readable pane minimums across narrow and wide terminals.
pub fn compute_body_widths(
    total_w: u16,
    show_left: bool,
    show_right: bool,
    left_pct: u16,
    right_pct: u16,
) -> (u16, u16, u16) {
    const MIN_LEFT: u16 = 20;
    const MIN_CENTER: u16 = 36;
    const MIN_RIGHT: u16 = 26;

    let want_left = show_left && total_w >= MIN_CENTER + MIN_LEFT;
    let want_right = show_right && total_w >= MIN_CENTER + MIN_RIGHT;

    // If both are wanted but terminal is too narrow for all three, prioritize Center + Right.
    let (use_left, use_right) = if want_left && want_right {
        if total_w >= MIN_LEFT + MIN_CENTER + MIN_RIGHT {
            (true, true)
        } else {
            (false, true)
        }
    } else {
        (want_left, want_right)
    };

    match (use_left, use_right) {
        (true, true) => {
            let lp = left_pct.clamp(12, 38);
            let rp = right_pct.clamp(16, 48);
            let max_left = total_w
                .saturating_sub(MIN_CENTER + MIN_RIGHT)
                .min((total_w as u32 * 40 / 100) as u16)
                .max(MIN_LEFT);
            let left_w = ((total_w as u32 * lp as u32) / 100) as u16;
            let left_w = left_w.clamp(MIN_LEFT, max_left);

            let max_right = total_w
                .saturating_sub(MIN_CENTER + left_w)
                .min((total_w as u32 * 50 / 100) as u16)
                .max(MIN_RIGHT);
            let right_w = ((total_w as u32 * rp as u32) / 100) as u16;
            let right_w = right_w.clamp(MIN_RIGHT, max_right);

            let center_w = total_w.saturating_sub(left_w + right_w);
            (left_w, center_w, right_w)
        }
        (true, false) => {
            let lp = left_pct.clamp(14, 42);
            let max_left = total_w.saturating_sub(MIN_CENTER).max(MIN_LEFT);
            let left_w = (((total_w as u32 * lp as u32) / 100) as u16).clamp(MIN_LEFT, max_left);
            (left_w, total_w.saturating_sub(left_w), 0)
        }
        (false, true) => {
            let rp = right_pct.clamp(18, 55);
            let max_right = total_w.saturating_sub(MIN_CENTER).max(MIN_RIGHT);
            let right_w = (((total_w as u32 * rp as u32) / 100) as u16).clamp(MIN_RIGHT, max_right);
            (0, total_w.saturating_sub(right_w), right_w)
        }
        (false, false) => (0, total_w, 0),
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn render_top_bar(frame: &mut Frame, area: Rect, app: &mut AppState) {
    app.regions.top_chips.clear();
    let wide = area.width >= 118;
    let workspace = app
        .workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");

    let mut spans: Vec<Span> = vec![
        Span::styled(" ◆ kern ", bold(ACCENT)),
        // The folder kern works in, written as a path so it doesn't read as the app's name.
        Span::styled("./", fg(FAINT)),
        Span::styled(
            truncate_str(workspace, if wide { 22 } else { 12 }),
            bold(TEXT),
        ),
    ];
    if wide && !app.git.branch.is_empty() {
        spans.push(Span::styled(
            format!("  ⎇ {}", truncate_str(&app.git.branch, 20)),
            fg(DIM),
        ));
    }
    spans.push(Span::raw("   "));

    let mut x = area.x + spans.iter().map(Span::width).sum::<usize>() as u16;
    let mut push = |spans: &mut Vec<Span>, span: Span<'static>, chip: Option<TopChip>| {
        let width = span.width() as u16;
        if let Some(chip) = chip {
            app.regions
                .top_chips
                .push((Rect::new(x, area.y, width, 1), chip));
        }
        x += width;
        spans.push(span);
    };

    for (mode, label) in [
        (RoutingMode::Multi, "Multi"),
        (RoutingMode::Council, "Council"),
        (RoutingMode::Pipeline, "Pipeline"),
        (RoutingMode::Single, "Single"),
    ] {
        let active = app.config.routing_mode == mode;
        // Narrow terminals only show the active mode.
        if active {
            let style = bold(TEXT).bg(SELECT);
            push(&mut spans, chip(label, style), Some(TopChip::Mode(mode)));
        } else if area.width >= 92 {
            push(
                &mut spans,
                chip(label, fg(FAINT)),
                Some(TopChip::Mode(mode)),
            );
        }
    }
    push(&mut spans, Span::styled(" │ ", fg(BORDER)), None);
    let tier = app.config.tier.as_deref().unwrap_or("any");
    push(
        &mut spans,
        Span::styled(format!("tier {tier}"), fg(DIM)),
        Some(TopChip::Tier),
    );
    push(&mut spans, Span::styled(" │ ", fg(BORDER)), None);
    let (perm, color) = match app.permission_mode {
        PermissionMode::Ask => ("plan", ACCENT),
        PermissionMode::Code => ("code", AMBER),
        PermissionMode::Yolo => ("yolo", RED),
    };
    push(
        &mut spans,
        Span::styled(perm, bold(color)),
        Some(TopChip::Permission),
    );

    let mut right: Vec<Span> = Vec::new();
    if !app.mouse_capture {
        right.push(chip("select (F3)", solid(AMBER)));
        right.push(Span::raw(" "));
    }
    let running = app
        .agents
        .iter()
        .filter(|a| a.state == AgentState::Running)
        .count();
    let spin = SPINNER[app.spinner_frame % SPINNER.len()];
    if running > 0 {
        right.push(Span::styled(
            format!(
                "{spin} {running} agent{} ",
                if running == 1 { "" } else { "s" }
            ),
            fg(AMBER),
        ));
    }
    if app.busy {
        right.push(Span::styled(format!("{spin} working "), fg(AMBER)));
    }
    right.push(Span::styled(
        format!("${:.4} ", app.session_cost_usd),
        fg(FAINT),
    ));

    let used: usize = spans.iter().chain(&right).map(Span::width).sum();
    let pad = (area.width as usize).saturating_sub(used);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(PANEL).fg(TEXT)),
        area,
    );
}

fn agent_color(state: AgentState) -> Color {
    match state {
        AgentState::Running => AMBER,
        AgentState::Ready => GREEN,
        AgentState::Failed => RED,
        AgentState::Stopped => FAINT,
        AgentState::Merged => ACCENT,
    }
}

/// `left` and `right` pushed to the two ends of a `width`-column row with a shared style.
fn row(
    width: usize,
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    style: Style,
) -> Line<'static> {
    let used: usize = left.iter().chain(&right).map(Span::width).sum();
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
    spans.extend(right);
    Line::from(spans).style(style)
}

fn heading(text: &str) -> Line<'static> {
    Line::from(Span::styled(format!(" {text}"), bold(FAINT)))
}

fn render_left_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Left;
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(fg(if focused { ACCENT } else { BORDER }))
        .style(Style::default().bg(PANEL).fg(TEXT));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = inner.width as usize;

    let usage = usage_lines(app, width);
    let usage_h = (usage.len() as u16).min(inner.height / 2);
    let top = Rect::new(inner.x, inner.y, inner.width, inner.height - usage_h);
    let bottom = Rect::new(inner.x, top.bottom(), inner.width, usage_h);
    app.regions.sessions_pane = top;
    app.regions.quotas_pane = bottom;

    let spin = SPINNER[app.spinner_frame % SPINNER.len()];
    let mut lines: Vec<Line> = vec![heading("AGENTS")];
    let mut targets: Vec<(usize, SidebarRow)> = Vec::new();

    let main_selected = app.selected_agent.is_none();
    let main_mark = if app.busy { spin } else { "◇" };
    targets.push((lines.len(), SidebarRow::Main));
    lines.push(row(
        width,
        vec![
            Span::styled(
                format!(" {main_mark} "),
                fg(if app.busy { AMBER } else { DIM }),
            ),
            Span::styled("Main chat", fg(if main_selected { TEXT } else { DIM })),
        ],
        Vec::new(),
        Style::default().bg(if main_selected { SELECT } else { PANEL }),
    ));

    // Keep the viewed agent on screen when there are more than fit.
    let fit = ((top.height as usize) / 4).max(2);
    let at = app
        .selected_agent
        .as_deref()
        .and_then(|id| app.agents.iter().position(|a| a.id == id))
        .unwrap_or(app.agents.len().saturating_sub(1));
    let first = (at + 1).saturating_sub(fit);
    for a in app.agents.iter().skip(first).take(fit) {
        let selected = app.selected_agent.as_deref() == Some(a.id.as_str());
        let style = Style::default().bg(if selected { SELECT } else { PANEL });
        let mark = if a.state == AgentState::Running {
            spin
        } else {
            "●"
        };
        targets.push((lines.len(), SidebarRow::Agent(a.id.clone())));
        lines.push(row(
            width,
            vec![
                Span::styled(format!(" {mark} "), fg(agent_color(a.state))),
                Span::styled(
                    truncate_str(&a.title, width.saturating_sub(4)),
                    fg(if selected { TEXT } else { DIM }),
                ),
            ],
            Vec::new(),
            style,
        ));
        targets.push((lines.len(), SidebarRow::Agent(a.id.clone())));
        lines.push(row(
            width,
            vec![Span::styled(
                truncate_str(&format!("   {} · {}", a.provider, a.state.label()), width),
                fg(FAINT),
            )],
            Vec::new(),
            style,
        ));
    }
    if app.agents.is_empty() {
        lines.push(Line::from(Span::styled("   Ctrl+P adds one", fg(FAINT))));
    }

    lines.push(Line::default());
    lines.push(heading(if app.confirm_delete_session_id.is_some() {
        "SESSIONS · d again deletes"
    } else {
        "SESSIONS"
    }));
    let visible = (top.height as usize).saturating_sub(lines.len()).max(1);
    let cursor = app
        .active_session_idx
        .min(app.sessions.len().saturating_sub(1));
    let start = (cursor + 1).saturating_sub(visible);
    for (i, s) in app.sessions.iter().enumerate().skip(start).take(visible) {
        let active = s.id == app.active_session_id;
        let confirming = app.confirm_delete_session_id.as_deref() == Some(s.id.as_str());
        let style = if confirming {
            solid(RED)
        } else if focused && i == cursor {
            Style::default().bg(SELECT).fg(TEXT)
        } else {
            fg(if active { TEXT } else { DIM })
        };
        targets.push((lines.len(), SidebarRow::Session(i)));
        lines.push(row(
            width,
            vec![
                Span::styled(if active { " ▸ " } else { "   " }, fg(ACCENT)),
                Span::raw(truncate_str(&s.title, width.saturating_sub(4))),
            ],
            Vec::new(),
            style,
        ));
    }

    app.regions.sidebar_rows = targets
        .into_iter()
        .filter(|(i, _)| *i < top.height as usize)
        .map(|(i, target)| (top.y + i as u16, target))
        .collect();
    frame.render_widget(Paragraph::new(lines), top);
    frame.render_widget(Paragraph::new(usage), bottom);
}

fn usage_lines(app: &AppState, width: usize) -> Vec<Line<'static>> {
    let scoped = app.config.scoped(&app.discovered_models).ok();
    let mut lines = vec![heading("USAGE")];
    if app.quotas.is_empty() {
        lines.push(Line::from(Span::styled("   checking limits…", fg(FAINT))));
        return lines;
    }
    // Alphabetical, so the CLIs keep their places.
    let mut quotas: Vec<_> = app.quotas.iter().collect();
    quotas.sort_by(|a, b| a.provider.cmp(&b.provider));
    for q in quotas {
        let outside_tier = app.config.tier.is_some()
            && scoped
                .as_ref()
                .is_some_and(|c| !c.tiers.medium.iter().any(|t| t.provider == q.provider));
        let left = q.effective_remaining.map(|f| f.clamp(0.0, 1.0));
        let (note, color) = if !q.installed {
            ("missing".to_string(), RED)
        } else if outside_tier {
            ("not in tier".to_string(), FAINT)
        } else if let Some(cd) = q.cooldown.as_ref() {
            (
                format!("cooling down {}", short_until(cd.cooldown_until)),
                AMBER,
            )
        } else if !q.eligible {
            ("unavailable".to_string(), AMBER)
        } else if let Some(left) = left {
            ("ready".to_string(), fraction_color(left))
        } else {
            ("ready".to_string(), GREEN)
        };
        lines.push(row(
            width,
            vec![
                Span::styled(" ● ", fg(color)),
                Span::styled(q.provider.clone(), fg(TEXT)),
            ],
            vec![Span::styled(format!(" {note} "), fg(FAINT))],
            Style::default(),
        ));
        if outside_tier || !q.installed {
            continue;
        }
        // Two bars: the 5-hour window and the weekly one run out separately.
        let rows = [("5h", &q.five_hour), ("week", &q.weekly)];
        let right: Vec<String> = rows
            .iter()
            .map(|(_, w)| match w.left {
                Some(f) => format!("{:>4.0}%", f * 100.0),
                // No limit known: what kern itself spent in the window.
                None => format!(" {} tok", short_count(w.used_tokens)),
            })
            .collect();
        let right_w = right.iter().map(|r| r.chars().count()).max().unwrap_or(5);
        let resets: Vec<String> = rows
            .iter()
            .map(|(_, w)| {
                w.resets
                    .map(|t| format!(" ↻{}", short_until(t)))
                    .unwrap_or_default()
            })
            .collect();
        let reset_w = resets.iter().map(|r| r.chars().count()).max().unwrap_or(0);
        let fixed = 3 + 5 + right_w;
        let (bar, show_reset) = match width.checked_sub(fixed + reset_w) {
            Some(bar) if bar >= 4 => (bar, true),
            _ => (width.saturating_sub(fixed).max(1), false),
        };
        for (((label, w), r), reset) in rows.iter().zip(&right).zip(&resets) {
            let mut spans = vec![
                Span::raw("   "),
                Span::styled(format!("{label:<4} "), fg(DIM)),
            ];
            match w.left {
                Some(frac) => {
                    let c = fraction_color(frac);
                    let filled = (frac * bar as f64).round() as usize;
                    spans.push(Span::styled("━".repeat(filled), fg(c)));
                    spans.push(Span::styled("─".repeat(bar - filled), fg(BORDER)));
                    spans.push(Span::styled(format!("{r:>right_w$}"), fg(c)));
                }
                None => {
                    spans.push(Span::styled("┄".repeat(bar), fg(BORDER)));
                    spans.push(Span::styled(format!("{r:>right_w$}"), fg(FAINT)));
                }
            }
            if show_reset {
                spans.push(Span::styled(reset.clone(), fg(FAINT)));
            }
            lines.push(Line::from(spans));
        }
    }
    lines
}

fn fraction_color(left: f64) -> Color {
    if left > 0.4 {
        GREEN
    } else if left > 0.15 {
        AMBER
    } else {
        RED
    }
}

/// Time until `t`, shortly: 45m, 3h, 2d.
fn short_until(t: chrono::DateTime<chrono::Utc>) -> String {
    let mins = (t - chrono::Utc::now()).num_minutes().max(0);
    match mins {
        m if m < 60 => format!("{m}m"),
        m if m < 48 * 60 => format!("{}h", m / 60),
        m => format!("{}d", m / (24 * 60)),
    }
}

fn short_count(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{}k", n / 1000),
        n => n.to_string(),
    }
}

fn user_lines(lines: &mut Vec<Line<'static>>, text: &str) {
    for l in text.lines() {
        lines.push(Line::from(vec![
            Span::styled("▌ ", fg(ACCENT)),
            Span::styled(l.to_string(), bold(TEXT)),
        ]));
    }
    lines.push(Line::default());
}

fn reply_header(color: Color, mark: &str, title: String, meta: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{mark} "), fg(color)),
        Span::styled(title, bold(TEXT)),
        Span::styled(format!("  {meta}"), fg(FAINT)),
    ])
}

fn tool_line(name: &str, summary: &str, width: usize) -> Line<'static> {
    let summary = summary.replace('\n', " ");
    let room = width.saturating_sub(name.chars().count() + 5);
    Line::from(vec![
        Span::styled("  › ", fg(FAINT)),
        // Some CLIs only report the tool's name, in the summary.
        Span::styled(
            if name == "tool" {
                String::new()
            } else {
                format!("{name} ")
            },
            fg(DIM),
        ),
        Span::styled(truncate_str(&summary, room), fg(FAINT)),
    ])
}

fn note_lines(lines: &mut Vec<Line<'static>>, text: &str) {
    for l in text.lines() {
        lines.push(Line::from(Span::styled(format!("  {l}"), fg(DIM))));
    }
    lines.push(Line::default());
}

fn error_lines(lines: &mut Vec<Line<'static>>, text: &str) {
    for (i, l) in text.lines().enumerate() {
        let mark = if i == 0 { "✕ " } else { "  " };
        lines.push(Line::from(Span::styled(format!("{mark}{l}"), fg(RED))));
    }
    lines.push(Line::default());
}

/// A blank line between a run of tool calls and what follows it.
fn close_tools(lines: &mut Vec<Line<'static>>, after_tool: bool) {
    if after_tool {
        lines.push(Line::default());
    }
}

fn welcome_lines(app: &AppState) -> Vec<Line<'static>> {
    let hint = |keys: &str, what: &str| {
        Line::from(vec![
            Span::styled(format!("  {keys:<14}"), bold(ACCENT)),
            Span::styled(what.to_string(), fg(DIM)),
        ])
    };
    let missing: Vec<&str> = app
        .setup_infos
        .iter()
        .filter(|i| !i.installed)
        .map(|i| i.name)
        .collect();
    let mut lines = vec![
        Line::default(),
        Line::from(Span::styled("  What should we build?", bold(TEXT))),
        Line::from(Span::styled(
            "  Run agents side by side, each in its own git worktree.",
            fg(FAINT),
        )),
        Line::default(),
        hint("Enter", "send to the main chat"),
        hint("Ctrl+P", "run on a parallel agent"),
        hint("/", "commands"),
        hint("@", "mention a file"),
        hint("Shift+Tab", "plan / code / yolo"),
        hint("/help", "everything else"),
    ];
    if !missing.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("  Not installed: {} (/setup)", missing.join(", ")),
            fg(AMBER),
        )));
    }
    lines
}

fn main_transcript(app: &AppState, width: usize) -> Vec<Line<'static>> {
    if app.entries.is_empty() && app.live_streams.is_empty() && !app.busy {
        return welcome_lines(app);
    }
    let mut lines: Vec<Line> = Vec::new();
    let mut after_tool = false;
    for entry in &app.entries {
        let is_tool = matches!(entry.kind, ChatEntryKind::Tool { .. });
        if !is_tool {
            close_tools(&mut lines, after_tool);
        }
        after_tool = is_tool;
        match &entry.kind {
            ChatEntryKind::User => user_lines(&mut lines, &entry.text),
            ChatEntryKind::Assistant {
                provider,
                model,
                usage,
            } => {
                let meta = usage
                    .as_ref()
                    .filter(|u| u.total_tokens() > 0 || u.cost_usd > 0.0)
                    .map(|u| format!("{} tok · ${:.4}", u.total_tokens(), u.cost_usd))
                    .unwrap_or_default();
                lines.push(reply_header(
                    GREEN,
                    "●",
                    format!("{provider}:{model}"),
                    meta,
                ));
                lines.extend(markdown::render(&entry.text));
                lines.push(Line::default());
            }
            ChatEntryKind::Tool { name } => lines.push(tool_line(name, &entry.text, width)),
            ChatEntryKind::System => note_lines(&mut lines, &entry.text),
            ChatEntryKind::Error => error_lines(&mut lines, &entry.text),
        }
    }
    close_tools(&mut lines, after_tool);

    let spin = SPINNER[app.spinner_frame % SPINNER.len()];
    let elapsed = app
        .busy_started_at
        .map(|t| format!("{}s", t.elapsed().as_secs()))
        .unwrap_or_default();
    let target = app.target_worker().map(|w| w.worker_id.clone());
    for ws in &app.live_streams {
        let detail = ws.detail.clone().unwrap_or_default();
        let (mark, color, mut status) = match ws.state {
            WorkerState::Running if app.stopping.contains(&ws.worker_id) => {
                (spin, RED, format!("stopping {elapsed}"))
            }
            WorkerState::Queued => ("○", FAINT, "queued".to_string()),
            WorkerState::Running if !ws.text.is_empty() => {
                (spin, AMBER, format!("writing {elapsed}"))
            }
            WorkerState::Running if ws.thinking_chars > 0 => {
                (spin, AMBER, format!("thinking {elapsed}"))
            }
            WorkerState::Running => (spin, AMBER, format!("working {elapsed}")),
            WorkerState::Done => ("●", GREEN, format!("done {detail}")),
            WorkerState::Failed => ("✕", RED, format!("failed {detail}")),
            WorkerState::Stopped => ("■", DIM, "stopped".to_string()),
        };
        if target.as_deref() == Some(ws.worker_id.as_str()) {
            status.push_str(" · ◀ Enter: btw · Ctrl+X: stop");
        }
        lines.push(reply_header(
            color,
            mark,
            format!("{}:{}", ws.provider, ws.model),
            format!("{} · {status}", ws.title),
        ));
        lines.extend(markdown::render(&ws.text));
        lines.push(Line::default());
    }
    if app.live_streams.is_empty() && app.busy {
        lines.push(reply_header(
            AMBER,
            spin,
            "kern".to_string(),
            format!("{} {elapsed}", app.status_message),
        ));
    }
    lines
}

fn agent_transcript(app: &AppState, agent: &AgentTask, width: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    let mut after_tool = false;
    for entry in &agent.entries {
        let is_tool = matches!(entry, AgentEntry::Tool { .. });
        if !is_tool {
            close_tools(&mut lines, after_tool);
        }
        after_tool = is_tool;
        match entry {
            AgentEntry::User(text) => user_lines(&mut lines, text),
            AgentEntry::Reply(text) => {
                lines.push(reply_header(
                    GREEN,
                    "●",
                    agent.provider.clone(),
                    agent.model.clone(),
                ));
                lines.extend(markdown::render(text));
                lines.push(Line::default());
            }
            AgentEntry::Tool { name, summary } => lines.push(tool_line(name, summary, width)),
            AgentEntry::Note(text) => note_lines(&mut lines, text),
            AgentEntry::Error(text) => error_lines(&mut lines, text),
        }
    }
    if agent.state == AgentState::Running {
        close_tools(&mut lines, after_tool);
        let live = app.agent_live.get(&agent.id);
        let stopping = app.stopping.contains(&agent.id);
        lines.push(reply_header(
            if stopping { RED } else { AMBER },
            SPINNER[app.spinner_frame % SPINNER.len()],
            agent.provider.clone(),
            match (stopping, live.is_some()) {
                (true, _) => "stopping",
                (false, true) => "writing",
                (false, false) => "working",
            }
            .to_string(),
        ));
        if let Some(text) = live {
            lines.extend(markdown::render(text));
        }
    }
    lines
}

/// Title, state and the Merge / Discard buttons of the viewed agent.
fn render_agent_header(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let Some(a) = app.viewed_agent() else {
        return;
    };
    let width = area.width as usize;
    let meta = truncate_str(
        &format!("{}:{} · {} ", a.provider, a.model, a.state.label()),
        width.saturating_sub(16),
    );
    let title = row(
        width,
        vec![
            Span::styled(" ● ", fg(agent_color(a.state))),
            Span::styled(
                truncate_str(&a.title, width.saturating_sub(meta.chars().count() + 4)),
                bold(TEXT),
            ),
        ],
        vec![Span::styled(meta, fg(FAINT))],
        Style::default(),
    );

    let mergeable = !matches!(a.state, AgentState::Running | AgentState::Merged)
        && app.agent_diffs.get(&a.id).is_some_and(|d| !d.is_empty());
    let armed = app.discard_armed.as_deref() == Some(a.id.as_str());
    let summary = format!("  own worktree · {} tok · ${:.4}", a.tokens, a.cost_usd);

    let mut spans = vec![Span::raw(" ")];
    let mut x = area.x + 1;
    if mergeable {
        let label = if app.merging.as_deref() == Some(a.id.as_str()) {
            "Merging…"
        } else {
            "Merge (Ctrl+G)"
        };
        let button = chip(label, solid(ACCENT));
        app.regions.merge_button = Rect::new(x, area.y + 1, button.width() as u16, 1);
        x += button.width() as u16 + 1;
        spans.push(button);
        spans.push(Span::raw(" "));
    }
    let discard = if armed {
        chip("Delete unmerged work?", solid(RED))
    } else {
        chip("Discard", fg(RED).bg(SURFACE))
    };
    app.regions.discard_button = Rect::new(x, area.y + 1, discard.width() as u16, 1);
    spans.push(discard);
    spans.push(Span::styled(summary, fg(FAINT)));

    let rule = Line::from(Span::styled("─".repeat(width), fg(BORDER)));
    frame.render_widget(Paragraph::new(vec![title, Line::from(spans), rule]), area);
}

/// The hands-free indicator on the composer's top border: a pulsing dot, the mode, and an
/// animated `...` while listening or transcribing.
fn voice_title(app: &AppState) -> Option<Line<'static>> {
    let dots = crate::app::voice::dots(app.spinner_frame);
    let pulse = if (app.spinner_frame / 6).is_multiple_of(2) {
        ACCENT
    } else {
        DIM
    };
    match app.voice {
        crate::app::voice::VoiceState::Off => None,
        crate::app::voice::VoiceState::Listening { mode, .. } => {
            let (label, hint) = match mode {
                crate::app::voice::VoiceMode::Hold => (
                    format!("voice (push-to-talk){dots} "),
                    "release Ctrl+Space",
                ),
                crate::app::voice::VoiceMode::Toggle => {
                    (format!("voice mode{dots} "), "/voice or Esc to stop")
                }
            };
            Some(Line::from(vec![
                Span::styled(" ● ", fg(pulse)),
                Span::styled(label, fg(ACCENT)),
                Span::styled(format!("{hint} "), fg(FAINT)),
            ]))
        }
        // Same pulsing dot as listening, so the wait after release is visibly "working".
        crate::app::voice::VoiceState::Transcribing { .. } => Some(Line::from(vec![
            Span::styled(" ● ", fg(pulse)),
            Span::styled(format!("transcribing{dots} "), fg(ACCENT)),
        ])),
    }
}

fn render_center_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Center;
    let box_area = Rect::new(
        area.x + 1,
        area.y,
        area.width.saturating_sub(2),
        area.height,
    );
    let inner_width = box_area.width.saturating_sub(4).max(1) as usize;
    app.input.set_width(inner_width);
    let input_rows = app.input.rows(inner_width);
    let max_input_lines = (area.height.saturating_sub(8) as usize).clamp(1, 8);
    let visible_input_lines = input_rows.len().clamp(1, max_input_lines) as u16;
    let header_h = if app.viewed_agent().is_some() { 3 } else { 0 };
    let queue_h = u16::from(!app.queued_prompts.is_empty());

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Min(3),
            Constraint::Length(queue_h),
            Constraint::Length(visible_input_lines + 2),
        ])
        .split(area);
    let chat_area = Rect::new(
        chunks[1].x + 2,
        chunks[1].y,
        chunks[1].width.saturating_sub(4),
        chunks[1].height,
    );
    let input_area = Rect::new(box_area.x, chunks[3].y, box_area.width, chunks[3].height);
    app.regions.chat_pane = chunks[1];
    app.regions.input_pane = input_area;
    app.regions.merge_button = Rect::default();
    app.regions.discard_button = Rect::default();
    if header_h > 0 {
        render_agent_header(frame, chunks[0], app);
    }

    let width = chat_area.width.max(1) as usize;
    let lines = match app.viewed_agent() {
        Some(agent) => agent_transcript(app, agent, width),
        None => main_transcript(app, width),
    };
    let chat = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max_scroll = chat
        .line_count(chat_area.width.max(1))
        .saturating_sub(chat_area.height as usize)
        .min(u16::MAX as usize) as u16;
    app.chat_max_scroll = max_scroll;
    if app.auto_scroll_chat || app.chat_scroll >= max_scroll {
        app.chat_scroll = max_scroll;
        app.auto_scroll_chat = true;
    }
    app.regions.chat_text = chat_area;
    if let Some(sel) = app.chat_selection.as_mut() {
        if sel.copy {
            sel.copy = false;
            let text = selected_text(&chat, chat_area.width, sel);
            if !text.trim().is_empty() {
                app.selection_to_copy = Some(text);
            }
        }
    }
    frame.render_widget(chat.scroll((app.chat_scroll, 0)), chat_area);
    if let Some(sel) = app.chat_selection {
        let buf = frame.buffer_mut();
        for y in 0..chat_area.height {
            let line = app.chat_scroll as usize + y as usize;
            for x in 0..chat_area.width {
                if sel.contains(x, line) {
                    buf[(chat_area.x + x, chat_area.y + y)].set_bg(SELECTION);
                }
            }
        }
    }
    if !app.auto_scroll_chat {
        let label = chip("↓ End for latest", bold(TEXT).bg(SELECT));
        let w = (label.width() as u16).min(chat_area.width);
        let at = Rect::new(
            chat_area.right() - w,
            chat_area.bottom().saturating_sub(1),
            w,
            1,
        );
        frame.render_widget(Paragraph::new(Line::from(label)), at);
    }

    if queue_h > 0 {
        let next = app
            .queued_prompts
            .front()
            .map(|s| {
                truncate_str(
                    &s.replace('\n', " "),
                    area.width.saturating_sub(36) as usize,
                )
            })
            .unwrap_or_default();
        let line = Line::from(vec![
            Span::raw(" "),
            chip(
                format!("queued {}", app.queued_prompts.len()),
                solid(ACCENT),
            ),
            Span::styled(format!(" {next}  "), fg(DIM)),
            Span::styled("/clear-queue", fg(FAINT)),
        ]);
        frame.render_widget(Paragraph::new(line), chunks[2]);
    }

    let target = match app.viewed_agent() {
        Some(a) if a.state == AgentState::Running => {
            format!(" btw to {} · Esc stops it ", truncate_str(&a.title, 24))
        }
        Some(a) => format!(" to agent: {} ", truncate_str(&a.title, 28)),
        None if app.busy => match app.target_worker() {
            Some(w) if app.control.is_steerable(&w.worker_id) => format!(
                " btw to {} ({}) · Ctrl+T next · Ctrl+X stops it ",
                truncate_str(&w.title, 20),
                w.provider
            ),
            Some(w) => format!(
                " {} reads no btw mid-turn: Enter queues · Ctrl+X stops it ",
                w.provider
            ),
            None if !app.live_workers().is_empty() => {
                " Enter queues · Ctrl+T pick a worker to message/stop · Esc stops all ".to_string()
            }
            None => " Enter queues · Esc stops ".to_string(),
        },
        None => " to main chat · Ctrl+P new agent ".to_string(),
    };
    let text_lines: Vec<Line> = if app.input.text().is_empty() {
        let hint = if app
            .viewed_agent()
            .is_some_and(|a| a.state == AgentState::Running)
        {
            "Tell this agent something while it works…"
        } else if app.selected_agent.is_some() {
            "Follow up with this agent…"
        } else if app.target_worker().is_some() {
            "Tell this worker something while it works…"
        } else {
            "Ask anything · / commands · @ files · Ctrl+Space voice"
        };
        vec![Line::from(Span::styled(hint, fg(FAINT)))]
    } else {
        input_rows
            .iter()
            .map(|&(start, end)| Line::raw(app.input.text()[start..end].to_string()))
            .collect()
    };
    let (cursor_row, cursor_col) = app.input.cursor_position(inner_width);
    let input_scroll = (cursor_row + 1).saturating_sub(visible_input_lines as usize);
    let mut composer = card(if focused { ACCENT } else { BORDER })
        .padding(Padding::horizontal(1))
        .title_bottom(Line::from(Span::styled(target, fg(FAINT))).right_aligned());
    if let Some(title) = voice_title(app) {
        composer = composer.title_top(title);
    }
    frame.render_widget(
        Paragraph::new(text_lines)
            .scroll((input_scroll as u16, 0))
            .block(composer),
        input_area,
    );

    let modal_open = !app.permissions.is_empty()
        || !app.questions.is_empty()
        || app.setup_wizard.open
        || app.voice_setup.open
        || app.config_editor.open
        || app.mode_picker.open
        || app.pending_plan.is_some()
        || app.diff_zoomed;
    if focused && !modal_open {
        if let Some(ref ac) = app.autocomplete {
            render_autocomplete_popup(frame, input_area, ac);
        }
        let cx = (input_area.x + 2 + cursor_col as u16).min(input_area.right().saturating_sub(2));
        let cy = (input_area.y + 1 + (cursor_row - input_scroll) as u16)
            .min(input_area.bottom().saturating_sub(2));
        frame.set_cursor_position((cx, cy));
    }
}

/// The text a selection covers, as the transcript draws it: wrapped lines become separate
/// lines, and trailing blanks are dropped. Lines scrolled out of view are included.
fn selected_text(chat: &Paragraph<'_>, width: u16, sel: &ChatSelection) -> String {
    let ((c0, l0), (c1, l1)) = sel.ordered();
    // Draw just the selected lines, at most a few thousand of them, off screen.
    let rows = (l1 - l0 + 1).min(4000) as u16;
    let area = Rect::new(0, 0, width.max(1), rows);
    let mut buf = Buffer::empty(area);
    let Ok(first) = u16::try_from(l0) else {
        return String::new();
    };
    chat.clone().scroll((first, 0)).render(area, &mut buf);
    let mut out = Vec::new();
    for y in 0..rows {
        let line = l0 + y as usize;
        let from = if line == l0 { c0 } else { 0 };
        let to = if line == l1 { c1 } else { area.width - 1 };
        let mut text = String::new();
        let mut x = from;
        while x <= to && x < area.width {
            let sym = buf[(x, y)].symbol();
            text.push_str(sym);
            // A wide character covers the next cell too, which holds a blank.
            x += Span::raw(sym).width().max(1) as u16;
        }
        out.push(text.trim_end().to_string());
    }
    out.join("\n")
}

fn render_autocomplete_popup(
    frame: &mut Frame,
    input_area: Rect,
    ac: &crate::app::state::AutocompleteState,
) {
    if ac.items.is_empty() || input_area.y < 3 || input_area.width < 20 {
        return;
    }
    let height = (ac.items.len() as u16 + 2).min(input_area.y);
    let popup = Rect {
        x: input_area.x,
        y: input_area.y.saturating_sub(height),
        width: input_area.width,
        height,
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );
    let title = match ac.kind {
        AutocompleteKind::SlashCommand => " commands · Tab inserts ",
        AutocompleteKind::FileMention => " files · Tab inserts ",
    };
    let inner = popup.width.saturating_sub(2) as usize;
    let items: Vec<ListItem> = ac
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let style = if i == ac.selected_idx {
                Style::default().bg(SELECT)
            } else {
                Style::default()
            };
            let label = if item.description.is_empty() {
                truncate_str(&item.label, inner.saturating_sub(1))
            } else {
                format!("{:<14}", item.label)
            };
            let room = inner.saturating_sub(label.chars().count() + 2);
            ListItem::new(row(
                inner,
                vec![
                    Span::styled(format!(" {label}"), bold(ACCENT)),
                    Span::styled(truncate_str(&item.description, room), fg(DIM)),
                ],
                Vec::new(),
                style,
            ))
        })
        .collect();
    frame.render_widget(
        List::new(items).block(card(BORDER).title(Span::styled(title, fg(FAINT)))),
        popup,
    );
}

fn render_right_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Right;
    // Subtask workers belong to the main chat and only take space while there are some.
    let workers_h = if app.workers.is_empty() || app.selected_agent.is_some() {
        0
    } else {
        (app.workers.len() as u16 + 2)
            .min(area.height * 35 / 100)
            .max(3)
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(workers_h), Constraint::Min(5)])
        .split(area);
    app.regions.workers_pane = chunks[0];
    app.regions.diff_pane = chunks[1];

    if workers_h > 0 {
        let mut lines = vec![heading("WORKERS")];
        for w in &app.workers {
            let color = match w.state {
                WorkerState::Queued => FAINT,
                WorkerState::Running if app.stopping.contains(&w.worker_id) => RED,
                WorkerState::Running => AMBER,
                WorkerState::Done => GREEN,
                WorkerState::Failed => RED,
                WorkerState::Stopped => DIM,
            };
            let detail = w.detail.as_deref().unwrap_or_default();
            let picked = app.stream_target.as_deref() == Some(w.worker_id.as_str());
            lines.push(Line::from(vec![
                Span::styled(if picked { " ▶ " } else { " ● " }, fg(color)),
                Span::styled(format!("{} ", w.title), fg(TEXT)),
                Span::styled(format!("{}:{} {detail}", w.provider, w.model), fg(FAINT)),
            ]));
        }
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::LEFT)
                    .border_style(fg(BORDER))
                    .style(Style::default().bg(PANEL)),
            ),
            chunks[0],
        );
    }

    render_diff_viewer(frame, chunks[1], app, focused, false);
}

fn render_diff_zoom_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect_clamped(90, 88, 60, 18, area);
    app.regions.diff_zoom_modal = popup;
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );
    render_diff_viewer(frame, popup, app, true, true);
}

fn render_diff_viewer(
    frame: &mut Frame,
    area: Rect,
    app: &mut AppState,
    focused: bool,
    zoomed: bool,
) {
    // Clamp cursor & open file index if git snapshot changed
    if app.diff_files().is_empty() {
        app.diff_file_cursor = 0;
        app.diff_selected_file = None;
    } else {
        let last = app.diff_files().len() - 1;
        app.diff_file_cursor = app.diff_file_cursor.min(last);
        if let Some(idx) = app.diff_selected_file {
            if idx >= app.diff_files().len() {
                app.diff_selected_file = None;
            }
        }
    }

    let zoom_hint = if zoomed { "Esc closes" } else { "F7 zooms" };
    let title: Line = match app.diff_selected_file {
        None => {
            let files = app.diff_files();
            let added: usize = files.iter().map(|f| f.additions).sum();
            let removed: usize = files.iter().map(|f| f.deletions).sum();
            let name = if app.selected_agent.is_some() {
                " AGENT CHANGES"
            } else {
                " CHANGES"
            };
            Line::from(vec![
                Span::styled(name, bold(FAINT)),
                Span::styled(format!("  {} ", files.len()), fg(DIM)),
                Span::styled(format!("+{added} "), fg(GREEN)),
                Span::styled(format!("−{removed} "), fg(RED)),
            ])
        }
        Some(idx) => {
            let f = &app.diff_files()[idx];
            let room = (area.width as usize).saturating_sub(16).max(10);
            Line::from(vec![
                Span::styled(format!(" {} ", truncate_str(&f.path, room)), bold(TEXT)),
                Span::styled(format!("+{} ", f.additions), fg(GREEN)),
                Span::styled(format!("−{} ", f.deletions), fg(RED)),
            ])
        }
    };

    let outer = if zoomed {
        card(ACCENT).title(title)
    } else {
        Block::default()
            .borders(Borders::LEFT)
            .border_style(fg(if focused { ACCENT } else { BORDER }))
            .style(Style::default().bg(PANEL).fg(TEXT))
            .title(title)
    };
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if app.diff_files().is_empty() {
        let message = match app.viewed_agent().map(|a| a.state) {
            Some(AgentState::Running) => "Changes appear when the agent finishes its turn.",
            Some(AgentState::Merged) => "Merged into your files.",
            Some(_) => "This agent changed no files.",
            None if !app.git.is_repo => "Not a git repository",
            None => "Working tree clean",
        };
        app.regions.diff_files_pane = Rect::default();
        app.regions.diff_back_bar = Rect::default();
        app.regions.diff_content_pane = Rect::default();
        frame.render_widget(
            Paragraph::new(Span::styled(format!(" {message}"), fg(FAINT)))
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }

    // View 1: VS Code-style Source Control Changed Files list
    if app.diff_selected_file.is_none() {
        let hint_h = if inner.height >= 4 { 1u16 } else { 0u16 };
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(hint_h)])
            .split(inner);

        app.regions.diff_files_pane = sections[0];
        app.regions.diff_back_bar = Rect::default();
        app.regions.diff_content_pane = Rect::default();

        let visible_rows = sections[0].height as usize;
        let sel = app.diff_file_cursor;
        let start_row = sel.saturating_sub(visible_rows / 2);
        let inner_w = sections[0].width as usize;

        let mut items: Vec<ListItem> = Vec::with_capacity(visible_rows);
        for (i, f) in app
            .diff_files()
            .iter()
            .enumerate()
            .skip(start_row)
            .take(visible_rows)
        {
            let selected = i == sel;
            let bg = if selected {
                Style::default().bg(SELECT).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let status_color = match f.status {
                FileStatus::Added | FileStatus::Untracked => GREEN,
                FileStatus::Deleted => RED,
                FileStatus::Modified => AMBER,
                FileStatus::Renamed => ACCENT,
            };
            let marker = if selected { "▶ " } else { "  " };
            let add_str = format!(" +{}", f.additions);
            let del_str = format!(" -{}", f.deletions);
            let budget = inner_w.saturating_sub(marker.len() + 4 + add_str.len() + del_str.len());
            let path_disp = truncate_str(&f.path, budget);
            let pad = budget.saturating_sub(path_disp.chars().count());

            items.push(ListItem::new(Line::from(vec![
                Span::styled(marker, bg.fg(ACCENT)),
                Span::styled(format!("[{}] ", f.status.badge()), bg.fg(status_color)),
                Span::styled(path_disp, bg.fg(if selected { TEXT } else { DIM })),
                Span::styled(" ".repeat(pad), bg),
                Span::styled(add_str, bg.fg(GREEN)),
                Span::styled(del_str, bg.fg(RED)),
            ])));
        }
        frame.render_widget(List::new(items), sections[0]);

        if hint_h > 0 {
            let hint = if zoomed {
                " Enter opens · ↑↓ select · Esc closes"
            } else {
                " Enter opens · ↑↓ select · r refresh"
            };
            frame.render_widget(
                Paragraph::new(truncate_str(hint, inner_w)).style(Style::default().fg(FAINT)),
                sections[1],
            );
        }
        return;
    }

    // View 2: Single-file Diff view with clickable "← Back to files" header
    let file_idx = app.diff_selected_file.unwrap();
    let total_files = app.diff_files().len();
    let hint_h = if inner.height >= 5 { 1u16 } else { 0u16 };
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // back bar + divider
            Constraint::Min(1),    // file diff content
            Constraint::Length(hint_h),
        ])
        .split(inner);

    app.regions.diff_back_bar = Rect {
        x: sections[0].x,
        y: sections[0].y,
        width: sections[0].width,
        height: 1,
    };
    app.regions.diff_files_pane = Rect::default();
    app.regions.diff_content_pane = sections[1];

    let inner_w = sections[0].width as usize;
    let back_line = Line::from(vec![
        Span::styled(
            " ← Files ",
            Style::default()
                .bg(SELECT)
                .fg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  ({}/{})  [/]: prev/next", file_idx + 1, total_files),
            Style::default().fg(FAINT),
        ),
    ]);
    let header_lines = vec![
        back_line,
        Line::from(Span::styled(
            "─".repeat(inner_w),
            Style::default().fg(FAINT),
        )),
    ];
    frame.render_widget(Paragraph::new(header_lines), sections[0]);

    let source_lines = &app.diff_files()[file_idx].lines;
    let styled_lines: Vec<Line> = source_lines
        .iter()
        .map(|dl| {
            let style = match dl.kind {
                DiffLineKind::FileHeader => Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
                DiffLineKind::HunkHeader => Style::default().fg(ACCENT),
                DiffLineKind::Added => fg(GREEN).bg(ADDED_BG),
                DiffLineKind::Removed => fg(RED).bg(REMOVED_BG),
                DiffLineKind::Meta => Style::default().fg(CODE),
                DiffLineKind::Context => Style::default().fg(DIM),
            };
            Line::from(Span::styled(dl.text.clone(), style))
        })
        .collect();

    let diff_view_h = sections[1].height as usize;
    let diff_view_w = sections[1].width.max(1) as usize;

    let (diff_widget, total_visual_lines) = if app.diff_wrap {
        let p = Paragraph::new(styled_lines).wrap(Wrap { trim: false });
        let count = p.line_count(diff_view_w as u16);
        (p, count)
    } else {
        let count = styled_lines.len();
        let p = Paragraph::new(styled_lines);
        (p, count)
    };

    let max_scroll = total_visual_lines
        .saturating_sub(diff_view_h)
        .min(u16::MAX as usize) as u16;
    app.diff_max_scroll = max_scroll;
    app.diff_scroll = app.diff_scroll.min(max_scroll);
    let hscroll = if app.diff_wrap { 0 } else { app.diff_hscroll };

    frame.render_widget(diff_widget.scroll((app.diff_scroll, hscroll)), sections[1]);

    if hint_h > 0 {
        let pos = format!(
            "L{}/{}",
            (app.diff_scroll as usize + 1).min(total_visual_lines.max(1)),
            total_visual_lines.max(1)
        );
        let hint = format!(" {pos} · Esc files · [ ] prev/next · w wrap · h/l pan · {zoom_hint}");
        frame.render_widget(
            Paragraph::new(truncate_str(&hint, sections[2].width as usize))
                .style(Style::default().fg(FAINT)),
            sections[2],
        );
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &AppState) {
    let dragging = match app.dragging_divider {
        Some(DividerDrag::LeftCenter | DividerDrag::CenterRight) => "resizing · ",
        None => "",
    };
    let width = area.width as usize;
    let hints = if width >= 110 {
        "Ctrl+P agent · Alt+↑↓ switch · Tab focus · F2 modes · /help "
    } else {
        "/help "
    };
    let status = truncate_str(
        &format!(" {dragging}{}", app.status_message.replace('\n', " ")),
        width.saturating_sub(hints.chars().count() + 1),
    );
    let line = row(
        width,
        vec![Span::styled(status, fg(DIM))],
        vec![Span::styled(hints, fg(FAINT))],
        Style::default().bg(PANEL),
    );
    frame.render_widget(Paragraph::new(line), area);
}

fn render_consent_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let Some(ref plan) = app.pending_plan else {
        return;
    };
    let popup = centered_rect_clamped(74, 74, 54, 16, area);
    app.regions.consent_modal = popup;
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let outer = Block::default()
        .title(" Model Consent Required ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(AMBER));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5), // Reason & proposed summary
            Constraint::Min(5),    // Accept proposed OR pick alternative
            Constraint::Length(2), // Controls hint
        ])
        .split(inner);
    app.regions.consent_list_pane = sections[1];

    let mut header_lines = vec![Line::from(Span::styled(
        format!("  {}", plan.consent_reason),
        Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
    ))];

    let proposed_label = match &plan.decision {
        RouteDecision::Single {
            effort,
            target,
            reason,
            routed_by,
        } => {
            header_lines.push(Line::from(format!("  Router ({routed_by}): {reason}")));
            format!(
                "ACCEPT PROPOSED -> {} (effort: {})",
                target.display_id(),
                effort
            )
        }
        RouteDecision::Decomposed {
            reason,
            subtasks,
            routed_by,
        } => {
            header_lines.push(Line::from(format!("  Router ({routed_by}): {reason}")));
            for st in subtasks.iter().take(2) {
                let kind = if st.read_only { "PAR-READ" } else { "SEQ-EDIT" };
                header_lines.push(Line::from(Span::styled(
                    format!("    [{kind}] {} -> {}:{}", st.title, st.provider, st.model),
                    Style::default().fg(DIM),
                )));
            }
            format!(
                "ACCEPT DECOMPOSED PLAN ({} subtasks across CLIs)",
                subtasks.len()
            )
        }
        RouteDecision::Council {
            reason, members, ..
        } => {
            header_lines.push(Line::from(format!("  {reason}")));
            let names: Vec<String> = members.iter().map(|m| m.display_id()).collect();
            format!("ACCEPT COUNCIL ({})", names.join(" + "))
        }
        RouteDecision::Pipeline {
            reason,
            builder,
            reviewer,
        } => {
            header_lines.push(Line::from(format!("  {reason}")));
            format!(
                "ACCEPT PIPELINE ({} -> {})",
                builder.display_id(),
                reviewer.display_id()
            )
        }
    };

    frame.render_widget(
        Paragraph::new(header_lines).wrap(Wrap { trim: false }),
        sections[0],
    );

    let total_opts = 1 + plan.alternatives.len();
    let visible_rows = sections[1].height.saturating_sub(2).max(1) as usize;
    let sel = plan.selected_option.min(total_opts.saturating_sub(1));
    let start_idx = sel.saturating_sub(visible_rows / 2);

    let mut items = Vec::with_capacity(visible_rows);
    for opt_idx in start_idx..(start_idx + visible_rows).min(total_opts) {
        let selected = opt_idx == sel;
        if opt_idx == 0 {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("{} {proposed_label}", if selected { "▶" } else { " " }),
                if selected {
                    Style::default()
                        .bg(GREEN)
                        .fg(ON_ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(GREEN)
                },
            ))));
        } else {
            let alt = &plan.alternatives[opt_idx - 1];
            let style = if selected {
                Style::default()
                    .bg(ACCENT)
                    .fg(ON_ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(DIM)
            };
            items.push(ListItem::new(Line::from(Span::styled(
                format!(
                    "{} Alternative: {:<32} (effort: {})",
                    if selected { "▶" } else { " " },
                    alt.display_id(),
                    alt.effort
                ),
                style,
            ))));
        }
    }

    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(" Choose Proposed or Alternative Model (↑/↓ or click) ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT)),
        ),
        sections[1],
    );

    let hint = Line::from(vec![
        Span::styled(
            "  [Enter] ",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Run   "),
        Span::styled(
            "[a] ",
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Always allow   "),
        Span::styled("[↑/↓] ", Style::default().fg(ACCENT)),
        Span::raw("Alternative   "),
        Span::styled("[Esc] ", Style::default().fg(RED)),
        Span::raw("Cancel"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);
}

fn render_mode_picker_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect_clamped(68, 76, 56, 20, area);
    app.regions.mode_modal = popup;
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let outer = Block::default()
        .title(" Mode, Tier & Model Selector (F2 / Ctrl+O) ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Routing mode toggle (4 modes)
            Constraint::Length(3), // Model tier toggle
            Constraint::Length(3), // Permission mode toggle
            Constraint::Length(3), // Live type-to-filter box
            Constraint::Min(4),    // Discovered models list
            Constraint::Length(2), // Controls hint
        ])
        .split(inner);
    app.regions.mode_routing_row = sections[0];
    app.regions.mode_tier_row = sections[1];
    app.regions.mode_perm_row = sections[2];
    app.regions.mode_list_pane = sections[4];

    // 1. Routing mode row (4 modes)
    let mut routing_spans = vec![Span::raw("  [←/→]  ")];
    for (mode, label, color) in [
        (RoutingMode::Multi, " MULTI ", GREEN),
        (RoutingMode::Council, " COUNCIL ", ACCENT),
        (RoutingMode::Pipeline, " PIPELINE ", AMBER),
        (RoutingMode::Single, " SINGLE ", CODE),
    ] {
        let style = if app.mode_picker.routing_mode == mode {
            Style::default()
                .bg(color)
                .fg(ON_ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FAINT)
        };
        routing_spans.push(Span::styled(label, style));
        routing_spans.push(Span::raw("  "));
    }
    frame.render_widget(
        Paragraph::new(Line::from(routing_spans)).block(
            Block::default()
                .title(" Execution Mode ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(FAINT)),
        ),
        sections[0],
    );

    // 2. Model Tier row
    let mut tier_spans = vec![Span::raw("  [F4]   ")];
    let mut tier_opts: Vec<(Option<String>, String)> = vec![(None, " OFF (ALL) ".to_string())];
    for name in app.config.tier_names() {
        tier_opts.push((Some(name.clone()), format!(" {} ", name.to_uppercase())));
    }
    for (opt, label) in tier_opts {
        let active = app.mode_picker.tier == opt;
        let style = if active {
            Style::default()
                .bg(ACCENT)
                .fg(TEXT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FAINT)
        };
        tier_spans.push(Span::styled(label, style));
        tier_spans.push(Span::raw("  "));
    }
    frame.render_widget(
        Paragraph::new(Line::from(tier_spans)).block(
            Block::default()
                .title(" Model Tier (click or F4) ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(FAINT)),
        ),
        sections[1],
    );

    // 3. Permission mode row
    let perm_spans: Vec<Span> = [
        PermissionMode::Ask,
        PermissionMode::Code,
        PermissionMode::Yolo,
    ]
    .into_iter()
    .flat_map(|m| {
        let style = if app.mode_picker.permission_mode == m {
            let bg = match m {
                PermissionMode::Ask => ACCENT,
                PermissionMode::Code => AMBER,
                PermissionMode::Yolo => RED,
            };
            Style::default()
                .bg(bg)
                .fg(ON_ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FAINT)
        };
        vec![
            Span::styled(format!(" {} ", m.label()), style),
            Span::raw(" "),
        ]
    })
    .collect();
    let mut perm_row = vec![Span::raw("  [S-Tab] ")];
    perm_row.extend(perm_spans);
    frame.render_widget(
        Paragraph::new(Line::from(perm_row)).block(
            Block::default()
                .title(" Permission Mode ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(FAINT)),
        ),
        sections[2],
    );

    // 4. Filter input row
    let filtered = app.mode_picker.filtered_targets();
    let filter_text = format!("  {}▌", app.mode_picker.filter);
    frame.render_widget(
        Paragraph::new(filter_text).block(
            Block::default()
                .title(format!(
                    " Filter Models ({}/{}) — type to search ",
                    filtered.len(),
                    app.mode_picker.all_targets.len()
                ))
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT)),
        ),
        sections[3],
    );

    // 5. Single-CLI target list
    let list_title = match app.mode_picker.routing_mode {
        RoutingMode::Single => " Single-CLI Model (↑/↓ or click to choose) ",
        RoutingMode::Multi => " Auto-routed in MULTI — picking a model below switches to SINGLE ",
        RoutingMode::Council => {
            " Runs eligible CLIs in COUNCIL — picking below switches to SINGLE "
        }
        RoutingMode::Pipeline => {
            " Runs build -> review in PIPELINE — picking below switches to SINGLE "
        }
    };
    let visible_rows = sections[4].height.saturating_sub(2).max(1) as usize;
    let sel = app
        .mode_picker
        .selected_target_idx
        .min(filtered.len().saturating_sub(1));
    let start_idx = sel.saturating_sub(visible_rows / 2);
    let items: Vec<ListItem> = filtered
        .iter()
        .enumerate()
        .skip(start_idx)
        .take(visible_rows)
        .map(|(i, t)| {
            let selected = i == sel;
            let prefix = if selected { "▶ " } else { "  " };
            let style = if selected {
                Style::default()
                    .bg(FAINT)
                    .fg(TEXT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(DIM)
            };
            ListItem::new(Line::from(Span::styled(
                format!("{prefix}{:<40} ({})", t.display_id(), t.effort),
                style,
            )))
        })
        .collect();
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(list_title)
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(if app.mode_picker.routing_mode == RoutingMode::Single {
                    Style::default().fg(CODE)
                } else {
                    Style::default().fg(FAINT)
                }),
        ),
        sections[4],
    );

    // 6. Footer hint
    let hint = Line::from(vec![
        Span::styled(
            "  [Enter] ",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Apply & Save   "),
        Span::styled("[←/→] ", Style::default().fg(ACCENT)),
        Span::raw("Mode   "),
        Span::styled("[F4] ", Style::default().fg(ACCENT)),
        Span::raw("Tier   "),
        Span::styled("[S-Tab] ", Style::default().fg(AMBER)),
        Span::raw("Perms   "),
        Span::styled("[Esc] ", Style::default().fg(RED)),
        Span::raw("Cancel"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[5]);
}

fn render_voice_setup_modal(frame: &mut Frame, area: Rect, app: &AppState) {
    let popup = centered_rect_clamped(78, 78, 60, 20, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let diag = &app.voice_setup.diagnostics;
    let title = format!(" Hands-Free Voice Setup ({}) ", diag.os_label);
    let outer = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(10), Constraint::Length(2)])
        .split(inner);

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(
            "  Local speech-to-text (audio never leaves your machine):",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

    // 1. Recorder
    if let Some(ref rec) = diag.recorder {
        lines.push(Line::from(vec![
            Span::styled("  [✓] ", fg(GREEN)),
            Span::raw(format!("Audio recorder: {rec}")),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled("  [✗] ", fg(RED)),
            Span::raw("Audio recorder missing"),
        ]));
        lines.push(Line::from(Span::styled(
            format!("      Install: {}", diag.recorder_install_hint()),
            fg(AMBER),
        )));
    }

    // 2. whisper-cli
    if let Some(ref bin) = diag.whisper_bin {
        lines.push(Line::from(vec![
            Span::styled("  [✓] ", fg(GREEN)),
            Span::raw(format!("whisper.cpp: {}", bin.display())),
        ]));
    } else {
        let auto_tag = if diag.can_auto_install_whisper() {
            " (auto-installable)"
        } else {
            ""
        };
        lines.push(Line::from(vec![
            Span::styled("  [✗] ", fg(RED)),
            Span::raw(format!("whisper-cli missing{auto_tag}")),
        ]));
        if !diag.can_auto_install_whisper() {
            lines.push(Line::from(Span::styled(
                format!("      Install: {}", diag.whisper_install_hint()),
                fg(AMBER),
            )));
        }
    }

    // 3. Model
    if let Some(ref model) = diag.model {
        lines.push(Line::from(vec![
            Span::styled("  [✓] ", fg(GREEN)),
            Span::raw(format!("Whisper model: {}", model.display())),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled("  [✗] ", fg(RED)),
            Span::raw("Whisper model missing — pick one to download (↑/↓ or 1-4):"),
        ]));
        for (idx, preset) in crate::app::voice_setup::MODEL_PRESETS.iter().enumerate() {
            let active = idx == app.voice_setup.selected_model_idx;
            let marker = if active { "▸" } else { " " };
            let style = if active {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                fg(TEXT)
            };
            lines.push(Line::from(vec![
                Span::styled(format!("    {marker} [{}] {:<8} ({}) ", idx + 1, preset.name, preset.size_label), style),
                Span::styled(preset.description, fg(FAINT)),
            ]));
        }
    }

    if app.voice_setup.installing || !app.voice_setup.progress_lines.is_empty() {
        lines.push(Line::from(""));
        let spinner = crate::app::voice::dots(app.spinner_frame);
        let hdr = if app.voice_setup.installing {
            format!("  Installing{spinner}")
        } else {
            "  Setup log:".to_string()
        };
        lines.push(Line::from(Span::styled(hdr, fg(ACCENT))));
        for p in &app.voice_setup.progress_lines {
            lines.push(Line::from(Span::styled(format!("    {p}"), fg(FAINT))));
        }
    }

    if let Some(ref err) = app.voice_setup.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(format!("  Error: {err}"), fg(RED))));
    }

    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }),
        sections[0],
    );

    let hint = if app.voice_setup.installing {
        Line::from(vec![
            Span::styled("  Installing… ", fg(ACCENT)),
            Span::styled("[Esc] ", fg(FAINT)),
            Span::raw("Close (continues in background)"),
        ])
    } else if diag.is_ready() {
        Line::from(vec![
            Span::styled(
                "  [Enter / s] ",
                Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
            ),
            Span::raw("Start listening   "),
            Span::styled("[r] ", fg(ACCENT)),
            Span::raw("Re-scan   "),
            Span::styled("[Esc] ", fg(FAINT)),
            Span::raw("Close"),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                "  [Enter / i] ",
                Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
            ),
            Span::raw("Install & download   "),
            Span::styled("[r] ", fg(ACCENT)),
            Span::raw("Re-scan   "),
            Span::styled("[Esc] ", fg(FAINT)),
            Span::raw("Close"),
        ])
    };
    frame.render_widget(Paragraph::new(hint), sections[1]);
}

fn render_setup_wizard_modal(frame: &mut Frame, area: Rect, app: &AppState) {
    let popup = centered_rect_clamped(76, 76, 56, 18, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let step_title = match app.setup_wizard.step {
        0 => " kern Setup Wizard (1/3) — Provider CLIs ",
        1 => " kern Setup Wizard (2/3) — Default Modes ",
        _ => " kern Setup Wizard (3/3) — Router & Consent ",
    };
    let outer = Block::default()
        .title(step_title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(8), Constraint::Length(2)])
        .split(inner);

    match app.setup_wizard.step {
        0 => {
            let mut text = String::from(
                "Welcome to kern! Let's verify your installed provider CLIs and configure your defaults.\n\n",
            );
            text.push_str(&format_setup_guide(&app.setup_infos));
            if !app.discovered_models.is_empty() {
                text.push_str(&format!(
                    "\nDiscovered {} live models across your installed CLIs.\n",
                    app.discovered_models.len()
                ));
            }
            frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), sections[0]);
            let hint = Line::from(vec![
                Span::styled(
                    "  [Enter / →] ",
                    Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
                ),
                Span::raw("Next   "),
                Span::styled("[r] ", Style::default().fg(ACCENT)),
                Span::raw("Re-scan CLIs   "),
                Span::styled("[Esc] ", Style::default().fg(FAINT)),
                Span::raw("Skip for now"),
            ]);
            frame.render_widget(Paragraph::new(hint), sections[1]);
        }
        1 => {
            let mut lines = vec![
                Line::from(Span::styled(
                    "  1. Choose Default Execution Mode (← / →):",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for (mode, desc, color) in [
                (
                    RoutingMode::Multi,
                    "MULTI     — Specialist + quota-balanced routing across all CLIs",
                    GREEN,
                ),
                (
                    RoutingMode::Council,
                    "COUNCIL   — Run agy + claude + opencode in parallel & synthesize",
                    ACCENT,
                ),
                (
                    RoutingMode::Pipeline,
                    "PIPELINE  — Specialist builds -> second provider reviews diff",
                    AMBER,
                ),
                (
                    RoutingMode::Single,
                    "SINGLE    — Direct single-CLI wrapper (zero routing overhead)",
                    CODE,
                ),
            ] {
                let active = app.setup_wizard.routing_mode == mode;
                let style = if active {
                    Style::default()
                        .bg(color)
                        .fg(ON_ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(DIM)
                };
                lines.push(Line::from(Span::styled(
                    format!("  {} {desc}", if active { "▶" } else { " " }),
                    style,
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  2. Default Permission Mode (press [p] or Shift+Tab to cycle):",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(vec![
                Span::raw("     Active: "),
                Span::styled(
                    format!(" {} ", app.setup_wizard.permission_mode.label()),
                    Style::default()
                        .bg(AMBER)
                        .fg(ON_ACCENT)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            frame.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }),
                sections[0],
            );
            let hint = Line::from(vec![
                Span::styled(
                    "  [Enter] ",
                    Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
                ),
                Span::raw("Next   "),
                Span::styled("[←/→] ", Style::default().fg(ACCENT)),
                Span::raw("Execution Mode   "),
                Span::styled("[p] ", Style::default().fg(AMBER)),
                Span::raw("Permissions   "),
                Span::styled("[Backspace] ", Style::default().fg(FAINT)),
                Span::raw("Back"),
            ]);
            frame.render_widget(Paragraph::new(hint), sections[1]);
        }
        _ => {
            let mut lines = vec![
                Line::from(Span::styled(
                    "  1. Primary LLM Router (↑ / ↓) — remaining candidates become automatic fallbacks:",
                    Style::default()
                        .fg(TEXT)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for (idx, cand) in app.setup_wizard.router_candidates.iter().enumerate() {
                let active = idx == app.setup_wizard.selected_router_idx;
                let style = if active {
                    Style::default()
                        .bg(ACCENT)
                        .fg(ON_ACCENT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(DIM)
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "  {} {} (effort: {})",
                        if active { "▶" } else { " " },
                        cand.display_id(),
                        cand.effort
                    ),
                    style,
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  2. Safety & Consent Rules (press [1], [2], [3] to toggle):",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(format!(
                "     [1] [{}] Ask consent before switching models automatically",
                if app.setup_wizard.confirm_model_switch {
                    "x"
                } else {
                    " "
                }
            )));
            lines.push(Line::from(format!(
                "     [2] [{}] Ask consent before using high/expensive models (opus, neon, high/deep)",
                if app.setup_wizard.confirm_expensive {
                    "x"
                } else {
                    " "
                }
            )));
            lines.push(Line::from(format!(
                "     [3] [{}] Ask consent before running decomposed multi-CLI plans",
                if app.setup_wizard.confirm_multi_cli {
                    "x"
                } else {
                    " "
                }
            )));
            frame.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: false }),
                sections[0],
            );
            let hint = Line::from(vec![
                Span::styled(
                    "  [Enter] ",
                    Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
                ),
                Span::raw("Save & Start kern   "),
                Span::styled("[↑/↓] ", Style::default().fg(ACCENT)),
                Span::raw("Primary Router   "),
                Span::styled("[1/2/3] ", Style::default().fg(AMBER)),
                Span::raw("Toggle Consent   "),
                Span::styled("[Backspace] ", Style::default().fg(FAINT)),
                Span::raw("Back"),
            ]);
            frame.render_widget(Paragraph::new(hint), sections[1]);
        }
    }
}

/// The picker for a question: a numbered, scrollable list of the options, with the question
/// above it. Chosen options answer at once, unless the question allows several.
fn render_question_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let Some(pending) = app.questions.front() else {
        return;
    };
    let Some(question) = pending.current() else {
        return;
    };
    let from = match &pending.source {
        QuestionSource::MidTurn { owner, .. } => {
            owner.as_deref().and_then(|id| app.agent(id)).map_or_else(
                || "main chat".to_string(),
                |a| format!("agent: {}", a.title),
            )
        }
        QuestionSource::PostTurn { .. } => "your reply".to_string(),
    };
    let title = match &pending.source {
        QuestionSource::MidTurn { .. } => format!(" {} asks ({from}) ", pending.provider),
        QuestionSource::PostTurn { .. } => format!(" {} offered a choice ", pending.provider),
    };
    let mut title = title;
    if pending.questions.len() > 1 {
        title.push_str(&format!(
            "· question {}/{} ",
            pending.step + 1,
            pending.questions.len()
        ));
    }
    let waiting = app.questions.len() - 1;
    if waiting > 0 {
        title.push_str(&format!("· {waiting} more waiting "));
    }

    let mut header_spans = Vec::new();
    if !question.header.is_empty() {
        header_spans.push(Span::styled(
            format!("{}: ", question.header),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    header_spans.push(Span::styled(
        question.question.clone(),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    let header_line = Line::from(header_spans);
    let count = question.options.len();
    let multi = question.multi_select;
    let cursor = pending.cursor;
    let ticked = pending.ticked.clone();
    let options: Vec<(String, String)> = question
        .options
        .iter()
        .map(|o| (o.label.clone(), o.description.clone()))
        .collect();

    let width = (area.width * 68 / 100).max(56).min(area.width);
    let header_rows = Paragraph::new(vec![header_line.clone()])
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(4).max(1)) as u16;
    let header_rows = header_rows.clamp(1, 6);
    let option_rows = (count as u16).clamp(1, 10) + 2;
    let height = (header_rows + option_rows + 5).min(area.height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let outer = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(AMBER));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_rows),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(inner);
    app.regions.question_modal = popup;
    app.regions.question_list_pane = sections[1];

    frame.render_widget(
        Paragraph::new(header_line).wrap(Wrap { trim: false }),
        sections[0],
    );

    let visible = sections[1].height.saturating_sub(2) as usize;
    let mut items = Vec::new();
    for index in option_window(cursor, count, visible) {
        let (label, description) = &options[index];
        let selected = index == cursor;
        let box_mark = match (multi, ticked.get(index).copied().unwrap_or(false)) {
            (false, _) => String::new(),
            (true, true) => "[x] ".to_string(),
            (true, false) => "[ ] ".to_string(),
        };
        let style = if selected {
            Style::default()
                .bg(ACCENT)
                .fg(ON_ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(TEXT)
        };
        let mut spans = vec![Span::styled(
            format!(
                "{} {}. {box_mark}{label}",
                if selected { "▶" } else { " " },
                index + 1
            ),
            style,
        )];
        if !description.is_empty() {
            spans.push(Span::styled(
                format!("  {description}"),
                if selected {
                    style
                } else {
                    Style::default().fg(DIM)
                },
            ));
        }
        items.push(ListItem::new(Line::from(spans)));
    }
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(" Options ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT)),
        ),
        sections[1],
    );

    let mut hint = String::from("  ↑/↓ move · 1-9 pick · Enter answer");
    if multi {
        hint.push_str(" · Space tick");
    }
    hint.push_str(" · Esc skip");
    frame.render_widget(
        Paragraph::new(Span::styled(hint, Style::default().fg(FAINT))),
        sections[2],
    );
}

fn render_permission_modal(frame: &mut Frame, area: Rect, app: &AppState) {
    let Some(pending) = app.permissions.front() else {
        return;
    };
    let req = &pending.request;
    let from = pending
        .owner
        .as_deref()
        .and_then(|id| app.agent(id))
        .map_or_else(
            || "main chat".to_string(),
            |a| format!("agent: {}", a.title),
        );
    let waiting = app.permissions.len() - 1;
    // Only as tall as the request needs: two rows of chrome around the text, plus the rest.
    let width = (area.width * 68 / 100).max(52).min(area.width);
    let text_rows = Paragraph::new(req.input_summary.as_str())
        .wrap(Wrap { trim: false })
        .line_count(width.saturating_sub(4).max(1)) as u16;
    let height = text_rows.clamp(1, 14).saturating_add(8).min(area.height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let outer = Block::default()
        .title(if waiting > 0 {
            format!(" {} asks ({from}) · {waiting} more waiting ", req.provider)
        } else {
            format!(" {} asks ({from}) ", req.provider)
        })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(AMBER));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(inner);

    let header = Line::from(vec![
        Span::styled("  Tool: ", Style::default().fg(FAINT)),
        Span::styled(
            req.tool_name.clone(),
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), sections[0]);

    let body = Paragraph::new(req.input_summary.clone())
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(" Action Details ")
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(FAINT)),
        );
    frame.render_widget(body, sections[1]);

    let hint = Line::from(vec![
        Span::styled(
            "  [y] ",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Allow once   "),
        Span::styled(
            "[a] ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Allow for session   "),
        Span::styled(
            "[n / Esc] ",
            Style::default().fg(RED).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Deny"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);
}

fn render_config_editor_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect_clamped(86, 86, 60, 18, area);
    app.regions.config_editor_modal = popup;
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(PANEL).fg(TEXT)),
        popup,
    );

    let dirty_mark = if app.config_editor.dirty {
        " [modified]"
    } else {
        ""
    };
    let path_str = app.config_editor.path.display().to_string();
    let title = format!(
        " Config Editor — {}{} ",
        truncate_str(&path_str, (popup.width as usize).saturating_sub(32).max(16)),
        dirty_mark
    );
    let outer = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    if inner.height < 4 || inner.width < 12 {
        return;
    }

    let err_h = if app.config_editor.error.is_some() {
        2u16
    } else {
        0u16
    };
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(err_h),
            Constraint::Length(1),
        ])
        .split(inner);

    let editor_area = sections[0];
    let gutter_w = 5u16; // e.g. " 123 "
    let text_w = editor_area.width.saturating_sub(gutter_w).max(4) as usize;
    app.config_editor.buffer.set_width(text_w);

    let rows = app.config_editor.buffer.rows(text_w);
    let (cursor_row, cursor_col) = app.config_editor.buffer.cursor_position(text_w);
    let visible_h = editor_area.height.max(1) as usize;

    // Keep cursor inside visible scroll window
    if cursor_row < app.config_editor.scroll {
        app.config_editor.scroll = cursor_row;
    } else if cursor_row >= app.config_editor.scroll + visible_h {
        app.config_editor.scroll = cursor_row + 1 - visible_h;
    }
    let max_scroll = rows.len().saturating_sub(visible_h);
    app.config_editor.scroll = app.config_editor.scroll.min(max_scroll);

    let full_text = app.config_editor.buffer.text();
    let mut lines: Vec<Line> = Vec::with_capacity(visible_h);
    for (row_idx, &(start, end)) in rows
        .iter()
        .enumerate()
        .skip(app.config_editor.scroll)
        .take(visible_h)
    {
        let slice = &full_text[start..end];
        let is_cursor_row = row_idx == cursor_row;
        let line_num_style = if is_cursor_row {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(FAINT)
        };
        let mut spans = vec![Span::styled(
            format!("{:>3} │", row_idx + 1),
            line_num_style,
        )];
        spans.extend(style_toml_slice(slice));
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), editor_area);

    if let Some(ref err) = app.config_editor.error {
        let err_line = Line::from(vec![
            Span::styled(
                " TOML ERROR: ",
                Style::default()
                    .bg(RED)
                    .fg(TEXT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {err}"), Style::default().fg(RED)),
        ]);
        frame.render_widget(
            Paragraph::new(err_line).wrap(Wrap { trim: false }),
            sections[1],
        );
    }

    let hint = Line::from(vec![
        Span::styled(
            " [Ctrl+S] ",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Save & Reload  "),
        Span::styled(
            "[Ctrl+E] ",
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ),
        Span::raw("Open in $EDITOR  "),
        Span::styled("[PgUp/PgDn] ", Style::default().fg(ACCENT)),
        Span::raw("Scroll  "),
        Span::styled("[Esc] ", Style::default().fg(RED)),
        Span::raw("Cancel  "),
        Span::styled(
            format!("Ln {}, Col {}", cursor_row + 1, cursor_col + 1),
            Style::default().fg(FAINT),
        ),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);

    let cx =
        (editor_area.x + gutter_w + cursor_col as u16).min(editor_area.right().saturating_sub(1));
    let cy = (editor_area.y + (cursor_row - app.config_editor.scroll) as u16)
        .min(editor_area.bottom().saturating_sub(1));
    frame.set_cursor_position((cx, cy));
}

fn style_toml_slice(slice: &str) -> Vec<Span<'static>> {
    let trimmed = slice.trim_start();
    if trimmed.starts_with('#') {
        return vec![Span::styled(slice.to_string(), Style::default().fg(FAINT))];
    }
    if trimmed.starts_with('[') {
        return vec![Span::styled(
            slice.to_string(),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )];
    }
    if let Some(eq_idx) = slice.find('=') {
        let (key, rest) = slice.split_at(eq_idx);
        return vec![
            Span::styled(key.to_string(), Style::default().fg(AMBER)),
            Span::styled(rest.to_string(), Style::default().fg(TEXT)),
        ];
    }
    vec![Span::raw(slice.to_string())]
}

fn centered_rect_clamped(percent_x: u16, percent_y: u16, min_w: u16, min_h: u16, r: Rect) -> Rect {
    let w = (((r.width as u32 * percent_x as u32) / 100) as u16)
        .max(min_w)
        .min(r.width.saturating_sub(2).max(1));
    let h = (((r.height as u32 * percent_y as u32) / 100) as u16)
        .max(min_h)
        .min(r.height.saturating_sub(2).max(1));
    let x = r.x + r.width.saturating_sub(w) / 2;
    let y = r.y + r.height.saturating_sub(h) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::setup::inspect_providers;
    use crate::storage::Storage;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::path::PathBuf;

    #[test]
    fn body_widths_always_sum_to_total_and_respect_minimums() {
        for total in [50, 70, 84, 100, 140, 220] {
            for (lp, rp) in [(12, 15), (22, 30), (45, 50)] {
                let (l, c, r) = compute_body_widths(total, true, true, lp, rp);
                assert_eq!(l + c + r, total, "total={total} lp={lp} rp={rp}");
                assert!(c >= 36 || total < 36);
            }
        }
    }

    #[test]
    fn renders_dashboard_across_sizes_and_modals_without_panics() {
        let db = Storage::open_in_memory().unwrap();
        let cfg = Config::default();
        let session = db
            .create_session("Default", "/tmp/kern", PermissionMode::Code)
            .unwrap();
        let infos = inspect_providers(&cfg);
        let mut app = AppState::new(
            PathBuf::from("/tmp/kern"),
            cfg,
            vec![session.clone()],
            session,
            vec![],
            0.0,
            infos,
            false,
        );

        for (w, h) in [(160, 45), (100, 30), (70, 20)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| render(f, &mut app)).unwrap();
            app.mode_picker.open = true;
            terminal.draw(|f| render(f, &mut app)).unwrap();
            app.mode_picker.open = false;
            app.diff_zoomed = true;
            terminal.draw(|f| render(f, &mut app)).unwrap();
            app.diff_zoomed = false;
            app.config_editor = crate::app::state::ConfigEditorState::open_from_config(&app.config);
            terminal.draw(|f| render(f, &mut app)).unwrap();
            app.config_editor.open = false;
            app.setup_wizard.open = true;
            for step in 0..3 {
                app.setup_wizard.step = step;
                terminal.draw(|f| render(f, &mut app)).unwrap();
            }
            app.setup_wizard.open = false;
        }
    }

    #[test]
    fn the_question_picker_shows_the_highlighted_options_at_every_size() {
        use crate::app::state::{PendingQuestion, QuestionSource};
        use crate::providers::{AgentOption, AgentQuestion};

        let db = Storage::open_in_memory().unwrap();
        let cfg = Config::default();
        let session = db
            .create_session("Default", "/tmp/kern", PermissionMode::Code)
            .unwrap();
        let infos = inspect_providers(&cfg);
        let mut app = AppState::new(
            PathBuf::from("/tmp/kern"),
            cfg,
            vec![session.clone()],
            session,
            vec![],
            0.0,
            infos,
            false,
        );
        let options: Vec<AgentOption> = (1..=12)
            .map(|n| AgentOption {
                label: format!("Option number {n}"),
                description: "a longer description".to_string(),
            })
            .collect();
        app.questions.push_back(PendingQuestion::new(
            QuestionSource::PostTurn {
                target: crate::config::ModelTarget::new(
                    "agy",
                    "m",
                    crate::config::EffortLevel::Low,
                ),
            },
            "agy".to_string(),
            vec![AgentQuestion {
                header: "Plan".to_string(),
                question: "Which approach should we take for the cache?".to_string(),
                options,
                multi_select: false,
            }],
        ));

        for (w, h) in [(160, 45), (100, 30), (70, 20)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            for cursor in [0usize, 11] {
                app.questions.front_mut().unwrap().cursor = cursor;
                terminal.draw(|f| render(f, &mut app)).unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(
                    text.contains("Which approach"),
                    "{w}x{h}: the question shows"
                );
                let wanted = format!("Option number {}", cursor + 1);
                assert!(
                    text.contains(&wanted),
                    "{w}x{h}: highlighted {wanted} shows"
                );
            }
        }
    }
}
