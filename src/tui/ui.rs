use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui::Frame;

use crate::config::{PermissionMode, RoutingMode};
use crate::git::DiffLineKind;
use crate::orchestrator::executor::WorkerState;
use crate::orchestrator::router::RouteDecision;
use crate::setup::format_setup_guide;
use crate::tui::state::{AppState, ChatEntryKind, DividerDrag, FocusPane};

pub fn render(frame: &mut Frame, app: &mut AppState) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // top status bar
            Constraint::Min(10),   // 3-pane body
            Constraint::Length(1), // footer hint bar
        ])
        .split(frame.area());

    app.regions.top_bar = root[0];
    render_top_bar(frame, root[0], app);

    app.regions.body_area = root[1];
    let left_pct = app.left_pct.clamp(12, 45);
    let right_pct = app.right_pct.clamp(15, 50);
    let center_pct = 100u16.saturating_sub(left_pct + right_pct).max(25);
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(left_pct),
            Constraint::Percentage(center_pct),
            Constraint::Percentage(right_pct),
        ])
        .split(root[1]);
    app.regions.left_pane = body[0];
    app.regions.center_pane = body[1];
    app.regions.right_pane = body[2];

    render_left_pane(frame, body[0], app);
    render_center_pane(frame, body[1], app);
    render_right_pane(frame, body[2], app);
    render_footer(frame, root[2], app);

    if app.setup_wizard.open {
        render_setup_wizard_modal(frame, frame.area(), app);
    } else if app.mode_picker.open {
        render_mode_picker_modal(frame, frame.area(), app);
    } else if app.pending_plan.is_some() {
        render_consent_modal(frame, frame.area(), app);
    }
}

fn pane_border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn render_top_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    let mode_color = match app.permission_mode {
        PermissionMode::Ask => Color::Blue,
        PermissionMode::Code => Color::Yellow,
        PermissionMode::Yolo => Color::Red,
    };
    let ws_name = app
        .workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");

    let (routing_badge, routing_color) = match app.config.routing_mode {
        RoutingMode::Multi => (" MULTI ", Color::Green),
        RoutingMode::Council => (" COUNCIL ", Color::Cyan),
        RoutingMode::Pipeline => (" PIPELINE ", Color::Yellow),
        RoutingMode::Single => (" SINGLE ", Color::Magenta),
    };

    let route_display = if app.config.routing_mode == RoutingMode::Single {
        app.config.single_target.display_id()
    } else if let Some(ref ov) = app.manual_override {
        format!("manual:{}", ov.display_id())
    } else {
        app.last_routed_label.clone()
    };

    let line = Line::from(vec![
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
        Span::raw(" "),
        Span::styled(
            format!(" {} ", app.permission_mode.label()),
            Style::default()
                .bg(mode_color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  target: "),
        Span::styled(route_display, Style::default().fg(Color::Green)),
        Span::raw(format!("  ${:.4}", app.session_cost_usd)),
        Span::raw("  "),
        if app.mouse_capture {
            Span::styled(" MOUSE:ON ", Style::default().fg(Color::DarkGray))
        } else {
            Span::styled(
                " SELECT TEXT (F3) ",
                Style::default()
                    .bg(Color::Yellow)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            )
        },
        if app.busy {
            Span::styled(
                format!("  [RUNNING {}]", app.active_worker_count().max(1)),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled("  [IDLE]", Style::default().fg(Color::DarkGray))
        },
    ]);

    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Rgb(22, 24, 32))),
        area,
    );
}

