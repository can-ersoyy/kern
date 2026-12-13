//! Everything drawn over the window: the command palette and the dialogs.

use gpui::{div, prelude::*, px, AnyElement, Context, Div, FontWeight, Stateful, Window};

use super::text_field::Field;
use super::theme::*;
use super::widgets::*;
use super::KernGui;
use crate::app::state::ModePickerState;
use crate::config::{PermissionMode, RoutingMode};
use crate::orchestrator::router::RouteDecision;

#[derive(Clone)]
pub enum Action {
    Command(&'static str),
    Models,
    Model(usize),
    Session(usize),
    Agent(Option<String>),
    Settings,
    Sidebar,
    Changes,
}

pub struct Item {
    group: &'static str,
    label: String,
    hint: String,
    action: Action,
}

type Click = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App)>;

/// A dimmed backdrop with a card on it. Clicks do not reach the window behind.
fn sheet(card: impl IntoElement) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .bg(hexa(0x00000099))
        .occlude()
        .child(card)
}

fn card(id: &'static str, width: f32) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(width))
        .max_w_full()
        .max_h_full()
        .flex()
        .flex_col()
        .rounded(px(14.))
        .bg(hex(SURFACE))
        .border_1()
        .border_color(hexa(BORDER_STRONG))
        .shadow(shadow(40., 16., 0x000000b0))
        .overflow_hidden()
}

