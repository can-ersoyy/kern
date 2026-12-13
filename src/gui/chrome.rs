//! The window itself: rounded frame, resize edges, title bar and status bar.

use gpui::{
    div, prelude::*, px, ClickEvent, Context, CursorStyle, Decorations, Div, FontWeight,
    MouseButton, MouseDownEvent, MouseMoveEvent, ResizeEdge, Window,
};

use super::theme::*;
use super::widgets::*;
use super::KernGui;
use crate::config::{PermissionMode, RoutingMode};

const RADIUS: f32 = 12.;
/// Room around the window for its shadow, which also serves as the resize grip.
const MARGIN: f32 = 10.;

fn traffic_light(
    id: &'static str,
    color: u32,
    glyph: &'static str,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(12.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(if active { hex(color) } else { hex(0x3a3c43) })
        .text_size(px(9.))
        .line_height(px(10.))
        .font_weight(FontWeight::BOLD)
        .text_color(hexa(0x00000000))
        // The glyphs appear for all three when the pointer is over the group, as on macOS.
        .group_hover("lights", |d| d.text_color(hexa(0x000000a0)))
        .child(glyph)
        .on_click(on_click)
}

impl KernGui {
    pub(super) fn frame(&self, content: Div, window: &mut Window) -> Div {
        let tiled = match window.window_decorations() {
            Decorations::Server => None,
            Decorations::Client { tiling } => Some(tiling),
        };
        let floating = tiled.is_some_and(|t| !(t.top || t.bottom || t.left || t.right))
            && !window.is_maximized()
            && !window.is_fullscreen();
        if !floating {
            window.set_client_inset(px(0.));
            return div().size_full().child(content.size_full());
        }
        window.set_client_inset(px(MARGIN));

        let edge = |edge: ResizeEdge, cursor: CursorStyle| {
            div().absolute().cursor(cursor).occlude().on_mouse_down(
                MouseButton::Left,
                move |_: &MouseDownEvent, window: &mut Window, _| window.start_window_resize(edge),
            )
        };
        let m = px(MARGIN);
        let corner = px(MARGIN * 2.);
        div()
            .size_full()
            .relative()
            .p(m)
            .child(
                content
                    .size_full()
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(hexa(BORDER_STRONG))
                    .shadow(shadow(MARGIN, 3., 0x000000a0)),
            )
            .child(
                edge(ResizeEdge::Top, CursorStyle::ResizeUpDown)
                    .top_0()
                    .left(corner)
                    .right(corner)
                    .h(m),
            )
            .child(
                edge(ResizeEdge::Bottom, CursorStyle::ResizeUpDown)
                    .bottom_0()
                    .left(corner)
                    .right(corner)
                    .h(m),
            )
            .child(
                edge(ResizeEdge::Left, CursorStyle::ResizeLeftRight)
                    .left_0()
                    .top(corner)
                    .bottom(corner)
                    .w(m),
            )
            .child(
                edge(ResizeEdge::Right, CursorStyle::ResizeLeftRight)
                    .right_0()
                    .top(corner)
                    .bottom(corner)
                    .w(m),
            )
            .child(
                edge(ResizeEdge::TopLeft, CursorStyle::ResizeUpLeftDownRight)
                    .top_0()
                    .left_0()
                    .size(corner),
            )
            .child(
                edge(ResizeEdge::TopRight, CursorStyle::ResizeUpRightDownLeft)
                    .top_0()
                    .right_0()
                    .size(corner),
            )
            .child(
                edge(ResizeEdge::BottomLeft, CursorStyle::ResizeUpRightDownLeft)
                    .bottom_0()
                    .left_0()
                    .size(corner),
            )
            .child(
                edge(ResizeEdge::BottomRight, CursorStyle::ResizeUpLeftDownRight)
                    .bottom_0()
                    .right_0()
                    .size(corner),
            )
    }

