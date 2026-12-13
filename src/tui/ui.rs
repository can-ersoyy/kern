use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;

use crate::config::{PermissionMode, RoutingMode};
use crate::git::{DiffLineKind, FileStatus};
use crate::orchestrator::executor::WorkerState;
use crate::orchestrator::router::RouteDecision;
use crate::setup::format_setup_guide;
use crate::tui::state::{AppState, AutocompleteKind, ChatEntryKind, DividerDrag, FocusPane};

pub fn render(frame: &mut Frame, app: &mut AppState) {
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

    if app.pending_permission.is_some() {
        render_permission_modal(frame, frame.area(), app);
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
            let right_w =
                (((total_w as u32 * rp as u32) / 100) as u16).clamp(MIN_RIGHT, max_right);
            (0, total_w.saturating_sub(right_w), right_w)
        }
        (false, false) => (0, total_w, 0),
    }
}

fn pane_border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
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

fn render_top_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    let wide = area.width >= 112;
    let mode_color = match app.permission_mode {
        PermissionMode::Ask => Color::Blue,
        PermissionMode::Code => Color::Yellow,
        PermissionMode::Yolo => Color::Red,
    };
    let ws_raw = app
        .workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let ws_name = truncate_str(ws_raw, if wide { 18 } else { 10 });

    let (routing_badge, routing_color) = match app.config.routing_mode {
        RoutingMode::Multi => (" MULTI ", Color::Green),
        RoutingMode::Council => (" COUNCIL ", Color::Cyan),
        RoutingMode::Pipeline => (" PIPELINE ", Color::Yellow),
        RoutingMode::Single => (" SINGLE ", Color::Magenta),
    };

    let tier_label = match app.config.tier {
        Some(ref t) => format!(" TIER:{} ", t.to_uppercase()),
        None => String::new(),
    };

    let perm_text = if wide {
        format!(" {} ", app.permission_mode.label())
    } else {
        format!(" {} ", app.permission_mode.short_label())
    };

    let route_raw = if app.config.routing_mode == RoutingMode::Single {
        app.config
            .scoped(&app.discovered_models)
            .map_or_else(|_| "none".to_string(), |c| c.single_target.display_id())
    } else if let Some(ref ov) = app.manual_override {
        format!("manual:{}", ov.display_id())
    } else {
        app.last_routed_label.clone()
    };

    let status_span = if app.busy {
        Span::styled(
            format!(" [RUN {}] ", app.active_worker_count().max(1)),
            Style::default()
                .bg(Color::Yellow)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" [IDLE] ", Style::default().fg(Color::DarkGray))
    };

    let cost_span = Span::styled(
        format!(" ${:.4} ", app.session_cost_usd),
        Style::default().fg(Color::Gray),
    );

    let mouse_span = if app.mouse_capture {
        None
    } else {
        Some(Span::styled(
            " SELECT(F3) ",
            Style::default()
                .bg(Color::Yellow)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ))
    };

    let mut left_spans = vec![
        Span::styled(
            " KERN ",
            Style::default()
                .bg(Color::Cyan)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {ws_name} ")),
        Span::styled(
            routing_badge,
            Style::default()
                .bg(routing_color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if !tier_label.is_empty() {
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            tier_label,
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    }
    left_spans.push(Span::raw(" "));
    left_spans.push(Span::styled(
        perm_text,
        Style::default()
            .bg(mode_color)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD),
    ));

    let mut right_spans = Vec::new();
    if let Some(ms) = mouse_span {
        right_spans.push(ms);
    }
    right_spans.push(cost_span);
    right_spans.push(status_span);

    let left_used: usize = left_spans.iter().map(Span::width).sum();
    let right_used: usize = right_spans.iter().map(Span::width).sum();
    let avail_for_target = (area.width as usize).saturating_sub(left_used + right_used + 4);

    if avail_for_target >= 8 {
        let route_display = truncate_str(&route_raw, avail_for_target.saturating_sub(2));
        left_spans.push(Span::raw("  "));
        left_spans.push(Span::styled(route_display, Style::default().fg(Color::Green)));
    }

    let final_left: usize = left_spans.iter().map(Span::width).sum();
    let pad = (area.width as usize).saturating_sub(final_left + right_used);
    if pad > 0 {
        left_spans.push(Span::raw(" ".repeat(pad)));
    }
    left_spans.extend(right_spans);

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(Style::default().bg(Color::Rgb(22, 24, 32))),
        area,
    );
}

fn render_left_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Left;
    // Dynamically size Sessions to fit actual sessions while leaving plenty of room for Quotas.
    let desired_sessions_h = (app.sessions.len().clamp(2, 10) + 2) as u16;
    let max_sessions_h = ((area.height as u32 * 45) / 100).max(4) as u16;
    let sessions_h = desired_sessions_h.min(max_sessions_h).min(area.height.saturating_sub(4));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(sessions_h), Constraint::Min(4)])
        .split(area);
    app.regions.sessions_pane = chunks[0];
    app.regions.quotas_pane = chunks[1];

    // Top: Sessions (scrollable + width-aware truncation)
    let sess_inner_w = chunks[0].width.saturating_sub(2) as usize;
    let sess_visible_rows = chunks[0].height.saturating_sub(2).max(1) as usize;
    let sel = app
        .active_session_idx
        .min(app.sessions.len().saturating_sub(1));
    let start_idx = sel.saturating_sub(sess_visible_rows / 2);

    let session_items: Vec<ListItem> = app
        .sessions
        .iter()
        .enumerate()
        .skip(start_idx)
        .take(sess_visible_rows)
        .map(|(i, s)| {
            let active = s.id == app.active_session_id;
            let selected = i == sel;
            let confirming_del = app.confirm_delete_session_id.as_deref() == Some(s.id.as_str());
            let prefix = if confirming_del {
                "× "
            } else if active {
                "● "
            } else {
                "  "
            };
            let title = truncate_str(&s.title, sess_inner_w.saturating_sub(2));
            let style = if confirming_del {
                Style::default()
                    .bg(Color::Red)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if selected && focused {
                Style::default()
                    .bg(Color::DarkGray)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if active {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            ListItem::new(Line::from(Span::styled(format!("{prefix}{title}"), style)))
        })
        .collect();

    let sessions_title = if app.confirm_delete_session_id.is_some() {
        " Press d again to DELETE "
    } else if focused {
        " Sessions (Enter|d:del) "
    } else {
        " Sessions "
    };
    let sessions_widget = List::new(session_items).block(
        Block::default()
            .title(sessions_title)
            .borders(Borders::ALL)
            .border_style(pane_border_style(focused)),
    );
    frame.render_widget(sessions_widget, chunks[0]);

    // Bottom: Provider Quotas & Costs (tier-aware + width-aware progress bar)
    let quotas_inner_w = chunks[1].width.saturating_sub(2) as usize;
    let bar_w = quotas_inner_w.saturating_sub(10).clamp(6, 18);

    let scoped_cfg = app.config.scoped(&app.discovered_models).ok();
    let mut lines: Vec<Line> = Vec::new();
    if let Some(ref tier_name) = app.config.tier {
        lines.push(Line::from(vec![
            Span::styled("Tier: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                tier_name.to_uppercase(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" (F4)", Style::default().fg(Color::DarkGray)),
        ]));
    }

    if app.quotas.is_empty() {
        lines.push(Line::from(Span::styled(
            "Probing limits...",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for q in &app.quotas {
            let excluded_by_tier = app.config.tier.is_some()
                && scoped_cfg.as_ref().is_some_and(|sc| {
                    !sc.tiers.medium.iter().any(|t| t.provider == q.provider)
                });
            let (badge, badge_style) = if !q.installed {
                ("MISS", Style::default().fg(Color::Red))
            } else if excluded_by_tier {
                ("TIER", Style::default().fg(Color::DarkGray))
            } else if q.cooldown.is_some() {
                ("COOL", Style::default().fg(Color::Yellow))
            } else if q.eligible {
                ("OK", Style::default().fg(Color::Green))
            } else {
                ("LOW", Style::default().fg(Color::Yellow))
            };

            let summary = if excluded_by_tier {
                "outside tier".to_string()
            } else {
                q.compact_summary()
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{:<8} ", q.provider),
                    Style::default()
                        .fg(if excluded_by_tier {
                            Color::DarkGray
                        } else {
                            Color::White
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("[{badge}] "), badge_style),
                Span::styled(summary, Style::default().fg(Color::Gray)),
            ]));

            if !excluded_by_tier {
                if let Some(frac) = q.effective_remaining {
                    lines.push(render_ascii_bar(frac, bar_w));
                }
                for b in q.buckets.iter().take(2) {
                    lines.push(Line::from(Span::styled(
                        format!("  {}: {:.0}%", b.label, b.remaining_fraction * 100.0),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            if q.today_cost_usd > 0.0 || q.today_tokens > 0 {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  ${:.3} ({}k tok)",
                        q.today_cost_usd,
                        q.today_tokens / 1000
                    ),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(""));
        }
    }

    let quotas_widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(" Limits & Cost ")
                .borders(Borders::ALL)
                .border_style(pane_border_style(focused)),
        );
    frame.render_widget(quotas_widget, chunks[1]);
}

fn render_ascii_bar(fraction: f64, width: usize) -> Line<'static> {
    let clamped = fraction.clamp(0.0, 1.0);
    let filled = ((clamped * width as f64).round() as usize).min(width);
    let empty = width - filled;
    let color = if clamped > 0.4 {
        Color::Green
    } else if clamped > 0.15 {
        Color::Yellow
    } else {
        Color::Red
    };
    Line::from(vec![
        Span::raw(" ["),
        Span::styled("█".repeat(filled), Style::default().fg(color)),
        Span::styled("░".repeat(empty), Style::default().fg(Color::DarkGray)),
        Span::raw(format!("]{:>3.0}%", clamped * 100.0)),
    ])
}

fn render_center_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Center;
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    app.input.set_width(inner_width);
    let input_rows = app.input.rows(inner_width);
    let visual_input_lines = input_rows.len();
    let max_input_lines = (area.height.saturating_sub(8) as usize).clamp(1, 8);
    let visible_input_lines = visual_input_lines.clamp(1, max_input_lines) as u16;
    let input_height = visible_input_lines + 2;
    let queue_height = if app.queued_prompts.is_empty() { 0 } else { 1 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(4),
            Constraint::Length(queue_height),
            Constraint::Length(input_height),
        ])
        .split(area);
    app.regions.chat_pane = chunks[0];
    app.regions.input_pane = chunks[2];

    let mut lines: Vec<Line> = Vec::new();
    for entry in &app.entries {
        match &entry.kind {
            ChatEntryKind::User => {
                lines.push(Line::from(Span::styled(
                    "you>",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
                for l in entry.text.lines() {
                    lines.push(Line::from(Span::raw(format!("  {l}"))));
                }
                lines.push(Line::from(""));
            }
            ChatEntryKind::Assistant {
                provider,
                model,
                usage,
            } => {
                let mut spans = vec![Span::styled(
                    format!("{provider}:{model}>"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )];
                if let Some(u) = usage {
                    if u.total_tokens() > 0 || u.cost_usd > 0.0 {
                        spans.push(Span::styled(
                            format!("  ({} tok, ${:.4})", u.total_tokens(), u.cost_usd),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
                lines.push(Line::from(spans));
                for l in entry.text.lines() {
                    lines.push(Line::from(Span::raw(format!("  {l}"))));
                }
                lines.push(Line::from(""));
            }
            ChatEntryKind::Tool { name } => {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  [tool:{name}] "),
                        Style::default().fg(Color::Magenta),
                    ),
                    Span::styled(entry.text.clone(), Style::default().fg(Color::DarkGray)),
                ]));
            }
            ChatEntryKind::System => {
                for l in entry.text.lines() {
                    lines.push(Line::from(Span::styled(
                        l.to_string(),
                        Style::default().fg(Color::Yellow),
                    )));
                }
                lines.push(Line::from(""));
            }
            ChatEntryKind::Error => {
                lines.push(Line::from(Span::styled(
                    format!("error: {}", entry.text),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(""));
            }
        }
    }

    // Per-worker live stream cards
    if !app.live_streams.is_empty() {
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame_ch = SPINNER[app.spinner_frame % SPINNER.len()];
        let elapsed = app
            .busy_started_at
            .map(|t| format!(" {:.1}s", t.elapsed().as_secs_f32()))
            .unwrap_or_default();

        for ws in &app.live_streams {
            let pcolor = match ws.provider.as_str() {
                "claude" => Color::Magenta,
                "agy" => Color::Cyan,
                "opencode" => Color::Green,
                _ => Color::Yellow,
            };
            let status_tag = match ws.state {
                WorkerState::Queued => "queued".to_string(),
                WorkerState::Running if !ws.text.is_empty() => {
                    format!("{frame_ch} streaming{elapsed}")
                }
                WorkerState::Running if ws.thinking_chars > 0 => {
                    format!("{frame_ch} thinking ({} chars){elapsed}", ws.thinking_chars)
                }
                WorkerState::Running => format!("{frame_ch} waiting{elapsed}"),
                WorkerState::Done => ws
                    .detail
                    .as_deref()
                    .map(|d| format!("done {d}"))
                    .unwrap_or_else(|| "done".to_string()),
                WorkerState::Failed => ws
                    .detail
                    .as_deref()
                    .map(|d| format!("failed: {d}"))
                    .unwrap_or_else(|| "failed".to_string()),
            };

            lines.push(Line::from(vec![
                Span::styled(
                    format!("┌─ {} ({}:{}) ", ws.title, ws.provider, ws.model),
                    Style::default().fg(pcolor).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("[{status_tag}]"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));

            if !ws.text.is_empty() {
                let raw_lines: Vec<&str> = ws.text.split('\n').collect();
                let last_idx = raw_lines.len().saturating_sub(1);
                for (i, l) in raw_lines.into_iter().enumerate() {
                    if i == last_idx && ws.state == WorkerState::Running {
                        lines.push(Line::from(vec![
                            Span::styled("│ ", Style::default().fg(pcolor)),
                            Span::raw(l.to_string()),
                            Span::styled("▌", Style::default().fg(pcolor)),
                        ]));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled("│ ", Style::default().fg(pcolor)),
                            Span::raw(l.to_string()),
                        ]));
                    }
                }
            } else if ws.state == WorkerState::Running {
                lines.push(Line::from(vec![
                    Span::styled("│ ", Style::default().fg(pcolor)),
                    Span::styled("...", Style::default().fg(Color::DarkGray)),
                ]));
            }
            lines.push(Line::from(Span::styled("└─", Style::default().fg(pcolor))));
        }
    } else if app.busy {
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        let frame_ch = SPINNER[app.spinner_frame % SPINNER.len()];
        let elapsed = app
            .busy_started_at
            .map(|t| format!("{:.1}s", t.elapsed().as_secs_f32()))
            .unwrap_or_else(|| "0.0s".to_string());
        lines.push(Line::from(Span::styled(
            format!("  {frame_ch} [router] routing prompt... ({elapsed})"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
    }

    let inner_height = chunks[0].height.saturating_sub(2) as usize;
    let chat_border = if app.dragging_divider.is_some() {
        Style::default().fg(Color::Yellow)
    } else {
        pane_border_style(focused)
    };
    let chat_block = Block::default()
        .title(if app.auto_scroll_chat {
            " Stream "
        } else {
            " Stream (scrolled — End for live) "
        })
        .borders(Borders::ALL)
        .border_style(chat_border);

    let chat_inner_w = chunks[0].width.saturating_sub(2).max(1) as usize;
    let visual_lines = count_wrapped_lines(&lines, chat_inner_w);
    let chat_paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max_scroll = visual_lines.saturating_sub(inner_height).min(u16::MAX as usize) as u16;
    app.chat_max_scroll = max_scroll;
    if app.auto_scroll_chat {
        app.chat_scroll = max_scroll;
    } else if app.chat_scroll >= max_scroll {
        app.chat_scroll = max_scroll;
        app.auto_scroll_chat = true;
    }

    let chat_widget = chat_paragraph
        .scroll((app.chat_scroll, 0))
        .block(chat_block);
    frame.render_widget(chat_widget, chunks[0]);

    if !app.queued_prompts.is_empty() {
        let next_preview: String = app
            .queued_prompts
            .front()
            .map(|s| {
                truncate_str(
                    &s.replace('\n', " "),
                    area.width.saturating_sub(36) as usize,
                )
            })
            .unwrap_or_default();
        let q_line = Line::from(vec![
            Span::styled(
                format!(" QUEUED ({}) ", app.queued_prompts.len()),
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" {next_preview}  ")),
            Span::styled("[Esc:stop | /clear-queue]", Style::default().fg(Color::DarkGray)),
        ]);
        frame.render_widget(Paragraph::new(q_line), chunks[1]);
    }

    // Auto-resizing multiline prompt input box
    let input_title = if app.busy {
        " Running — Enter: queue | Esc: stop "
    } else if chunks[2].width >= 66 {
        " Prompt (Enter: send | Shift+Enter/Ctrl+J: newline | ↑/↓: history | F2: Mode) "
    } else {
        " Prompt (Enter: send | F2: Mode | F4: Tier) "
    };
    let input_lines: Vec<Line> = input_rows
        .iter()
        .map(|&(start, end)| Line::raw(app.input.text()[start..end].to_string()))
        .collect();
    let (cursor_row, cursor_col) = app.input.cursor_position(inner_width);
    let input_scroll = (cursor_row + 1).saturating_sub(visible_input_lines as usize);
    let input_widget = Paragraph::new(input_lines)
        .scroll((input_scroll as u16, 0))
        .block(
            Block::default()
                .title(input_title)
                .borders(Borders::ALL)
                .border_style(if focused {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                }),
        );
    frame.render_widget(input_widget, chunks[2]);

    let modal_open = app.pending_permission.is_some()
        || app.setup_wizard.open
        || app.config_editor.open
        || app.mode_picker.open
        || app.pending_plan.is_some()
        || app.diff_zoomed;
    if focused && !modal_open {
        if let Some(ref ac) = app.autocomplete {
            render_autocomplete_popup(frame, chunks[2], ac);
        }
        let cx = (chunks[2].x + 1 + cursor_col as u16).min(chunks[2].right().saturating_sub(2));
        let cy = (chunks[2].y + 1 + (cursor_row - input_scroll) as u16)
            .min(chunks[2].bottom().saturating_sub(2));
        frame.set_cursor_position((cx, cy));
    }
}

fn render_autocomplete_popup(
    frame: &mut Frame,
    input_area: Rect,
    ac: &crate::tui::state::AutocompleteState,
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

    let title = match ac.kind {
        AutocompleteKind::SlashCommand => " Commands (↑/↓ | Tab/Enter: insert | Esc: close) ",
        AutocompleteKind::FileMention => " Workspace Files (↑/↓ | Tab/Enter: insert | Esc: close) ",
    };
    let inner_w = popup.width.saturating_sub(2) as usize;
    let items: Vec<ListItem> = ac
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let selected = i == ac.selected_idx;
            let bg = if selected {
                Style::default()
                    .bg(Color::Rgb(40, 48, 66))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let prefix = if selected { "▶ " } else { "  " };
            if item.description.is_empty() {
                ListItem::new(Line::from(vec![
                    Span::styled(prefix, bg.fg(Color::Cyan)),
                    Span::styled(
                        truncate_str(&item.label, inner_w.saturating_sub(2)),
                        bg.fg(if selected { Color::White } else { Color::Green }),
                    ),
                ]))
            } else {
                let cmd_col = format!("{:<12} ", item.label);
                let desc_budget = inner_w.saturating_sub(2 + cmd_col.len());
                ListItem::new(Line::from(vec![
                    Span::styled(prefix, bg.fg(Color::Cyan)),
                    Span::styled(cmd_col, bg.fg(Color::Yellow)),
                    Span::styled(
                        truncate_str(&item.description, desc_budget),
                        bg.fg(if selected { Color::White } else { Color::Gray }),
                    ),
                ]))
            }
        })
        .collect();

    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        popup,
    );
}

fn render_right_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Right;
    // Dynamically collapse Workers to 3 lines when idle so Git Diff gets maximum height!
    let workers_h = if app.workers.is_empty() {
        3u16
    } else {
        let desired = (app.workers.len().clamp(1, 6) + 2) as u16;
        let max_h = ((area.height as u32 * 35) / 100).max(4) as u16;
        desired.min(max_h)
    };
    let workers_h = workers_h.min(area.height.saturating_sub(5).max(3));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(workers_h), Constraint::Min(5)])
        .split(area);
    app.regions.workers_pane = chunks[0];
    app.regions.diff_pane = chunks[1];

    // Top: Workers / Subtask Activity
    let worker_items: Vec<ListItem> = if app.workers.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "Idle — no active workers",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        app.workers
            .iter()
            .map(|w| {
                let (badge, color) = match w.state {
                    WorkerState::Queued => ("WAIT", Color::DarkGray),
                    WorkerState::Running => ("RUN ", Color::Yellow),
                    WorkerState::Done => ("DONE", Color::Green),
                    WorkerState::Failed => ("FAIL", Color::Red),
                };
                let rw = if w.read_only { "R" } else { "W" };
                let detail = w
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("[{badge}] "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("[{rw}] "), Style::default().fg(Color::Cyan)),
                    Span::raw(format!("{} ", w.title)),
                    Span::styled(
                        format!("{}:{}{}", w.provider, w.model, detail),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]))
            })
            .collect()
    };

    let workers_widget = List::new(worker_items).block(
        Block::default()
            .title(" Workers ")
            .borders(Borders::ALL)
            .border_style(pane_border_style(focused)),
    );
    frame.render_widget(workers_widget, chunks[0]);

    // Bottom: Interactive Git Diff viewer
    render_diff_viewer(frame, chunks[1], app, focused, false);
}

fn render_diff_zoom_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect_clamped(90, 88, 60, 18, area);
    app.regions.diff_zoom_modal = popup;
    frame.render_widget(Clear, popup);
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
    if app.git.files.is_empty() {
        app.diff_file_cursor = 0;
        app.diff_selected_file = None;
    } else {
        app.diff_file_cursor = app.diff_file_cursor.min(app.git.files.len() - 1);
        if let Some(idx) = app.diff_selected_file {
            if idx >= app.git.files.len() {
                app.diff_selected_file = None;
            }
        }
    }

    let branch_tag = if app.git.branch.is_empty() {
        String::new()
    } else {
        format!(" [{}]", app.git.branch)
    };
    let zoom_hint = if zoomed { "Esc/z:Close" } else { "z:Zoom" };

    let title = match app.diff_selected_file {
        None => format!(
            " Git{branch_tag} ({}) | {zoom_hint} ",
            app.git.stat_summary
        ),
        Some(idx) => {
            let f = &app.git.files[idx];
            let wrap_tag = if app.diff_wrap { "wrap" } else { "pan" };
            format!(
                " [{}] {} (+{} -{}) | {wrap_tag} | {zoom_hint} ",
                f.status.badge(),
                truncate_str(&f.path, (area.width as usize).saturating_sub(32).max(10)),
                f.additions,
                f.deletions
            )
        }
    };

    let outer = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(if zoomed {
            Style::default().fg(Color::Cyan)
        } else {
            pane_border_style(focused)
        });
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if !app.git.is_repo {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Not a git repository",
                Style::default().fg(Color::DarkGray),
            )),
            inner,
        );
        return;
    }

    if app.git.files.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "Working tree clean — press 'r' to refresh",
                Style::default().fg(Color::DarkGray),
            )),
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
            .git
            .files
            .iter()
            .enumerate()
            .skip(start_row)
            .take(visible_rows)
        {
            let selected = i == sel;
            let bg = if selected {
                Style::default()
                    .bg(Color::Rgb(40, 48, 66))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let status_color = match f.status {
                FileStatus::Added | FileStatus::Untracked => Color::Green,
                FileStatus::Deleted => Color::Red,
                FileStatus::Modified => Color::Yellow,
                FileStatus::Renamed => Color::Cyan,
            };
            let marker = if selected { "▶ " } else { "  " };
            let add_str = format!(" +{}", f.additions);
            let del_str = format!(" -{}", f.deletions);
            let budget = inner_w.saturating_sub(marker.len() + 4 + add_str.len() + del_str.len());
            let path_disp = truncate_str(&f.path, budget);
            let pad = budget.saturating_sub(path_disp.chars().count());

            items.push(ListItem::new(Line::from(vec![
                Span::styled(marker, bg.fg(Color::Cyan)),
                Span::styled(format!("[{}] ", f.status.badge()), bg.fg(status_color)),
                Span::styled(
                    path_disp,
                    bg.fg(if selected { Color::White } else { Color::Gray }),
                ),
                Span::styled(" ".repeat(pad), bg),
                Span::styled(add_str, bg.fg(Color::Green)),
                Span::styled(del_str, bg.fg(Color::Red)),
            ])));
        }
        frame.render_widget(List::new(items), sections[0]);

        if hint_h > 0 {
            let hint = " Enter/Click: open diff | ↑/↓: select | r: refresh | z: zoom";
            frame.render_widget(
                Paragraph::new(truncate_str(hint, inner_w))
                    .style(Style::default().fg(Color::DarkGray)),
                sections[1],
            );
        }
        return;
    }

    // View 2: Single-file Diff view with clickable "← Back to files" header
    let file_idx = app.diff_selected_file.unwrap();
    let total_files = app.git.files.len();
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
                .bg(Color::Rgb(40, 48, 66))
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  ({}/{})  [/]: prev/next", file_idx + 1, total_files),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    let header_lines = vec![
        back_line,
        Line::from(Span::styled(
            "─".repeat(inner_w),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    frame.render_widget(Paragraph::new(header_lines), sections[0]);

    let source_lines = app.git.lines_for(Some(file_idx));
    let styled_lines: Vec<Line> = source_lines
        .iter()
        .map(|dl| {
            let style = match dl.kind {
                DiffLineKind::FileHeader => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
                DiffLineKind::HunkHeader => Style::default().fg(Color::Cyan),
                DiffLineKind::Added => Style::default().fg(Color::Green),
                DiffLineKind::Removed => Style::default().fg(Color::Red),
                DiffLineKind::Meta => Style::default().fg(Color::Magenta),
                DiffLineKind::Context => Style::default().fg(Color::Gray),
            };
            Line::from(Span::styled(dl.text.clone(), style))
        })
        .collect();

    let diff_view_h = sections[1].height as usize;
    let diff_view_w = sections[1].width.max(1) as usize;

    let (diff_widget, total_visual_lines) = if app.diff_wrap {
        let count = count_wrapped_lines(&styled_lines, diff_view_w);
        let p = Paragraph::new(styled_lines).wrap(Wrap { trim: false });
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
        let hint =
            format!(" {pos} | Bksp/Esc:files | [/]:prev/next | w:wrap | h/l:pan | {zoom_hint}");
        frame.render_widget(
            Paragraph::new(truncate_str(&hint, sections[2].width as usize))
                .style(Style::default().fg(Color::DarkGray)),
            sections[2],
        );
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &AppState) {
    let drag_hint = match app.dragging_divider {
        Some(DividerDrag::LeftCenter) => " [Resizing Left|Center] ",
        Some(DividerDrag::CenterRight) => " [Resizing Center|Right] ",
        None => "",
    };
    let text = format!(
        " Focus: {} (Tab/Click) |{drag_hint} {} ",
        app.focus.label(),
        app.status_message
    );
    frame.render_widget(
        Paragraph::new(truncate_str(&text, area.width as usize)).style(
            Style::default()
                .bg(Color::Rgb(22, 24, 32))
                .fg(Color::DarkGray),
        ),
        area,
    );
}

fn render_consent_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let Some(ref plan) = app.pending_plan else {
        return;
    };
    let popup = centered_rect_clamped(74, 74, 54, 16, area);
    app.regions.consent_modal = popup;
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(" Model Consent Required ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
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
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ))];

    let proposed_label = match &plan.decision {
        RouteDecision::Single {
            effort,
            target,
            reason,
            routed_by,
        } => {
            header_lines.push(Line::from(format!(
                "  Router ({routed_by}): {reason}"
            )));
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
            header_lines.push(Line::from(format!(
                "  Router ({routed_by}): {reason}"
            )));
            for st in subtasks.iter().take(2) {
                let kind = if st.read_only { "PAR-READ" } else { "SEQ-EDIT" };
                header_lines.push(Line::from(Span::styled(
                    format!("    [{kind}] {} -> {}:{}", st.title, st.provider, st.model),
                    Style::default().fg(Color::Gray),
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
                        .bg(Color::Green)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Green)
                },
            ))));
        } else {
            let alt = &plan.alternatives[opt_idx - 1];
            let style = if selected {
                Style::default()
                    .bg(Color::Cyan)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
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
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        sections[1],
    );

    let hint = Line::from(vec![
        Span::styled(
            "  [Enter] ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Run   "),
        Span::styled(
            "[a] ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Always allow   "),
        Span::styled("[↑/↓] ", Style::default().fg(Color::Cyan)),
        Span::raw("Alternative   "),
        Span::styled("[Esc] ", Style::default().fg(Color::Red)),
        Span::raw("Cancel"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);
}

fn render_mode_picker_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect_clamped(68, 76, 56, 20, area);
    app.regions.mode_modal = popup;
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(" Mode, Tier & Model Selector (F2 / Ctrl+O) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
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
        (RoutingMode::Multi, " MULTI ", Color::Green),
        (RoutingMode::Council, " COUNCIL ", Color::Cyan),
        (RoutingMode::Pipeline, " PIPELINE ", Color::Yellow),
        (RoutingMode::Single, " SINGLE ", Color::Magenta),
    ] {
        let style = if app.mode_picker.routing_mode == mode {
            Style::default()
                .bg(color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        routing_spans.push(Span::styled(label, style));
        routing_spans.push(Span::raw("  "));
    }
    frame.render_widget(
        Paragraph::new(Line::from(routing_spans)).block(
            Block::default()
                .title(" Execution Mode ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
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
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        tier_spans.push(Span::styled(label, style));
        tier_spans.push(Span::raw("  "));
    }
    frame.render_widget(
        Paragraph::new(Line::from(tier_spans)).block(
            Block::default()
                .title(" Model Tier (click or F4) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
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
                PermissionMode::Ask => Color::Blue,
                PermissionMode::Code => Color::Yellow,
                PermissionMode::Yolo => Color::Red,
            };
            Style::default()
                .bg(bg)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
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
                .border_style(Style::default().fg(Color::DarkGray)),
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
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        sections[3],
    );

    // 5. Single-CLI target list
    let list_title = match app.mode_picker.routing_mode {
        RoutingMode::Single => " Single-CLI Model (↑/↓ or click to choose) ",
        RoutingMode::Multi => {
            " Auto-routed in MULTI — picking a model below switches to SINGLE "
        }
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
                    .bg(Color::DarkGray)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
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
                .border_style(if app.mode_picker.routing_mode == RoutingMode::Single {
                    Style::default().fg(Color::Magenta)
                } else {
                    Style::default().fg(Color::DarkGray)
                }),
        ),
        sections[4],
    );

    // 6. Footer hint
    let hint = Line::from(vec![
        Span::styled(
            "  [Enter] ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Apply & Save   "),
        Span::styled("[←/→] ", Style::default().fg(Color::Cyan)),
        Span::raw("Mode   "),
        Span::styled("[F4] ", Style::default().fg(Color::Blue)),
        Span::raw("Tier   "),
        Span::styled("[S-Tab] ", Style::default().fg(Color::Yellow)),
        Span::raw("Perms   "),
        Span::styled("[Esc] ", Style::default().fg(Color::Red)),
        Span::raw("Cancel"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[5]);
}

fn render_setup_wizard_modal(frame: &mut Frame, area: Rect, app: &AppState) {
    let popup = centered_rect_clamped(76, 76, 56, 18, area);
    frame.render_widget(Clear, popup);

    let step_title = match app.setup_wizard.step {
        0 => " kern Setup Wizard (1/3) — Provider CLIs ",
        1 => " kern Setup Wizard (2/3) — Default Modes ",
        _ => " kern Setup Wizard (3/3) — Router & Consent ",
    };
    let outer = Block::default()
        .title(step_title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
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
            frame.render_widget(
                Paragraph::new(text).wrap(Wrap { trim: false }),
                sections[0],
            );
            let hint = Line::from(vec![
                Span::styled(
                    "  [Enter / →] ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("Next   "),
                Span::styled("[r] ", Style::default().fg(Color::Cyan)),
                Span::raw("Re-scan CLIs   "),
                Span::styled("[Esc] ", Style::default().fg(Color::DarkGray)),
                Span::raw("Skip for now"),
            ]);
            frame.render_widget(Paragraph::new(hint), sections[1]);
        }
        1 => {
            let mut lines = vec![
                Line::from(Span::styled(
                    "  1. Choose Default Execution Mode (← / →):",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for (mode, desc, color) in [
                (
                    RoutingMode::Multi,
                    "MULTI     — Specialist + quota-balanced routing across all CLIs",
                    Color::Green,
                ),
                (
                    RoutingMode::Council,
                    "COUNCIL   — Run agy + claude + opencode in parallel & synthesize",
                    Color::Cyan,
                ),
                (
                    RoutingMode::Pipeline,
                    "PIPELINE  — Specialist builds -> second provider reviews diff",
                    Color::Yellow,
                ),
                (
                    RoutingMode::Single,
                    "SINGLE    — Direct single-CLI wrapper (zero routing overhead)",
                    Color::Magenta,
                ),
            ] {
                let active = app.setup_wizard.routing_mode == mode;
                let style = if active {
                    Style::default()
                        .bg(color)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                lines.push(Line::from(Span::styled(
                    format!("  {} {desc}", if active { "▶" } else { " " }),
                    style,
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  2. Default Permission Mode (press [p] or Shift+Tab to cycle):",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(vec![
                Span::raw("     Active: "),
                Span::styled(
                    format!(" {} ", app.setup_wizard.permission_mode.label()),
                    Style::default()
                        .bg(Color::Yellow)
                        .fg(Color::Black)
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
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("Next   "),
                Span::styled("[←/→] ", Style::default().fg(Color::Cyan)),
                Span::raw("Execution Mode   "),
                Span::styled("[p] ", Style::default().fg(Color::Yellow)),
                Span::raw("Permissions   "),
                Span::styled("[Backspace] ", Style::default().fg(Color::DarkGray)),
                Span::raw("Back"),
            ]);
            frame.render_widget(Paragraph::new(hint), sections[1]);
        }
        _ => {
            let mut lines = vec![
                Line::from(Span::styled(
                    "  1. Primary LLM Router (↑ / ↓) — remaining candidates become automatic fallbacks:",
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for (idx, cand) in app.setup_wizard.router_candidates.iter().enumerate() {
                let active = idx == app.setup_wizard.selected_router_idx;
                let style = if active {
                    Style::default()
                        .bg(Color::Cyan)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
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
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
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
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("Save & Start kern   "),
                Span::styled("[↑/↓] ", Style::default().fg(Color::Cyan)),
                Span::raw("Primary Router   "),
                Span::styled("[1/2/3] ", Style::default().fg(Color::Yellow)),
                Span::raw("Toggle Consent   "),
                Span::styled("[Backspace] ", Style::default().fg(Color::DarkGray)),
                Span::raw("Back"),
            ]);
            frame.render_widget(Paragraph::new(hint), sections[1]);
        }
    }
}

fn count_wrapped_lines(lines: &[Line], width: usize) -> usize {
    let w = width.max(1);
    let mut total = 0usize;
    for line in lines {
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        if text.is_empty() {
            total += 1;
            continue;
        }
        let mut col = 0usize;
        let mut wrapped = 1usize;
        for word in text.split_inclusive(char::is_whitespace) {
            let word_w = Span::raw(word).width();
            if col > 0 && col + word_w > w {
                wrapped += 1;
                col = 0;
            }
            if word_w > w {
                let extra = word_w.saturating_sub(1) / w;
                wrapped += extra;
                col = word_w % w;
            } else {
                col += word_w;
            }
        }
        total += wrapped;
    }
    total
}

fn render_permission_modal(frame: &mut Frame, area: Rect, app: &AppState) {
    let Some(ref req) = app.pending_permission else {
        return;
    };
    let popup = centered_rect_clamped(68, 48, 52, 12, area);
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(format!(" Tool Permission Request ({}) ", req.provider))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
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
        Span::styled(
            "  Tool: ",
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            req.tool_name.clone(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), sections[0]);

    let body = Paragraph::new(req.input_summary.clone())
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(" Action Details ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    frame.render_widget(body, sections[1]);

    let hint = Line::from(vec![
        Span::styled(
            "  [y / Enter] ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Allow once   "),
        Span::styled(
            "[a] ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Allow for session   "),
        Span::styled(
            "[n / Esc] ",
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Deny"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);
}

fn render_config_editor_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect_clamped(86, 86, 60, 18, area);
    app.regions.config_editor_modal = popup;
    frame.render_widget(Clear, popup);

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
        .border_style(Style::default().fg(Color::Cyan));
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
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let mut spans = vec![Span::styled(format!("{:>3} │", row_idx + 1), line_num_style)];
        spans.extend(style_toml_slice(slice));
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(lines), editor_area);

    if let Some(ref err) = app.config_editor.error {
        let err_line = Line::from(vec![
            Span::styled(
                " TOML ERROR: ",
                Style::default()
                    .bg(Color::Red)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {err}"), Style::default().fg(Color::Red)),
        ]);
        frame.render_widget(
            Paragraph::new(err_line).wrap(Wrap { trim: false }),
            sections[1],
        );
    }

    let hint = Line::from(vec![
        Span::styled(
            " [Ctrl+S] ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Save & Reload  "),
        Span::styled(
            "[Ctrl+E] ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("Open in $EDITOR  "),
        Span::styled("[PgUp/PgDn] ", Style::default().fg(Color::Cyan)),
        Span::raw("Scroll  "),
        Span::styled("[Esc] ", Style::default().fg(Color::Red)),
        Span::raw("Cancel  "),
        Span::styled(
            format!("Ln {}, Col {}", cursor_row + 1, cursor_col + 1),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);

    let cx = (editor_area.x + gutter_w + cursor_col as u16)
        .min(editor_area.right().saturating_sub(1));
    let cy = (editor_area.y + (cursor_row - app.config_editor.scroll) as u16)
        .min(editor_area.bottom().saturating_sub(1));
    frame.set_cursor_position((cx, cy));
}

fn style_toml_slice(slice: &str) -> Vec<Span<'static>> {
    let trimmed = slice.trim_start();
    if trimmed.starts_with('#') {
        return vec![Span::styled(
            slice.to_string(),
            Style::default().fg(Color::DarkGray),
        )];
    }
    if trimmed.starts_with('[') {
        return vec![Span::styled(
            slice.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )];
    }
    if let Some(eq_idx) = slice.find('=') {
        let (key, rest) = slice.split_at(eq_idx);
        return vec![
            Span::styled(key.to_string(), Style::default().fg(Color::Yellow)),
            Span::styled(rest.to_string(), Style::default().fg(Color::White)),
        ];
    }
    vec![Span::raw(slice.to_string())]
}

fn centered_rect_clamped(
    percent_x: u16,
    percent_y: u16,
    min_w: u16,
    min_h: u16,
    r: Rect,
) -> Rect {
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
            app.config_editor = crate::tui::state::ConfigEditorState::open_from_config(&app.config);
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
}