fn render_left_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Left;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(area);
    app.regions.sessions_pane = chunks[0];
    app.regions.quotas_pane = chunks[1];

    // Top: Sessions
    let session_items: Vec<ListItem> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let active = s.id == app.active_session_id;
            let selected = i == app.active_session_idx;
            let prefix = if active { "● " } else { "  " };
            let title: String = s.title.chars().take(24).collect();
            let style = if selected && focused {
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

    let sessions_title = if focused {
        " Sessions (Enter: open | Del/d: delete) "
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

    // Bottom: Provider Quotas & Costs
    let mut lines: Vec<Line> = Vec::new();
    if app.quotas.is_empty() {
        lines.push(Line::from(Span::styled(
            "Probing provider limits...",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for q in &app.quotas {
            let badge_style = if !q.installed {
                Style::default().fg(Color::Red)
            } else if !q.eligible {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Green)
            };
            let badge = if !q.installed {
                "MISS"
            } else if q.cooldown.is_some() {
                "COOL"
            } else if q.eligible {
                "OK"
            } else {
                "LOW"
            };

            lines.push(Line::from(vec![
                Span::styled(
                    format!("{:<8} ", q.provider),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("[{badge}] "), badge_style),
                Span::styled(q.compact_summary(), Style::default().fg(Color::Gray)),
            ]));

            if let Some(frac) = q.effective_remaining {
                lines.push(render_ascii_bar(frac, 16));
            }
            for b in q.buckets.iter().take(2) {
                lines.push(Line::from(Span::styled(
                    format!("  {}: {:.0}%", b.label, b.remaining_fraction * 100.0),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            if q.today_cost_usd > 0.0 || q.today_tokens > 0 {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  today: ${:.3} ({}k tok)",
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
        Span::raw("  ["),
        Span::styled("█".repeat(filled), Style::default().fg(color)),
        Span::styled("░".repeat(empty), Style::default().fg(Color::DarkGray)),
        Span::raw(format!("] {:>3.0}%", clamped * 100.0)),
    ])
}

fn render_center_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Center;
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let visual_input_lines = compute_wrapped_line_count(&app.input, inner_width);
    let visible_input_lines = visual_input_lines.clamp(1, 8) as u16;
    let input_height = visible_input_lines + 2;
    let queue_height = if app.queued_prompts.is_empty() { 0 } else { 1 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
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
                    Span::styled(format!("  [tool:{name}] "), Style::default().fg(Color::Magenta)),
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

    // Per-worker live stream cards (each parallel provider streams in its own clean block!)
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
            " Stream (scrolled — End/scroll down for live) "
        })
        .borders(Borders::ALL)
        .border_style(chat_border);

    let chat_inner_w = chunks[0].width.saturating_sub(2).max(1) as usize;
    let visual_lines = count_wrapped_lines(&lines, chat_inner_w);
    let max_scroll = visual_lines.saturating_sub(inner_height) as u16;
    app.chat_max_scroll = max_scroll;
    if app.auto_scroll_chat {
        app.chat_scroll = max_scroll;
    } else if app.chat_scroll >= max_scroll {
        app.chat_scroll = max_scroll;
        app.auto_scroll_chat = true;
    }

    let chat_widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.chat_scroll, 0))
        .block(chat_block);
    frame.render_widget(chat_widget, chunks[0]);

    if !app.queued_prompts.is_empty() {
        let next_preview: String = app
            .queued_prompts
            .front()
            .map(|s| s.replace('\n', " ").chars().take(55).collect())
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
            Span::styled("[Esc: stop current | /clear-queue]", Style::default().fg(Color::DarkGray)),
        ]);
        frame.render_widget(Paragraph::new(q_line), chunks[1]);
    }

    // Auto-resizing multiline prompt input box
    let input_title = if app.busy {
        " Running — Enter: queue side message | Esc: stop execution "
    } else {
        " Prompt (Enter: send | Shift+Enter/Ctrl+J: newline | F2: Mode) "
    };
    let input_display = if focused {
        format!("{}▌", app.input)
    } else {
        app.input.clone()
    };
    let input_scroll = visual_input_lines.saturating_sub(visible_input_lines as usize) as u16;
    let input_widget = Paragraph::new(input_display)
        .wrap(Wrap { trim: false })
        .scroll((input_scroll, 0))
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
}

fn count_wrapped_lines(lines: &[Line], width: usize) -> usize {
    let w = width.max(1);
    let mut total = 0usize;
    for line in lines {
        let mut col = 0usize;
        let mut wrapped = 1usize;
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        if text.is_empty() {
            total += 1;
            continue;
        }
        // Word-wrap aware count matching Ratatui's Wrap { trim: false }
        for word in text.split_inclusive(char::is_whitespace) {
            let word_len = word.chars().count();
            if col > 0 && col + word_len > w {
                wrapped += 1;
                col = 0;
            }
            if word_len > w {
                let extra = word_len.saturating_sub(1) / w;
                wrapped += extra;
                col = word_len % w;
            } else {
                col += word_len;
            }
        }
        total += wrapped;
    }
    total
}

fn compute_wrapped_line_count(text: &str, width: usize) -> usize {
    if text.is_empty() {
        return 1;
    }
    let w = width.max(1);
    let mut total = 0usize;
    for raw_line in text.split('\n') {
        let chars = raw_line.chars().count() + 1; // +1 for cursor glyph
        total += chars.div_ceil(w).max(1);
    }
    total.max(1)
}

fn render_right_pane(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let focused = app.focus == FocusPane::Right;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
        .split(area);
    app.regions.workers_pane = chunks[0];
    app.regions.diff_pane = chunks[1];

    // Top: Workers / Subtask Activity
    let worker_items: Vec<ListItem> = if app.workers.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "No active workers",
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

    // Bottom: Live git diff
    let diff_lines: Vec<Line> = if !app.git.is_repo {
        vec![Line::from(Span::styled(
            "Not a git repository",
            Style::default().fg(Color::DarkGray),
        ))]
    } else if app.git.diff_lines.is_empty() {
        vec![Line::from(Span::styled(
            app.git.stat_summary.clone(),
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        app.git
            .diff_lines
            .iter()
            .map(|dl| {
                let style = match dl.kind {
                    DiffLineKind::FileHeader => Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    DiffLineKind::HunkHeader => Style::default().fg(Color::Cyan),
                    DiffLineKind::Added => Style::default().fg(Color::Green),
                    DiffLineKind::Removed => Style::default().fg(Color::Red),
                    DiffLineKind::Context => Style::default().fg(Color::Gray),
                };
                Line::from(Span::styled(dl.text.clone(), style))
            })
            .collect()
    };

    let diff_title = format!(" Git Diff ({}) ", app.git.stat_summary);
    let diff_widget = Paragraph::new(diff_lines)
        .scroll((app.diff_scroll, 0))
        .block(
            Block::default()
                .title(diff_title)
                .borders(Borders::ALL)
                .border_style(pane_border_style(focused)),
        );
    frame.render_widget(diff_widget, chunks[1]);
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
        Paragraph::new(text).style(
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
    let popup = centered_rect(72, 72, area);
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
            Constraint::Length(6), // Reason & proposed summary
            Constraint::Min(6),    // Accept proposed OR pick alternative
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

    let mut items = Vec::with_capacity(1 + plan.alternatives.len());
    let first_selected = plan.selected_option == 0;
    items.push(ListItem::new(Line::from(Span::styled(
        format!("{} {proposed_label}", if first_selected { "▶" } else { " " }),
        if first_selected {
            Style::default()
                .bg(Color::Green)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Green)
        },
    ))));

    for (idx, alt) in plan.alternatives.iter().enumerate() {
        let opt_idx = idx + 1;
        let selected = plan.selected_option == opt_idx;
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
        Span::raw("Run Selected   "),
        Span::styled("[↑/↓] ", Style::default().fg(Color::Cyan)),
        Span::raw("Pick Alternative   "),
        Span::styled("[Esc] ", Style::default().fg(Color::Red)),
        Span::raw("Cancel"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);
}

fn render_mode_picker_modal(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let popup = centered_rect(64, 68, area);
    app.regions.mode_modal = popup;
    frame.render_widget(Clear, popup);

    let outer = Block::default()
        .title(" Mode & Model Selector (F2 / Ctrl+O) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = outer.inner(popup);
    frame.render_widget(outer, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Routing mode toggle (4 modes)
            Constraint::Length(3), // Permission mode toggle
            Constraint::Length(3), // Live type-to-filter box
            Constraint::Min(6),    // Discovered models list
            Constraint::Length(2), // Controls hint
        ])
        .split(inner);
    app.regions.mode_routing_row = sections[0];
    app.regions.mode_perm_row = sections[1];
    app.regions.mode_list_pane = sections[3];

    // 1. Routing mode row (4 modes!)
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

    // 2. Permission mode row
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
            Span::raw("  "),
        ]
    })
    .collect();
    let mut perm_row = vec![Span::raw("  [Shift+Tab]  ")];
    perm_row.extend(perm_spans);
    frame.render_widget(
        Paragraph::new(Line::from(perm_row)).block(
            Block::default()
                .title(" Permission Mode ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        sections[1],
    );

    // 3. Filter input row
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
        sections[2],
    );

    // 4. Single-CLI target list (clearly explains auto-routing when in MULTI/COUNCIL/PIPELINE)
    let list_title = match app.mode_picker.routing_mode {
        RoutingMode::Single => " Single-CLI Model (↑/↓ or click to choose) ",
        RoutingMode::Multi => {
            " Auto-routed in MULTI — picking a model below switches to SINGLE "
        }
        RoutingMode::Council => {
            " Runs claude + agy + opencode in COUNCIL — picking below switches to SINGLE "
        }
        RoutingMode::Pipeline => {
            " Runs build -> review in PIPELINE — picking below switches to SINGLE "
        }
    };
    let visible_rows = sections[3].height.saturating_sub(2).max(1) as usize;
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
        sections[3],
    );

    // 5. Footer hint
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
        Span::styled("[Shift+Tab] ", Style::default().fg(Color::Yellow)),
        Span::raw("Perms   "),
        Span::styled("[Type] ", Style::default().fg(Color::Magenta)),
        Span::raw("Filter   "),
        Span::styled("[Esc] ", Style::default().fg(Color::Red)),
        Span::raw("Cancel"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[4]);
}

fn render_setup_wizard_modal(frame: &mut Frame, area: Rect, app: &AppState) {
    let popup = centered_rect(76, 74, area);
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

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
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
    fn renders_3_pane_dashboard_without_panics() {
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

        for (w, h) in [(140, 40), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| render(f, &mut app)).unwrap();
            app.mode_picker.open = true;
            terminal.draw(|f| render(f, &mut app)).unwrap();
            app.mode_picker.open = false;
            app.setup_wizard.open = true;
            for step in 0..3 {
                app.setup_wizard.step = step;
                terminal.draw(|f| render(f, &mut app)).unwrap();
            }
            app.setup_wizard.open = false;
        }
    }
}