    pub(super) fn title_bar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = window.is_window_active();
        let narrow = window.viewport_size().width < px(1100.);
        let workspace = self
            .app
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| self.app.workspace.clone());
        let name = workspace
            .file_name()
            .map_or_else(|| "kern".into(), |n| n.to_string_lossy().into_owned());
        let branch = self.app.git.branch.clone();
        let mode = self.app.config.routing_mode;
        let permission = self.app.permission_mode;
        let tier = self.app.config.tier.clone();

        let mut modes = segmented();
        for (i, (label, value, command)) in [
            ("Multi", RoutingMode::Multi, "/multi"),
            ("Council", RoutingMode::Council, "/council"),
            ("Pipeline", RoutingMode::Pipeline, "/pipeline"),
            ("Single", RoutingMode::Single, "/single"),
        ]
        .into_iter()
        .enumerate()
        {
            modes = modes.child(segment(
                ("mode", i),
                label,
                mode == value,
                cx.listener(move |this, _, _, cx| {
                    this.command(command);
                    cx.notify();
                }),
            ));
        }

        let (shield, shield_color) = match permission {
            PermissionMode::Ask => ("Plan", ACCENT),
            PermissionMode::Code => ("Code", GREEN),
            PermissionMode::Yolo => ("Yolo", RED),
        };

        div()
            .id("title-bar")
            .relative()
            .h(px(44.))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .bg(hex(TITLEBAR))
            .rounded_t(px(RADIUS))
            .border_b_1()
            .border_color(hexa(BORDER))
            // Buttons stop the click, so only the bare bar moves or zooms the window.
            .on_click(|event: &ClickEvent, window, _| {
                if event.click_count() == 2 {
                    window.zoom_window();
                }
            })
            .on_mouse_move(|event: &MouseMoveEvent, window, _| {
                if event.pressed_button == Some(MouseButton::Left) {
                    window.start_window_move();
                }
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .child(
                        div()
                            .group("lights")
                            .flex()
                            .gap_2()
                            .pl_0p5()
                            .child(traffic_light(
                                "close",
                                0xff5f57,
                                "×",
                                active,
                                |_, window, _| window.remove_window(),
                            ))
                            .child(traffic_light(
                                "minimize",
                                0xfebc2e,
                                "−",
                                active,
                                |_, window, _| window.minimize_window(),
                            ))
                            .child(traffic_light(
                                "zoom",
                                0x28c840,
                                "+",
                                active,
                                |_, window, _| window.zoom_window(),
                            )),
                    )
                    .child(icon_button(
                        "toggle-sidebar",
                        "sidebar",
                        self.show_sidebar,
                        cx.listener(|this, _, _, cx| {
                            this.show_sidebar = !this.show_sidebar;
                            cx.notify();
                        }),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(name),
                            )
                            .when(!branch.is_empty() && !narrow, |d| {
                                d.child(icon("branch", 12., FAINT)).child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(hex(DIM))
                                        .child(branch),
                                )
                            }),
                    ),
            )
            .child(modes)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        pill(
                            "tier",
                            cx.listener(|this, _, _, cx| {
                                let next = this.app.config.next_tier();
                                let name = next.unwrap_or_else(|| "off".to_string());
                                this.command(&format!("/tier {name}"));
                                cx.notify();
                            }),
                        )
                        .child(format!("Tier: {}", tier.as_deref().unwrap_or("any"))),
                    )
                    .child(
                        pill(
                            "permission",
                            cx.listener(|this, _, _, cx| {
                                let next = this.app.permission_mode.next();
                                this.set_permission_mode(next);
                                cx.notify();
                            }),
                        )
                        .child(dot(shield_color))
                        .child(shield),
                    )
                    .child(icon_button(
                        "palette",
                        "command",
                        self.palette.is_some(),
                        cx.listener(|this, _, _, cx| {
                            this.open_palette(false);
                            cx.notify();
                        }),
                    ))
                    .child(icon_button(
                        "settings",
                        "settings",
                        self.app.config_editor.open,
                        cx.listener(|this, _, _, cx| {
                            this.open_settings();
                            cx.notify();
                        }),
                    ))
                    .child(icon_button(
                        "toggle-changes",
                        "panel",
                        self.show_inspector,
                        cx.listener(|this, _, _, cx| {
                            this.show_inspector = !this.show_inspector;
                            cx.notify();
                        }),
                    )),
            )
    }

    pub(super) fn status_bar(&self) -> impl IntoElement {
        let running = self
            .app
            .agents
            .iter()
            .filter(|a| a.state == crate::agents::AgentState::Running)
            .count();
        div()
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .bg(hex(TITLEBAR))
            .rounded_b(px(RADIUS))
            .border_t_1()
            .border_color(hexa(BORDER))
            .text_size(px(11.5))
            .text_color(hex(FAINT))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(dot(if self.app.busy || running > 0 {
                        AMBER
                    } else {
                        GREEN
                    }))
                    .child(div().truncate().child(self.app.status_message.clone())),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap_3()
                    .when(running > 0, |d| {
                        d.child(format!(
                            "{running} agent{} running",
                            if running == 1 { "" } else { "s" }
                        ))
                    })
                    .child(format!("${:.4}", self.app.session_cost_usd))
                    .child("Ctrl+K commands"),
            )
    }
}
