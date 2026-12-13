//! The transcript, as Warp-style blocks, and the composer under it.

use gpui::{
    div, prelude::*, px, ClickEvent, ClipboardItem, Context, CursorStyle, Div, FontWeight,
    MouseButton, MouseDownEvent, MouseMoveEvent, ScrollWheelEvent, SharedString, Window,
};

use super::sidebar::state_color;
use super::text_field::{Field, TextField};
use super::theme::*;
use super::widgets::*;
use super::{markdown, KernGui};
use crate::agents::{AgentEntry, AgentState};
use crate::app::state::ChatEntryKind;
use crate::orchestrator::executor::WorkerState;
use crate::storage::UsageStats;

/// Older entries stay in the session but are not laid out, which keeps long ones responsive.
const SHOWN: usize = 200;
const COLUMN: f32 = 820.;
pub(super) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn user_block(text: &str) -> Div {
    div()
        .w_full()
        .flex()
        .gap_2p5()
        .px_3p5()
        .py_2p5()
        .rounded(px(10.))
        .bg(hex(RAISED))
        .border_1()
        .border_color(hexa(BORDER))
        .child(
            div()
                .flex_none()
                .text_color(hex(ACCENT))
                .font_weight(FontWeight::BOLD)
                .child("❯"),
        )
        .child(div().flex_1().min_w_0().child(text.to_string()))
}

fn tool_line(name: &str, summary: &str, mono: SharedString) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .text_size(px(11.5))
        .child(icon("tool", 13., FAINT))
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::MEDIUM)
                .text_color(hex(DIM))
                .child(name.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(mono)
                .text_color(hex(FAINT))
                .child(summary.replace('\n', " ")),
        )
}

fn note(text: &str) -> Div {
    div()
        .w_full()
        .text_size(px(12.))
        .text_color(hex(FAINT))
        .child(text.to_string())
}

fn error_block(text: &str) -> Div {
    div()
        .w_full()
        .px_3p5()
        .py_2p5()
        .rounded(px(10.))
        .bg(hexa(0xf0707c14))
        .border_1()
        .border_color(hexa(0xf0707c40))
        .text_color(hex(0xffb4bb))
        .child(text.to_string())
}

