//! Left column: the main chat and parallel agents, saved sessions, and provider limits.

use gpui::{div, prelude::*, px, relative, Context, FontWeight, SharedString};

use super::theme::*;
use super::widgets::*;
use super::KernGui;
use crate::agents::AgentState;

pub(super) fn state_color(state: AgentState) -> u32 {
    match state {
        AgentState::Running => AMBER,
        AgentState::Ready => GREEN,
        AgentState::Failed => RED,
        AgentState::Stopped => FAINT,
        AgentState::Merged => VIOLET,
    }
}

fn row(id: impl Into<gpui::ElementId>, selected: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1p5()
        .rounded(px(7.))
        .cursor_pointer()
        .when(selected, |d| d.bg(hexa(SELECTED)))
        .hover(|d| d.bg(hexa(HOVER)))
}

fn two_lines(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(div().truncate().child(title.into()))
        .child(
            div()
                .truncate()
                .text_size(px(11.))
                .text_color(hex(FAINT))
                .child(detail.into()),
        )
}

fn heading(label: &'static str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(28.))
        .px_2()
        .child(section_label(label))
}

impl KernGui {
    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut agents = div()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(heading("AGENTS").child(icon_button(
                "new-agent",
                "plus",
                false,
                cx.listener(|this, _, _, cx| {
                    this.app.view(None);
                    this.app.status_message =
                        "Type a task, then Ctrl+Enter to run it on a new agent".to_string();
                    cx.notify();
                }),
            )));
        agents = agents.child(
            row("main-chat", self.app.selected_agent.is_none())
                .child(icon("chat", 15., DIM))
                .child(two_lines("Main chat", self.app.last_routed_label.clone()))
                .when(self.app.busy, |d| d.child(dot(AMBER)))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.view_agent(None);
                    cx.notify();
                })),
        );
        for (i, task) in self.app.agents.iter().enumerate() {
            let id = task.id.clone();
            let selected = self.app.selected_agent.as_deref() == Some(task.id.as_str());
            agents = agents.child(
                row(("agent", i), selected)
                    .child(icon("agent", 15., provider_color(&task.provider)))
                    .child(two_lines(
                        task.title.clone(),
                        format!("{} · {}", task.provider, task.state.label()),
                    ))
                    .child(dot(state_color(task.state)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.view_agent(Some(id.clone()));
                        cx.notify();
                    })),
            );
        }

        let mut sessions = div()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(heading("SESSIONS").child(icon_button(
                "new-session",
                "plus",
                false,
                cx.listener(|this, _, _, cx| {
                    this.command("/new");
                    cx.notify();
                }),
            )));
        for (i, session) in self.app.sessions.iter().enumerate() {
            let open = session.id == self.app.active_session_id;
            let armed = self.app.confirm_delete_session_id.as_deref() == Some(session.id.as_str());
            let group = SharedString::from(format!("session-{i}"));
            sessions = sessions.child(
                row(("session", i), open)
                    .group(group.clone())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(hex(if open { TEXT } else { DIM }))
                            .child(session.title.clone()),
                    )
                    .child(
                        div()
                            .id(("delete-session", i))
                            .flex_none()
                            .when(!armed, |d| {
                                d.invisible().group_hover(group.clone(), |d| d.visible())
                            })
                            .child(icon("trash", 13., if armed { RED } else { FAINT }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.delete_session(i);
                                cx.notify();
                            })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_session(i);
                        cx.notify();
                    })),
            );
        }

        let mut limits = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .p_3()
            .border_t_1()
            .border_color(hexa(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_label("LIMITS"))
                    .child(icon_button(
                        "refresh",
                        "refresh",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.command("/refresh");
                            cx.notify();
                        }),
                    )),
            );
        if self.app.quotas.is_empty() {
            limits = limits.child(
                div()
                    .text_size(px(11.5))
                    .text_color(hex(FAINT))
                    .child("Checking providers…"),
            );
        }
        for quota in &self.app.quotas {
            let left = quota.effective_remaining;
            let (label, color) = if !quota.installed {
                ("not installed".to_string(), FAINT)
            } else if !quota.eligible {
                ("unavailable".to_string(), RED)
            } else {
                match left {
                    Some(f) => (
                        format!("{:.0}% left", f * 100.),
                        if f > 0.4 {
                            GREEN
                        } else if f > 0.15 {
                            AMBER
                        } else {
                            RED
                        },
                    ),
                    None => ("ready".to_string(), GREEN),
                }
            };
            limits = limits.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(dot(provider_color(&quota.provider)))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(quota.provider.clone()),
                                    ),
                            )
                            .child(div().text_color(hex(FAINT)).child(label)),
                    )
                    .child(
                        div()
                            .h(px(3.))
                            .w_full()
                            .rounded_full()
                            .bg(hexa(BORDER))
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(hex(color))
                                    .w(relative(left.unwrap_or(0.).clamp(0., 1.) as f32)),
                            ),
                    ),
            );
        }

        div()
            .w(px(232.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(hex(SIDEBAR))
            .border_r_1()
            .border_color(hexa(BORDER))
            .text_size(px(12.5))
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(agents)
                    .child(sessions),
            )
            .child(limits)
    }
}