fn title(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .text_size(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

fn choice(id: impl Into<gpui::ElementId>, selected: bool) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded(px(8.))
        .border_1()
        .border_color(if selected {
            hexa(0x5b8cff88)
        } else {
            hexa(BORDER)
        })
        .when(selected, |d| d.bg(hexa(0x5b8cff1f)))
        .cursor_pointer()
        .hover(|d| d.bg(hexa(HOVER)))
}

impl KernGui {
    pub(super) fn palette_items(&self) -> Vec<Item> {
        let Some(palette) = &self.palette else {
            return Vec::new();
        };
        let mut items = Vec::new();
        let mut push = |group, label: String, hint: String, action| {
            items.push(Item {
                group,
                label,
                hint,
                action,
            });
        };
        if !palette.models_only {
            for (label, hint, command) in [
                ("New session", "Ctrl+N", "/new"),
                ("Merge agent changes", "Ctrl+G", "/merge"),
                ("Discard agent", "", "/discard"),
                ("Compact session history", "", "/compact"),
                ("Refresh limits and changes", "", "/refresh"),
                ("Use multi routing", "", "/multi"),
                ("Use council", "", "/council"),
                ("Use pipeline", "", "/pipeline"),
                ("Automatic model choice", "", "/use auto"),
                ("Effort: low", "", "/effort low"),
                ("Effort: medium", "", "/effort medium"),
                ("Effort: high", "", "/effort high"),
                ("Effort: deep", "", "/effort deep"),
                ("Effort: automatic", "", "/effort auto"),
                ("Help", "", "/help"),
                ("Set up providers", "", "/setup"),
                ("Clear transcript", "", "/clear"),
                ("Quit kern", "Ctrl+Q", "/quit"),
            ] {
                push(
                    "Command",
                    label.into(),
                    hint.into(),
                    Action::Command(command),
                );
            }
            push(
                "Command",
                "Choose model…".into(),
                "Ctrl+O".into(),
                Action::Models,
            );
            push(
                "Command",
                "Settings".into(),
                "Ctrl+,".into(),
                Action::Settings,
            );
            push(
                "View",
                "Toggle sidebar".into(),
                "Ctrl+B".into(),
                Action::Sidebar,
            );
            push(
                "View",
                "Toggle changes".into(),
                "Ctrl+J".into(),
                Action::Changes,
            );
            push(
                "Agent",
                "Main chat".into(),
                String::new(),
                Action::Agent(None),
            );
            for task in &self.app.agents {
                push(
                    "Agent",
                    task.title.clone(),
                    task.state.label().into(),
                    Action::Agent(Some(task.id.clone())),
                );
            }
            for (i, session) in self.app.sessions.iter().enumerate() {
                push(
                    "Session",
                    session.title.clone(),
                    session.updated_at.format("%b %d %H:%M").to_string(),
                    Action::Session(i),
                );
            }
        }
        let picker = ModePickerState::from_config(
            &self.app.config,
            self.app.permission_mode,
            &self.app.discovered_models,
        );
        let query = palette.query.text().trim().to_lowercase();
        // Models can run to hundreds, so the general palette lists them only when searched.
        if palette.models_only || !query.is_empty() {
            for (i, target) in picker.all_targets.iter().enumerate() {
                push(
                    "Model",
                    target.display_id(),
                    target.effort.to_string(),
                    Action::Model(i),
                );
            }
        }
        items.retain(|item| {
            let haystack = format!("{} {}", item.group, item.label).to_lowercase();
            query.split_whitespace().all(|word| haystack.contains(word))
        });
        items.truncate(120);
        items
    }

    pub(super) fn run_palette_item(
        &mut self,
        index: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(action) = self.palette_items().get(index).map(|i| i.action.clone()) else {
            return;
        };
        self.palette = None;
        match action {
            Action::Command(command) => self.command(command),
            Action::Models => self.open_palette(true),
            Action::Model(i) => self.pick_model(i),
            Action::Session(i) => self.open_session(i),
            Action::Agent(id) => self.view_agent(id),
            Action::Settings => self.open_settings(),
            Action::Sidebar => self.show_sidebar = !self.show_sidebar,
            Action::Changes => self.show_inspector = !self.show_inspector,
        }
        if self.app.should_quit {
            cx.quit();
        }
        cx.notify();
    }

    fn palette_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = self.palette.as_ref()?;
        let items = self.palette_items();
        let mut list = div()
            .id("palette-list")
            .flex_1()
            .min_h_0()
            .max_h(px(360.))
            .overflow_y_scroll()
            .track_scroll(&palette.scroll)
            .flex()
            .flex_col()
            .p_1p5();
        if items.is_empty() {
            list = list.child(div().p_3().text_color(hex(FAINT)).child("Nothing matches"));
        }
        for (i, item) in items.into_iter().enumerate() {
            list = list.child(
                div()
                    .id(("palette-item", i))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(7.))
                    .cursor_pointer()
                    .when(i == palette.selected, |d| d.bg(hexa(0x5b8cff33)))
                    .hover(|d| d.bg(hexa(SELECTED)))
                    .child(
                        div()
                            .w(px(64.))
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(hex(FAINT))
                            .child(item.group),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(item.label))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .text_color(hex(FAINT))
                            .child(item.hint),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run_palette_item(i, window, cx);
                    })),
            );
        }
        let placeholder = if palette.models_only {
            "Search models…"
        } else {
            "Search commands, sessions, models…"
        };
        Some(
            sheet(
                card("palette-card", 600.)
                    .child(
                        div()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(hexa(BORDER))
                            .text_size(px(15.))
                            .child(self.editor(Field::Palette, placeholder, None, cx)),
                    )
                    .child(list)
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.palette = None;
                        cx.notify();
                    })),
            )
            // Sit near the top, where Zed and Spotlight do.
            .items_start()
            .pt(px(80.))
            .into_any_element(),
        )
    }

    fn permission_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.app.permissions.front()?;
        let mono = cx.global::<Fonts>().mono.clone();
        let who = pending
            .owner
            .as_deref()
            .and_then(|id| self.app.agent(id))
            .map_or_else(
                || "Main chat".to_string(),
                |a| format!("Agent “{}”", a.title),
            );
        let request = &pending.request;
        let entity = cx.entity();
        let answer = |decision| -> Click {
            let entity = entity.clone();
            Box::new(move |_, _, cx| {
                entity.update(cx, |this, cx| {
                    this.resolve_permission(decision);
                    cx.notify();
                });
            })
        };
        use crate::providers::PermissionDecision::*;
        Some(
            sheet(
                card("permission", 520.)
                    .p_5()
                    .gap_3()
                    .child(title(format!("Allow {}?", request.tool_name)))
                    .child(
                        div()
                            .text_color(hex(DIM))
                            .child(format!("{who} · {}", request.provider)),
                    )
                    .child(
                        div()
                            .id("permission-input")
                            .max_h(px(220.))
                            .overflow_y_scroll()
                            .p_3()
                            .rounded(px(8.))
                            .bg(hex(CODE_BG))
                            .border_1()
                            .border_color(hexa(BORDER))
                            .font_family(mono)
                            .text_size(px(12.))
                            .child(request.input_summary.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .flex_wrap()
                            .gap_2()
                            .child(button("deny", "Deny", "N", Kind::Danger, answer(Deny)))
                            .child(button(
                                "allow-session",
                                "Allow for session",
                                "A",
                                Kind::Secondary,
                                answer(AllowSession),
                            ))
                            .child(button(
                                "allow-once",
                                "Allow once",
                                "Y",
                                Kind::Primary,
                                answer(AllowOnce),
                            )),
                    ),
            )
            .into_any_element(),
        )
    }

    fn plan_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let plan = self.app.pending_plan.as_ref()?;
        let proposed = match &plan.decision {
            RouteDecision::Single { target, effort, .. } => {
                format!("{} · {effort} effort", target.display_id())
            }
            RouteDecision::Decomposed { subtasks, .. } => {
                format!("{} subtasks across providers", subtasks.len())
            }
            RouteDecision::Council { members, .. } => format!("Council of {}", members.len()),
            RouteDecision::Pipeline {
                builder, reviewer, ..
            } => format!("{} then {}", builder.display_id(), reviewer.display_id()),
        };
        let options = std::iter::once((proposed, "Proposed")).chain(
            plan.alternatives
                .iter()
                .map(|a| (a.display_id(), "Instead")),
        );
        let mut list = div()
            .id("plan-options")
            .flex_1()
            .min_h_0()
            .max_h(px(280.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        for (i, (label, kind)) in options.enumerate() {
            list = list.child(
                choice(("plan", i), i == plan.selected_option)
                    .flex_none()
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(div().text_size(px(11.)).text_color(hex(FAINT)).child(kind))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(plan) = &mut this.app.pending_plan {
                            plan.selected_option = i;
                        }
                        cx.notify();
                    })),
            );
        }
        Some(
            sheet(
                card("plan", 540.)
                    .p_5()
                    .gap_3()
                    .child(title("Run this plan?"))
                    .child(
                        div()
                            .text_color(hex(DIM))
                            .child(plan.consent_reason.clone()),
                    )
                    .child(list)
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .flex_wrap()
                            .gap_2()
                            .child(button(
                                "plan-cancel",
                                "Cancel",
                                "Esc",
                                Kind::Secondary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.escape();
                                    cx.notify();
                                })),
                            ))
                            .child(button(
                                "plan-always",
                                "Always allow",
                                "A",
                                Kind::Secondary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.accept_plan(true);
                                    cx.notify();
                                })),
                            ))
                            .child(button(
                                "plan-run",
                                "Run",
                                "Enter",
                                Kind::Primary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.accept_plan(false);
                                    cx.notify();
                                })),
                            )),
                    ),
            )
            .into_any_element(),
        )
    }

    fn settings_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = &self.app.config_editor;
        if !editor.open {
            return None;
        }
        let mono = cx.global::<Fonts>().mono.clone();
        let path = editor.path.display().to_string();
        Some(
            sheet(
                card("settings", 760.)
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .px_5()
                            .py_3()
                            .border_b_1()
                            .border_color(hexa(BORDER))
                            .child(title("Settings"))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(hex(FAINT))
                                    .child(path),
                            ),
                    )
                    .child(
                        div()
                            .id("config-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.config_scroll)
                            .px_5()
                            .py_3()
                            .bg(hex(CODE_BG))
                            .font_family(mono)
                            .text_size(px(12.))
                            .line_height(px(19.))
                            .child(self.editor(
                                Field::Config,
                                "",
                                Some(self.config_scroll.clone()),
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(hexa(BORDER))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.5))
                                    .text_color(hex(RED))
                                    .child(editor.error.clone().unwrap_or_default()),
                            )
                            .child(button(
                                "settings-cancel",
                                "Cancel",
                                "Esc",
                                Kind::Secondary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.app.config_editor.open = false;
                                    cx.notify();
                                })),
                            ))
                            .child(button(
                                "settings-save",
                                "Save",
                                "Ctrl+S",
                                Kind::Primary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.save_settings();
                                    cx.notify();
                                })),
                            )),
                    ),
            )
            .into_any_element(),
        )
    }

    fn setup_view(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let wizard = &self.app.setup_wizard;
        if !wizard.open {
            return None;
        }
        let mut providers = div().flex().flex_col().gap_1p5();
        for info in &self.app.setup_infos {
            providers = providers.child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(dot(if info.installed { GREEN } else { RED }))
                    .child(
                        div()
                            .w(px(130.))
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .child(info.display_name),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .text_color(hex(FAINT))
                            .child(if info.installed {
                                info.resolved_path.clone().unwrap_or_default()
                            } else {
                                info.install_hint.to_string()
                            }),
                    ),
            );
        }

        let mut routing = segmented();
        for (i, (label, mode)) in [
            ("Multi", RoutingMode::Multi),
            ("Council", RoutingMode::Council),
            ("Pipeline", RoutingMode::Pipeline),
            ("Single", RoutingMode::Single),
        ]
        .into_iter()
        .enumerate()
        {
            routing = routing.child(segment(
                ("setup-mode", i),
                label,
                wizard.routing_mode == mode,
                cx.listener(move |this, _, _, cx| {
                    this.app.setup_wizard.routing_mode = mode;
                    cx.notify();
                }),
            ));
        }
        let mut permissions = segmented();
        for (i, (label, mode)) in [
            ("Plan", PermissionMode::Ask),
            ("Code", PermissionMode::Code),
            ("Yolo", PermissionMode::Yolo),
        ]
        .into_iter()
        .enumerate()
        {
            permissions = permissions.child(segment(
                ("setup-permission", i),
                label,
                wizard.permission_mode == mode,
                cx.listener(move |this, _, _, cx| {
                    this.app.setup_wizard.permission_mode = mode;
                    cx.notify();
                }),
            ));
        }

        let mut routers = div().flex().flex_col().gap_1();
        for (i, target) in wizard.router_candidates.iter().enumerate() {
            routers = routers.child(
                choice(("router", i), i == wizard.selected_router_idx)
                    .child(dot(provider_color(&target.provider)))
                    .child(target.display_id())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.app.setup_wizard.selected_router_idx = i;
                        cx.notify();
                    })),
            );
        }

        let mut confirms = div().flex().flex_col().gap_1();
        for (i, (label, on)) in [
            ("Ask before switching models", wizard.confirm_model_switch),
            ("Ask before expensive models", wizard.confirm_expensive),
            ("Ask before multi-CLI plans", wizard.confirm_multi_cli),
        ]
        .into_iter()
        .enumerate()
        {
            confirms = confirms.child(
                choice(("confirm", i), on)
                    .child(div().flex_1().child(label))
                    .when(on, |d| d.child(icon("check", 14., ACCENT)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let wizard = &mut this.app.setup_wizard;
                        let flag = match i {
                            0 => &mut wizard.confirm_model_switch,
                            1 => &mut wizard.confirm_expensive,
                            _ => &mut wizard.confirm_multi_cli,
                        };
                        *flag = !*flag;
                        cx.notify();
                    })),
            );
        }

        Some(
            sheet(
                card("setup", 640.)
                    .child(
                        div()
                            .id("setup-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .p_5()
                            .child(title("Set up kern"))
                            .child(section_label("PROVIDER CLIS"))
                            .child(providers)
                            .child(section_label("ROUTING"))
                            .child(div().flex().child(routing))
                            .child(section_label("PERMISSIONS"))
                            .child(div().flex().child(permissions))
                            .child(section_label("ROUTER MODEL"))
                            .child(routers)
                            .child(section_label("CONSENT"))
                            .child(confirms),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(hexa(BORDER))
                            .child(button(
                                "setup-skip",
                                "Not now",
                                "Esc",
                                Kind::Secondary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.app.setup_wizard.open = false;
                                    cx.notify();
                                })),
                            ))
                            .child(button(
                                "setup-save",
                                "Save",
                                "Enter",
                                Kind::Primary,
                                Box::new(cx.listener(|this, _, _, cx| {
                                    this.finish_setup();
                                    cx.notify();
                                })),
                            )),
                    ),
            )
            .into_any_element(),
        )
    }

    /// Dialogs that block a run sit above the ones the user opened.
    pub(super) fn overlays(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        // The TUI's mode picker is replaced here by the toolbar and the palette.
        [
            self.setup_view(cx),
            self.settings_view(cx),
            self.palette_view(cx),
            self.plan_view(cx),
            self.permission_view(cx),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}