impl KernGui {
    fn reply(
        &self,
        provider: &str,
        model: &str,
        usage: Option<&UsageStats>,
        text: &str,
        seed: usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let copy = text.to_string();
        let detail = usage
            .filter(|u| u.total_tokens() > 0)
            .map(|u| format!("{} tokens · ${:.4}", u.total_tokens(), u.cost_usd));
        let group = SharedString::from(format!("reply-{seed}"));
        div()
            .group(group.clone())
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(11.5))
                    .child(dot(provider_color(provider)))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(provider.to_string()),
                    )
                    .child(div().text_color(hex(FAINT)).child(model.to_string()))
                    .when_some(detail, |d, detail| {
                        d.child(div().text_color(hex(FAINT)).child(detail))
                    })
                    .child(
                        div()
                            .id(("copy-reply", seed))
                            .invisible()
                            .group_hover(group, |d| d.visible())
                            .cursor_pointer()
                            .child(icon("copy", 13., DIM))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                this.app.status_message = "Copied reply".to_string();
                                cx.notify();
                            })),
                    ),
            )
            .child(markdown::render(text, seed, cx))
    }

    fn working(&self, label: String) -> Div {
        let spinner = SPINNER[self.app.spinner_frame % SPINNER.len()];
        div()
            .flex()
            .gap_2()
            .text_size(px(12.))
            .text_color(hex(DIM))
            .child(div().text_color(hex(ACCENT)).child(spinner))
            .child(label)
    }

    fn main_blocks(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let mono = cx.global::<Fonts>().mono.clone();
        let skip = self.app.entries.len().saturating_sub(SHOWN);
        let mut blocks: Vec<Div> = Vec::new();
        for (i, entry) in self.app.entries.iter().enumerate().skip(skip) {
            blocks.push(match &entry.kind {
                ChatEntryKind::User => user_block(&entry.text),
                ChatEntryKind::Assistant {
                    provider,
                    model,
                    usage,
                } => self.reply(provider, model, usage.as_ref(), &entry.text, i, cx),
                ChatEntryKind::System => note(&entry.text),
                ChatEntryKind::Tool { name } => tool_line(name, &entry.text, mono.clone()),
                ChatEntryKind::Error => error_block(&entry.text),
            });
        }
        for (i, stream) in self.app.live_streams.iter().enumerate() {
            let (state, color) = match stream.state {
                WorkerState::Queued => ("queued", FAINT),
                WorkerState::Running => ("working", AMBER),
                WorkerState::Done => ("done", GREEN),
                WorkerState::Failed => ("failed", RED),
            };
            let thinking = if stream.text.is_empty() && stream.thinking_chars > 0 {
                format!("thinking ({} chars)…", stream.thinking_chars)
            } else {
                stream.detail.clone().unwrap_or_else(|| state.to_string())
            };
            blocks.push(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pl_3()
                    .border_l_2()
                    .border_color(hex(provider_color(&stream.provider)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(11.5))
                            .child(dot(color))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(stream.title.clone()),
                            )
                            .child(div().text_color(hex(FAINT)).child(format!(
                                "{}:{} · {thinking}",
                                stream.provider, stream.model
                            ))),
                    )
                    .when(!stream.text.is_empty(), |d| {
                        d.child(markdown::render(&stream.text, 100_000 + i, cx))
                    }),
            );
        }
        if self.app.busy {
            let seconds = self
                .app
                .busy_started_at
                .map_or(0, |t| t.elapsed().as_secs());
            blocks.push(self.working(format!("{} {seconds}s", self.app.status_message)));
        }
        blocks
    }

    fn agent_blocks(&self, id: &str, cx: &mut Context<Self>) -> Vec<Div> {
        let mono = cx.global::<Fonts>().mono.clone();
        let Some(task) = self.app.agent(id) else {
            return Vec::new();
        };
        let mut blocks = Vec::new();
        let skip = task.entries.len().saturating_sub(SHOWN);
        for (i, entry) in task.entries.iter().enumerate().skip(skip) {
            blocks.push(match entry {
                AgentEntry::User(text) => user_block(text),
                AgentEntry::Reply(text) => {
                    self.reply(&task.provider, &task.model, None, text, 200_000 + i, cx)
                }
                AgentEntry::Tool { name, summary } => tool_line(name, summary, mono.clone()),
                AgentEntry::Note(text) => note(text),
                AgentEntry::Error(text) => error_block(text),
            });
        }
        if let Some(live) = self.app.agent_live.get(id) {
            blocks.push(markdown::render(live, 300_000, cx));
        }
        if task.state == AgentState::Running {
            blocks.push(self.working(format!("{} is working", task.provider)));
        }
        blocks
    }

    fn welcome(&self, cx: &mut Context<Self>) -> Div {
        let shortcut = |keys: &'static str, what: &'static str| {
            div()
                .flex()
                .justify_between()
                .gap_6()
                .child(div().text_color(hex(DIM)).child(what))
                .child(
                    div()
                        .px_1p5()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(hexa(BORDER_STRONG))
                        .text_size(px(11.))
                        .text_color(hex(FAINT))
                        .child(keys),
                )
        };
        let ready: Vec<&str> = self
            .app
            .setup_infos
            .iter()
            .filter(|i| i.installed)
            .map(|i| i.name)
            .collect();
        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_5()
            .pt(px(90.))
            .child(
                div()
                    .size(px(56.))
                    .rounded(px(14.))
                    .bg(hex(RAISED))
                    .border_1()
                    .border_color(hexa(BORDER_STRONG))
                    .shadow(shadow(24., 8., 0x00000080))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("spark", 28., ACCENT)),
            )
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("What should we build?"),
            )
            .child(div().text_color(hex(FAINT)).child(if ready.is_empty() {
                "No provider CLI found yet".to_string()
            } else {
                format!("Ready: {}", ready.join(", "))
            }))
            .when(ready.is_empty(), |d| {
                d.child(button(
                    "open-setup",
                    "Open setup",
                    "",
                    Kind::Primary,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.open_setup();
                        cx.notify();
                    })),
                ))
            })
            .child(
                div()
                    .w(px(320.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_size(px(12.))
                    .child(shortcut("Enter", "Send"))
                    .child(shortcut("Ctrl+Enter", "Run on a parallel agent"))
                    .child(shortcut("Ctrl+K", "Command palette"))
                    .child(shortcut("@  /", "Files and commands")),
            )
    }

    pub(super) fn transcript(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.app.auto_scroll_chat {
            self.chat_scroll.scroll_to_bottom();
        }
        let blocks = match self.app.selected_agent.clone() {
            Some(id) => self.agent_blocks(&id, cx),
            None if self.app.entries.is_empty() && !self.app.busy => vec![self.welcome(cx)],
            None => self.main_blocks(cx),
        };
        div()
            .id("transcript")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.chat_scroll)
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                // Following the newest output stops on scrolling up, and resumes at the end.
                let up = event.delta.pixel_delta(window.line_height()).y > px(0.);
                let end = this.chat_scroll.max_offset().y + this.chat_scroll.offset().y;
                this.app.auto_scroll_chat = !up && end < px(60.);
                cx.notify();
            }))
            .child(
                div().w_full().flex().justify_center().px_5().py_4().child(
                    div()
                        .w_full()
                        .max_w(px(COLUMN))
                        .flex()
                        .flex_col()
                        .gap_3p5()
                        .children(blocks),
                ),
            )
    }

    /// A multiline text field that places the caret where it is clicked.
    pub(super) fn editor(
        &self,
        field: Field,
        placeholder: &'static str,
        scroll: Option<gpui::ScrollHandle>,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .w_full()
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    let Some(index) = this
                        .layouts
                        .iter()
                        .find(|l| l.field == field)
                        .map(|l| l.index_at(event.position))
                    else {
                        return;
                    };
                    let buffer = this.buffer_mut(field);
                    buffer.set_cursor(index, event.modifiers.shift);
                    if event.click_count >= 3 {
                        buffer.select_all();
                    } else if event.click_count == 2 {
                        buffer.word_left();
                        let start = buffer.cursor();
                        buffer.word_right();
                        let end = buffer.cursor();
                        buffer.set_cursor(start, false);
                        buffer.set_cursor(end, true);
                    }
                    this.dragging = Some(field);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if this.dragging != Some(field) {
                    return;
                }
                if event.pressed_button != Some(MouseButton::Left) {
                    this.dragging = None;
                    return;
                }
                let index = this
                    .layouts
                    .iter()
                    .find(|l| l.field == field)
                    .map(|l| l.index_at(event.position));
                if let Some(index) = index {
                    this.buffer_mut(field).set_cursor(index, true);
                    cx.notify();
                }
            }))
            .child(TextField {
                view: cx.entity(),
                field,
                placeholder: placeholder.into(),
                scroll,
            })
    }

    fn completions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let completion = self.app.autocomplete.as_ref()?;
        let mut list = div()
            .w_full()
            .flex()
            .flex_col()
            .p_1()
            .rounded(px(10.))
            .bg(hex(RAISED))
            .border_1()
            .border_color(hexa(BORDER_STRONG))
            .shadow(shadow(20., 6., 0x00000080))
            .text_size(px(12.));
        for (i, item) in completion.items.iter().enumerate() {
            list = list.child(
                div()
                    .id(("completion", i))
                    .flex()
                    .gap_3()
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(i == completion.selected_idx, |d| d.bg(hexa(0x5b8cff33)))
                    .hover(|d| d.bg(hexa(SELECTED)))
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .child(item.label.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hex(FAINT))
                            .child(item.description.clone()),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if let Some(completion) = &mut this.app.autocomplete {
                            completion.selected_idx = i;
                        }
                        this.app.accept_autocomplete();
                        this.app.refresh_autocomplete();
                        cx.notify();
                    })),
            );
        }
        Some(list)
    }

    pub(super) fn composer(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let agent = self.app.viewed_agent();
        let running = match agent {
            Some(task) => task.state == AgentState::Running,
            None => self.app.busy,
        };
        let empty = self.app.input.text().trim().is_empty();
        let focused = self.focus.is_focused(window) && self.active_field() == Field::Composer;
        let placeholder = match agent {
            Some(_) => "Follow up with this agent",
            None if running => "Queue a message, or Ctrl+Enter to run it on a parallel agent",
            None => "Ask anything, @ to add files, / for commands",
        };
        let target = match agent {
            Some(task) => format!("{}:{}", task.provider, task.model),
            None => match (&self.app.manual_override, self.app.config.routing_mode) {
                (Some(target), _) => target.display_id(),
                (None, crate::config::RoutingMode::Single) => {
                    self.app.config.single_target.display_id()
                }
                _ => "Auto".to_string(),
            },
        };

        let send_color = if empty { 0x2a2d36 } else { ACCENT };
        let send = if running && empty {
            div()
                .id("stop")
                .size(px(30.))
                .rounded(px(9.))
                .flex()
                .items_center()
                .justify_center()
                .bg(hex(RED))
                .cursor_pointer()
                .child(icon("stop", 16., 0x1a0508))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.stop();
                    cx.notify();
                }))
        } else {
            div()
                .id("send")
                .size(px(30.))
                .rounded(px(9.))
                .flex()
                .items_center()
                .justify_center()
                .bg(hex(send_color))
                .cursor_pointer()
                .child(icon("send", 16., if empty { FAINT } else { 0xffffff }))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.submit(cx);
                    cx.notify();
                }))
        };

        let queued = self.app.queued_prompts.len();
        div()
            .w_full()
            .flex_none()
            .flex()
            .justify_center()
            .px_5()
            .pb_4()
            .child(
                div()
                    .w_full()
                    .max_w(px(COLUMN))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(self.completions(cx))
                    .when_some(agent, |d, task| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(px(11.5))
                                .text_color(hex(DIM))
                                .child(dot(state_color(task.state)))
                                .child(div().truncate().child(format!(
                                    "Agent “{}” · {} · works in its own git worktree",
                                    task.title,
                                    task.state.label()
                                ))),
                        )
                    })
                    .when(queued > 0, |d| {
                        d.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(hex(AMBER))
                                .child(format!("{queued} queued")),
                        )
                    })
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_2p5()
                            .rounded(px(14.))
                            .bg(hex(SURFACE))
                            .border_1()
                            .border_color(if focused {
                                hexa(0x5b8cff66)
                            } else {
                                hexa(BORDER_STRONG)
                            })
                            .shadow(shadow(18., 6., 0x00000066))
                            .child(
                                div()
                                    .id("composer-scroll")
                                    .w_full()
                                    .max_h(px(200.))
                                    .overflow_y_scroll()
                                    .track_scroll(&self.composer_scroll)
                                    .px_1p5()
                                    .pt_0p5()
                                    .child(self.editor(
                                        Field::Composer,
                                        placeholder,
                                        Some(self.composer_scroll.clone()),
                                        cx,
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w_0()
                                            .child(
                                                pill(
                                                    "model",
                                                    cx.listener(|this, _, _, cx| {
                                                        this.open_palette(true);
                                                        cx.notify();
                                                    }),
                                                )
                                                .child(icon("spark", 12., ACCENT))
                                                .child(target)
                                                .child(icon("chevron", 12., FAINT)),
                                            )
                                            .when(agent.is_none(), |d| {
                                                d.child(
                                                    pill(
                                                        "run-agent",
                                                        cx.listener(|this, _, _, cx| {
                                                            this.run_as_agent();
                                                            cx.notify();
                                                        }),
                                                    )
                                                    .child(icon("agent", 12., DIM))
                                                    .child("Run in parallel"),
                                                )
                                            }),
                                    )
                                    .child(send),
                            ),
                    ),
            )
    }
}
