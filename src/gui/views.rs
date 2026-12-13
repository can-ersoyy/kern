use gpui::{
    Context, Div, IntoElement, Render, Window, div, prelude::*, px, rgb, rgba,
};

use crate::config::{PermissionMode, RoutingMode};
use crate::git::{DiffLineKind, FileStatus};
use crate::orchestrator::executor::WorkerState;
use crate::orchestrator::router::RouteDecision;
use crate::providers::PermissionDecision;
use crate::tui::state::{AutocompleteKind, ChatEntryKind, ConfigEditorState};

use super::KernGui;

// Zed-inspired dark palette
const BG_APP: u32 = 0x11131a;
const BG_SURFACE: u32 = 0x171a23;
const BG_ELEVATED: u32 = 0x1e2230;
const BG_HOVER: u32 = 0x262b3d;
const BORDER: u32 = 0x2a3042;
const TEXT_PRIMARY: u32 = 0xe6eaf5;
const TEXT_SECONDARY: u32 = 0x9aa3b8;
const TEXT_MUTED: u32 = 0x677089;
const ACCENT_CYAN: u32 = 0x38bdf8;
const ACCENT_GREEN: u32 = 0x4ade80;
const ACCENT_YELLOW: u32 = 0xfacc15;
const ACCENT_RED: u32 = 0xf87171;
const ACCENT_MAGENTA: u32 = 0xc084fc;
const ACCENT_BLUE: u32 = 0x60a5fa;

impl Render for KernGui {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .id("kern-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .text_sm()
            .child(self.render_top_bar(cx))
            .child(self.render_body(cx))
            .child(self.render_footer(cx));

        if self.pending_permission.is_some() {
            root = root.child(self.render_permission_modal(cx));
        } else if self.config_editor.open {
            root = root.child(self.render_config_editor_modal(cx));
        } else if self.pending_plan.is_some() {
            root = root.child(self.render_consent_modal(cx));
        } else if self.single_picker_open {
            root = root.child(self.render_single_model_modal(cx));
        }

        root
    }
}

impl KernGui {
    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ws_name = self
            .workspace
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace")
            .to_string();
        let branch = if self.git.branch.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.git.branch)
        };

        let mode_pill = |id: &'static str, mode: RoutingMode, label: &'static str, color: u32| {
            let active = self.config.routing_mode == mode;
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .text_xs()
                .bg(if active { rgb(color) } else { rgb(BG_ELEVATED) })
                .text_color(if active {
                    rgb(0x0b0d12)
                } else {
                    rgb(TEXT_SECONDARY)
                })
                .hover(|s| s.bg(if active { rgb(color) } else { rgb(BG_HOVER) }))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_routing_mode(mode);
                    if mode == RoutingMode::Single {
                        this.single_picker_open = true;
                    }
                    cx.notify();
                }))
        };

        let tier_pill = |id: &'static str, tier: Option<&'static str>, label: &'static str| {
            let active = self.config.tier.as_deref() == tier;
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .text_xs()
                .bg(if active {
                    rgb(ACCENT_BLUE)
                } else {
                    rgb(BG_ELEVATED)
                })
                .text_color(if active {
                    rgb(0x0b0d12)
                } else {
                    rgb(TEXT_SECONDARY)
                })
                .hover(|s| {
                    s.bg(if active {
                        rgb(ACCENT_BLUE)
                    } else {
                        rgb(BG_HOVER)
                    })
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_tier(tier.map(ToString::to_string));
                    cx.notify();
                }))
        };

        let perm_color = match self.permission_mode {
            PermissionMode::Ask => ACCENT_BLUE,
            PermissionMode::Code => ACCENT_YELLOW,
            PermissionMode::Yolo => ACCENT_RED,
        };

        let target_label = if self.config.routing_mode == RoutingMode::Single {
            self.config
                .scoped(&self.discovered_models)
                .map_or_else(|_| "none".to_string(), |c| c.single_target.display_id())
        } else if let Some(ref ov) = self.manual_override {
            format!("manual:{}", ov.display_id())
        } else {
            self.last_routed_label.clone()
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(44.0))
            .px_3()
            .bg(rgb(BG_SURFACE))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(ACCENT_CYAN))
                            .text_color(rgb(0x0b0d12))
                            .text_xs()
                            .child("KERN"),
                    )
                    .child(
                        div()
                            .text_color(rgb(TEXT_PRIMARY))
                            .text_xs()
                            .child(format!("{ws_name}{branch}")),
                    )
                    .child(div().w(px(1.0)).h(px(18.0)).bg(rgb(BORDER)))
                    .child(mode_pill("mode-multi", RoutingMode::Multi, "MULTI", ACCENT_GREEN))
                    .child(mode_pill(
                        "mode-council",
                        RoutingMode::Council,
                        "COUNCIL",
                        ACCENT_CYAN,
                    ))
                    .child(mode_pill(
                        "mode-pipeline",
                        RoutingMode::Pipeline,
                        "PIPELINE",
                        ACCENT_YELLOW,
                    ))
                    .child(mode_pill(
                        "mode-single",
                        RoutingMode::Single,
                        "SINGLE",
                        ACCENT_MAGENTA,
                    ))
                    .child(div().w(px(1.0)).h(px(18.0)).bg(rgb(BORDER)))
                    .child(tier_pill("tier-all", None, "ALL"))
                    .child(tier_pill("tier-cheap", Some("cheap"), "CHEAP"))
                    .child(tier_pill("tier-mid", Some("mid"), "MID"))
                    .child(tier_pill("tier-exp", Some("expensive"), "EXPENSIVE"))
                    .child(div().w(px(1.0)).h(px(18.0)).bg(rgb(BORDER)))
                    .child(
                        div()
                            .id("perm-toggle")
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .bg(rgb(perm_color))
                            .text_color(rgb(0x0b0d12))
                            .child(self.permission_mode.label())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cycle_permission_mode();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(ACCENT_GREEN))
                            .child(target_label),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(format!("${:.4}", self.session_cost_usd)),
                    )
                    .child(self.toolbar_btn("btn-compact", "Compact", cx.listener(|this, _, _, cx| {
                        this.spawn_compact();
                        cx.notify();
                    })))
                    .child(self.toolbar_btn("btn-refresh", "Refresh", cx.listener(|this, _, _, cx| {
                        this.spawn_refresh();
                        this.spawn_model_discovery();
                        this.status_message = "Refreshing...".to_string();
                        cx.notify();
                    })))
                    .child(self.toolbar_btn("btn-config", "Config", cx.listener(|this, _, _, cx| {
                        this.config_editor = ConfigEditorState::open_from_config(&this.config);
                        cx.notify();
                    })))
                    .child(self.toolbar_btn(
                        "btn-toggle-left",
                        if self.show_left_pane { "◀ Left" } else { "▶ Left" },
                        cx.listener(|this, _, _, cx| {
                            this.show_left_pane = !this.show_left_pane;
                            cx.notify();
                        }),
                    ))
                    .child(self.toolbar_btn(
                        "btn-toggle-right",
                        if self.show_right_pane { "Git ▶" } else { "Git ◀" },
                        cx.listener(|this, _, _, cx| {
                            this.show_right_pane = !this.show_right_pane;
                            cx.notify();
                        }),
                    ))
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .text_xs()
                            .bg(if self.busy {
                                rgb(ACCENT_YELLOW)
                            } else {
                                rgb(BG_ELEVATED)
                            })
                            .text_color(if self.busy {
                                rgb(0x0b0d12)
                            } else {
                                rgb(TEXT_MUTED)
                            })
                            .child(if self.busy { "RUNNING" } else { "IDLE" }),
                    ),
            )
    }

    fn toolbar_btn(
        &self,
        id: &'static str,
        label: &'static str,
        handler: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .text_xs()
            .bg(rgb(BG_ELEVATED))
            .text_color(rgb(TEXT_SECONDARY))
            .hover(|s| s.bg(rgb(BG_HOVER)).text_color(rgb(TEXT_PRIMARY)))
            .child(label)
            .on_click(handler)
    }

    fn render_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = div().flex().flex_1().min_h_0().w_full();
        if self.show_left_pane {
            row = row.child(self.render_left_pane(cx));
        }
        row = row.child(self.render_center_pane(cx));
        if self.show_right_pane {
            row = row.child(self.render_right_pane(cx));
        }
        row
    }

    fn render_left_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let scoped_cfg = self.config.scoped(&self.discovered_models).ok();

        let mut sess_list = div()
            .id("sessions-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2();

        for (i, s) in self.sessions.iter().enumerate() {
            let active = s.id == self.active_session_id;
            let sid = s.id.clone();
            let sid_del = s.id.clone();
            sess_list = sess_list.child(
                div()
                    .id(("sess-row", i))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if active {
                        rgb(BG_HOVER)
                    } else {
                        rgb(BG_SURFACE)
                    })
                    .hover(|st| st.bg(rgb(BG_HOVER)))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(if active {
                                rgb(ACCENT_CYAN)
                            } else {
                                rgb(TEXT_PRIMARY)
                            })
                            .child(format!(
                                "{}{}",
                                if active { "● " } else { "" },
                                s.title
                            )),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch_session(&sid);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .id(("sess-del", i))
                            .px_1()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .hover(|st| st.text_color(rgb(ACCENT_RED)))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_session(&sid_del);
                                cx.notify();
                            })),
                    ),
            );
        }

        let mut quotas_list = div()
            .id("quotas-scroll")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2();

        if self.quotas.is_empty() {
            quotas_list = quotas_list.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("Probing provider limits..."),
            );
        } else {
            for q in &self.quotas {
                let excluded_by_tier = self.config.tier.is_some()
                    && scoped_cfg.as_ref().is_some_and(|sc| {
                        !sc.tiers.medium.iter().any(|t| t.provider == q.provider)
                    });
                let (badge, badge_color) = if !q.installed {
                    ("MISS", ACCENT_RED)
                } else if excluded_by_tier {
                    ("TIER", TEXT_MUTED)
                } else if q.cooldown.is_some() {
                    ("COOL", ACCENT_YELLOW)
                } else if q.eligible {
                    ("OK", ACCENT_GREEN)
                } else {
                    ("LOW", ACCENT_YELLOW)
                };

                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if excluded_by_tier {
                                        rgb(TEXT_MUTED)
                                    } else {
                                        rgb(TEXT_PRIMARY)
                                    })
                                    .child(q.provider.clone()),
                            )
                            .child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .text_xs()
                                    .bg(rgb(BG_SURFACE))
                                    .text_color(rgb(badge_color))
                                    .child(badge),
                            ),
                    );

                if !excluded_by_tier {
                    if let Some(frac) = q.effective_remaining {
                        let pct = (frac.clamp(0.0, 1.0) * 100.0) as f32;
                        let bar_color = if frac > 0.4 {
                            ACCENT_GREEN
                        } else if frac > 0.15 {
                            ACCENT_YELLOW
                        } else {
                            ACCENT_RED
                        };
                        card = card.child(
                            div()
                                .w_full()
                                .h(px(6.0))
                                .rounded_sm()
                                .bg(rgb(BG_SURFACE))
                                .child(
                                    div()
                                        .h_full()
                                        .w(px(pct * 2.0))
                                        .rounded_sm()
                                        .bg(rgb(bar_color)),
                                ),
                        );
                    }
                    for b in q.buckets.iter().take(2) {
                        card = card.child(
                            div()
                                .text_xs()
                                .text_color(rgb(TEXT_SECONDARY))
                                .child(format!("{}: {:.0}%", b.label, b.remaining_fraction * 100.0)),
                        );
                    }
                } else {
                    card = card.child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child("Outside active tier"),
                    );
                }

                if q.today_cost_usd > 0.0 || q.today_tokens > 0 {
                    card = card.child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!(
                                "${:.3} · {}k tok",
                                q.today_cost_usd,
                                q.today_tokens / 1000
                            )),
                    );
                }

                quotas_list = quotas_list.child(card);
            }
        }

        div()
            .flex()
            .flex_col()
            .w(px(260.0))
            .h_full()
            .bg(rgb(BG_SURFACE))
            .border_r_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(260.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child("SESSIONS"),
                            )
                            .child(self.toolbar_btn(
                                "btn-new-session",
                                "+ New",
                                cx.listener(|this, _, _, cx| {
                                    this.create_new_session();
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(sess_list),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .text_xs()
                            .text_color(rgb(TEXT_SECONDARY))
                            .child("LIMITS & COST"),
                    )
                    .child(quotas_list),
            )
    }

    fn render_center_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut stream = div()
            .id("chat-scroll")
            .flex()
            .flex_col()
            .gap_3()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4();

        for (idx, entry) in self.entries.iter().enumerate() {
            match &entry.kind {
                ChatEntryKind::User => {
                    stream = stream.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_3()
                            .rounded_md()
                            .bg(rgb(0x162233))
                            .border_1()
                            .border_color(rgb(0x233852))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ACCENT_CYAN))
                                    .child("YOU"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(entry.text.clone()),
                            ),
                    );
                }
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
                    let copy_payload = entry.text.clone();
                    stream = stream.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_3()
                            .rounded_md()
                            .bg(rgb(BG_SURFACE))
                            .border_1()
                            .border_color(rgb(BORDER))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(ACCENT_GREEN))
                                                    .child(format!("{provider}:{model}")),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(TEXT_MUTED))
                                                    .child(meta),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(("copy-msg", idx))
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .text_xs()
                                            .bg(rgb(BG_ELEVATED))
                                            .text_color(rgb(TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(rgb(BG_HOVER)).text_color(rgb(TEXT_PRIMARY))
                                            })
                                            .child("Copy")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(&copy_payload, "reply", cx);
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child(entry.text.clone()),
                            ),
                    );
                }
                ChatEntryKind::Tool { name } => {
                    stream = stream.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(BG_ELEVATED))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ACCENT_MAGENTA))
                                    .child(format!("[tool:{name}]")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child(entry.text.clone()),
                            ),
                    );
                }
                ChatEntryKind::System => {
                    stream = stream.child(
                        div()
                            .p_2()
                            .rounded_sm()
                            .bg(rgb(0x1f1d14))
                            .border_1()
                            .border_color(rgb(0x3a341e))
                            .text_xs()
                            .text_color(rgb(ACCENT_YELLOW))
                            .child(entry.text.clone()),
                    );
                }
                ChatEntryKind::Error => {
                    stream = stream.child(
                        div()
                            .p_2()
                            .rounded_sm()
                            .bg(rgb(0x2a1417))
                            .border_1()
                            .border_color(rgb(0x5c2329))
                            .text_xs()
                            .text_color(rgb(ACCENT_RED))
                            .child(format!("Error: {}", entry.text)),
                    );
                }
            }
        }

        // Live streaming worker cards
        for ws in &self.live_streams {
            let elapsed = self
                .busy_started_at
                .map(|t| format!(" {:.1}s", t.elapsed().as_secs_f32()))
                .unwrap_or_default();
            let status = match ws.state {
                WorkerState::Queued => "queued".to_string(),
                WorkerState::Running if !ws.text.is_empty() => format!("streaming{elapsed}"),
                WorkerState::Running if ws.thinking_chars > 0 => {
                    format!("thinking ({} chars){elapsed}", ws.thinking_chars)
                }
                WorkerState::Running => format!("working{elapsed}"),
                WorkerState::Done => "done".to_string(),
                WorkerState::Failed => "failed".to_string(),
            };
            stream = stream.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(BG_ELEVATED))
                    .border_1()
                    .border_color(rgb(ACCENT_CYAN))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ACCENT_CYAN))
                                    .child(format!("{} ({}:{})", ws.title, ws.provider, ws.model)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(ACCENT_YELLOW))
                                    .child(status),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(if ws.text.is_empty() {
                                "...".to_string()
                            } else {
                                format!("{}▌", ws.text)
                            }),
                    ),
            );
        }

        if self.busy && self.live_streams.is_empty() {
            stream = stream.child(
                div()
                    .p_2()
                    .text_xs()
                    .text_color(rgb(ACCENT_YELLOW))
                    .child("Routing prompt..."),
            );
        }

        // Composer with optional autocomplete popup
        let mut composer_wrap = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(rgb(BG_SURFACE))
            .border_t_1()
            .border_color(rgb(BORDER));

        if let Some(ref ac) = self.autocomplete {
            let mut pop = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded_md()
                .bg(rgb(BG_ELEVATED))
                .border_1()
                .border_color(rgb(ACCENT_CYAN));
            for (i, item) in ac.items.iter().enumerate() {
                let selected = i == ac.selected_idx;
                let insert_idx = i;
                pop = pop.child(
                    div()
                        .id(("ac-item", i))
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if selected {
                            rgb(BG_HOVER)
                        } else {
                            rgb(BG_ELEVATED)
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(if ac.kind == AutocompleteKind::SlashCommand {
                                    rgb(ACCENT_YELLOW)
                                } else {
                                    rgb(ACCENT_GREEN)
                                })
                                .child(item.label.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(TEXT_MUTED))
                                .child(item.description.clone()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(ref mut a) = this.autocomplete {
                                a.selected_idx = insert_idx;
                            }
                            this.accept_autocomplete();
                            this.refresh_autocomplete();
                            cx.notify();
                        })),
                );
            }
            composer_wrap = composer_wrap.child(pop);
        }

        let input_text = self.input.text();
        let cursor = self.input.cursor().min(input_text.len());
        let display_input = if input_text.is_empty() {
            "Type a prompt, /command, or @file... (Enter: send, Shift+Enter: newline, Ctrl+V: paste)"
                .to_string()
        } else {
            format!("{}|{}", &input_text[..cursor], &input_text[cursor..])
        };

        composer_wrap = composer_wrap.child(
            div()
                .flex()
                .items_end()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_h(px(44.0))
                        .max_h(px(160.0))
                        .p_2()
                        .rounded_md()
                        .bg(rgb(BG_APP))
                        .border_1()
                        .border_color(rgb(ACCENT_CYAN))
                        .text_sm()
                        .text_color(if input_text.is_empty() {
                            rgb(TEXT_MUTED)
                        } else {
                            rgb(TEXT_PRIMARY)
                        })
                        .child(display_input),
                )
                .child(if self.busy {
                    div()
                        .id("btn-stop")
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(rgb(ACCENT_RED))
                        .text_color(rgb(0x0b0d12))
                        .text_xs()
                        .child("Stop")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.stop_active();
                            cx.notify();
                        }))
                } else {
                    div()
                        .id("btn-send")
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(rgb(ACCENT_CYAN))
                        .text_color(rgb(0x0b0d12))
                        .text_xs()
                        .child("Send")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.send_input();
                            cx.notify();
                        }))
                }),
        );

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(stream)
            .child(composer_wrap)
    }

    fn render_right_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut pane = div()
            .flex()
            .flex_col()
            .w(px(360.0))
            .h_full()
            .bg(rgb(BG_SURFACE))
            .border_l_1()
            .border_color(rgb(BORDER));

        // Active workers section (compact when idle)
        if !self.workers.is_empty() {
            let mut wbox = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .border_b_1()
                .border_color(rgb(BORDER))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_SECONDARY))
                        .child("WORKERS"),
                );
            for w in &self.workers {
                let color = match w.state {
                    WorkerState::Queued => TEXT_MUTED,
                    WorkerState::Running => ACCENT_YELLOW,
                    WorkerState::Done => ACCENT_GREEN,
                    WorkerState::Failed => ACCENT_RED,
                };
                wbox = wbox.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .child(
                            div()
                                .text_color(rgb(color))
                                .child(format!("{} · {}:{}", w.title, w.provider, w.model)),
                        )
                        .child(
                            div()
                                .text_color(rgb(TEXT_MUTED))
                                .child(w.detail.clone().unwrap_or_default()),
                        ),
                );
            }
            pane = pane.child(wbox);
        }

        // VS Code-style Source Control Git Panel
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_SECONDARY))
                    .child(format!("SOURCE CONTROL ({})", self.git.stat_summary)),
            )
            .child(self.toolbar_btn(
                "btn-git-refresh",
                "↻",
                cx.listener(|this, _, _, cx| {
                    this.spawn_refresh();
                    cx.notify();
                }),
            ));

        let body: Div = if !self.git.is_repo {
            div()
                .p_3()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child("Not a git repository")
        } else if self.git.files.is_empty() {
            div()
                .p_3()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child("Working tree clean")
        } else if let Some(idx) = self.diff_selected_file {
            // View 2: Single-file diff viewer
            let f = &self.git.files[idx];
            let total = self.git.files.len();
            let diff_copy: String = f
                .lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");

            let mut diff_scroll = div()
                .id("diff-lines-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_scroll()
                .p_2();

            for dl in &f.lines {
                let (fg, bg) = match dl.kind {
                    DiffLineKind::FileHeader => (ACCENT_YELLOW, BG_SURFACE),
                    DiffLineKind::HunkHeader => (ACCENT_CYAN, BG_SURFACE),
                    DiffLineKind::Added => (ACCENT_GREEN, 0x12261a),
                    DiffLineKind::Removed => (ACCENT_RED, 0x2b1417),
                    DiffLineKind::Meta => (ACCENT_MAGENTA, BG_SURFACE),
                    DiffLineKind::Context => (TEXT_SECONDARY, BG_SURFACE),
                };
                diff_scroll = diff_scroll.child(
                    div()
                        .px_1()
                        .bg(rgb(bg))
                        .text_xs()
                        .text_color(rgb(fg))
                        .child(dl.text.clone()),
                );
            }

            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .bg(rgb(BG_ELEVATED))
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .child(
                            div()
                                .id("btn-diff-back")
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_xs()
                                .bg(rgb(BG_HOVER))
                                .text_color(rgb(ACCENT_CYAN))
                                .child("← Files")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.diff_selected_file = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id("btn-diff-prev")
                                        .px_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .child("‹")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.diff_selected_file = Some(if idx == 0 {
                                                total - 1
                                            } else {
                                                idx - 1
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_MUTED))
                                        .child(format!("{}/{}", idx + 1, total)),
                                )
                                .child(
                                    div()
                                        .id("btn-diff-next")
                                        .px_1()
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .child("›")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.diff_selected_file = Some((idx + 1) % total);
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-diff-copy")
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .text_xs()
                                        .bg(rgb(BG_SURFACE))
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .child("Copy")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_text(&diff_copy, "file diff", cx);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(rgb(TEXT_PRIMARY))
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .child(format!(
                            "[{}] {}  +{} -{}",
                            f.status.badge(),
                            f.path,
                            f.additions,
                            f.deletions
                        )),
                )
                .child(diff_scroll)
        } else {
            // View 1: VS Code-style Changed Files list
            let mut list = div()
                .id("git-files-scroll")
                .flex()
                .flex_col()
                .gap_1()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2();

            for (i, f) in self.git.files.iter().enumerate() {
                let badge_color = match f.status {
                    FileStatus::Added | FileStatus::Untracked => ACCENT_GREEN,
                    FileStatus::Deleted => ACCENT_RED,
                    FileStatus::Modified => ACCENT_YELLOW,
                    FileStatus::Renamed => ACCENT_CYAN,
                };
                list = list.child(
                    div()
                        .id(("git-file", i))
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(rgb(BG_ELEVATED))
                        .hover(|s| s.bg(rgb(BG_HOVER)))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(badge_color))
                                        .child(format!("[{}]", f.status.badge())),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child(f.path.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_1()
                                .text_xs()
                                .child(
                                    div()
                                        .text_color(rgb(ACCENT_GREEN))
                                        .child(format!("+{}", f.additions)),
                                )
                                .child(
                                    div()
                                        .text_color(rgb(ACCENT_RED))
                                        .child(format!("-{}", f.deletions)),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.diff_selected_file = Some(i);
                            cx.notify();
                        })),
                );
            }
            div().flex().flex_col().flex_1().min_h_0().child(list)
        };

        pane.child(header).child(body)
    }

    fn render_footer(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(26.0))
            .px_3()
            .bg(rgb(BG_SURFACE))
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .child(self.status_message.clone())
            .child("Shift+Tab: Perms · Ctrl+Y: Copy · Ctrl+V: Paste · /compact · /config")
    }

    fn modal_backdrop(&self) -> Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
    }

    fn render_permission_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let req = self.pending_permission.as_ref().unwrap();
        self.modal_backdrop().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .w(px(560.0))
                .p_4()
                .rounded_lg()
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(ACCENT_YELLOW))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(ACCENT_YELLOW))
                        .child(format!(
                            "Tool Permission Request ({}) — {}",
                            req.provider, req.tool_name
                        )),
                )
                .child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(BG_APP))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .text_xs()
                        .text_color(rgb(TEXT_PRIMARY))
                        .child(req.input_summary.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("perm-allow-once")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(rgb(ACCENT_GREEN))
                                .text_color(rgb(0x0b0d12))
                                .text_xs()
                                .child("Allow Once (y)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.resolve_permission(PermissionDecision::AllowOnce);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("perm-allow-sess")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(rgb(ACCENT_CYAN))
                                .text_color(rgb(0x0b0d12))
                                .text_xs()
                                .child("Allow for Session (a)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.resolve_permission(PermissionDecision::AllowSession);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("perm-deny")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(rgb(ACCENT_RED))
                                .text_color(rgb(0x0b0d12))
                                .text_xs()
                                .child("Deny (n)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.resolve_permission(PermissionDecision::Deny);
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    fn render_consent_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let plan = self.pending_plan.as_ref().unwrap();
        let proposed = match &plan.decision {
            RouteDecision::Single { target, effort, .. } => {
                format!("Run {} ({effort})", target.display_id())
            }
            RouteDecision::Decomposed { subtasks, .. } => {
                format!("Run decomposed plan ({} subtasks)", subtasks.len())
            }
            RouteDecision::Council { members, .. } => {
                format!("Run council ({} providers)", members.len())
            }
            RouteDecision::Pipeline {
                builder, reviewer, ..
            } => format!("Run {} -> {}", builder.display_id(), reviewer.display_id()),
        };

        let mut alts = div()
            .id("consent-alts")
            .flex()
            .flex_col()
            .gap_1()
            .max_h(px(220.0))
            .overflow_y_scroll();
        for (i, alt) in plan.alternatives.iter().enumerate() {
            let opt_idx = i + 1;
            let selected = plan.selected_option == opt_idx;
            alts = alts.child(
                div()
                    .id(("consent-alt", i))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if selected {
                        rgb(BG_HOVER)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .text_xs()
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(format!("{} ({})", alt.display_id(), alt.effort))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref mut p) = this.pending_plan {
                            p.selected_option = opt_idx;
                        }
                        this.accept_pending_plan(false);
                        cx.notify();
                    })),
            );
        }

        self.modal_backdrop().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .w(px(580.0))
                .p_4()
                .rounded_lg()
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(ACCENT_YELLOW))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(ACCENT_YELLOW))
                        .child("Model Consent Required"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(plan.consent_reason.clone()),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .id("consent-accept")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(rgb(ACCENT_GREEN))
                                .text_color(rgb(0x0b0d12))
                                .text_xs()
                                .child(proposed)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.accept_pending_plan(false);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("consent-always")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(rgb(ACCENT_YELLOW))
                                .text_color(rgb(0x0b0d12))
                                .text_xs()
                                .child("Always Allow (a)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.accept_pending_plan(true);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("consent-cancel")
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(rgb(BG_ELEVATED))
                                .text_color(rgb(ACCENT_RED))
                                .text_xs()
                                .child("Cancel (Esc)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_pending_plan();
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_MUTED))
                        .child("Or pick an alternative model:"),
                )
                .child(alts),
        )
    }

    fn render_single_model_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut models = self.discovered_models.clone();
        if models.is_empty() {
            models.extend(self.config.tiers.medium.iter().cloned());
        }
        models.retain(|m| self.config.allows(&m.provider, &m.model));

        let mut list = div()
            .id("single-model-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .max_h(px(360.0))
            .overflow_y_scroll();

        for (i, m) in models.into_iter().enumerate() {
            let label = m.display_id();
            let active = self.config.single_target.provider == m.provider
                && self.config.single_target.model == m.model;
            list = list.child(
                div()
                    .id(("single-opt", i))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if active {
                        rgb(BG_HOVER)
                    } else {
                        rgb(BG_ELEVATED)
                    })
                    .hover(|s| s.bg(rgb(BG_HOVER)))
                    .text_xs()
                    .text_color(if active {
                        rgb(ACCENT_MAGENTA)
                    } else {
                        rgb(TEXT_PRIMARY)
                    })
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.config.single_target = m.clone();
                        this.config.routing_mode = RoutingMode::Single;
                        let _ = this.config.save_global();
                        this.single_picker_open = false;
                        this.status_message =
                            format!("Single target: {}", this.config.single_target.display_id());
                        cx.notify();
                    })),
            );
        }

        self.modal_backdrop().child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .w(px(460.0))
                .p_4()
                .rounded_lg()
                .bg(rgb(BG_SURFACE))
                .border_1()
                .border_color(rgb(ACCENT_MAGENTA))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(ACCENT_MAGENTA))
                                .child("Select Single-CLI Model"),
                        )
                        .child(self.toolbar_btn(
                            "btn-close-single",
                            "Close",
                            cx.listener(|this, _, _, cx| {
                                this.single_picker_open = false;
                                cx.notify();
                            }),
                        )),
                )
                .child(list),
        )
    }

    fn render_config_editor_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let raw = self.config_editor.buffer.text();
        let cursor = self.config_editor.buffer.cursor().min(raw.len());
        let display = format!("{}|{}", &raw[..cursor], &raw[cursor..]);
        let path = self.config_editor.path.display().to_string();

        let mut modal = div()
            .flex()
            .flex_col()
            .gap_3()
            .w(px(780.0))
            .h(px(620.0))
            .p_4()
            .rounded_lg()
            .bg(rgb(BG_SURFACE))
            .border_1()
            .border_color(rgb(ACCENT_CYAN))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(ACCENT_CYAN))
                            .child(format!(
                                "Config Editor — {}{}",
                                path,
                                if self.config_editor.dirty {
                                    " [modified]"
                                } else {
                                    ""
                                }
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("cfg-save")
                                    .px_3()
                                    .py_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .bg(rgb(ACCENT_GREEN))
                                    .text_color(rgb(0x0b0d12))
                                    .text_xs()
                                    .child("Save & Reload (Ctrl+S)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_config_editor();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("cfg-cancel")
                                    .px_3()
                                    .py_1()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .bg(rgb(BG_ELEVATED))
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .text_xs()
                                    .child("Close (Esc)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.config_editor.open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("cfg-editor-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(BG_APP))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .text_xs()
                    .text_color(rgb(TEXT_PRIMARY))
                    .child(display),
            );

        if let Some(ref err) = self.config_editor.error {
            modal = modal.child(
                div()
                    .p_2()
                    .rounded_sm()
                    .bg(rgb(0x2a1417))
                    .text_xs()
                    .text_color(rgb(ACCENT_RED))
                    .child(format!("TOML error: {err}")),
            );
        }

        self.modal_backdrop().child(modal)
    }
}
