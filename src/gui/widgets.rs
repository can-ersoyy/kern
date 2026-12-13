//! Icons and the small controls every view is built from.

use std::borrow::Cow;

use gpui::{
    div, prelude::*, px, svg, App, AssetSource, ClickEvent, Div, ElementId, FontWeight,
    SharedString, Stateful, Svg, Window,
};

use super::theme::*;

macro_rules! icons {
    ($($name:literal => $body:literal),+ $(,)?) => {
        const ICONS: &[(&str, &str)] = &[$((
            $name,
            concat!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" "#,
                r#"stroke="black" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</svg>"
            ),
        )),+];
    };
}

icons! {
    "sidebar" => r#"<rect x="3" y="4" width="18" height="16" rx="3"/><path d="M9 4v16"/>"#,
    "panel" => r#"<rect x="3" y="4" width="18" height="16" rx="3"/><path d="M15 4v16"/>"#,
    "command" => r#"<circle cx="11" cy="11" r="6.5"/><path d="m16 16 4 4"/>"#,
    "settings" => r#"<path d="M4 7h9M17 7h3M4 17h3M11 17h9"/><circle cx="15" cy="7" r="2"/><circle cx="9" cy="17" r="2"/>"#,
    "plus" => r#"<path d="M12 5v14M5 12h14"/>"#,
    "send" => r#"<path d="M12 19V5M6 11l6-6 6 6"/>"#,
    "stop" => r#"<rect x="7" y="7" width="10" height="10" rx="2" fill="black"/>"#,
    "branch" => r#"<circle cx="6" cy="6" r="2.5"/><circle cx="6" cy="18" r="2.5"/><circle cx="18" cy="7" r="2.5"/><path d="M6 8.5v7M18 9.5c0 4-4 5-9.5 5.5"/>"#,
    "copy" => r#"<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15V6a2 2 0 0 1 2-2h8"/>"#,
    "check" => r#"<path d="m5 12.5 4.5 4.5L19 7.5"/>"#,
    "close" => r#"<path d="M7 7l10 10M17 7 7 17"/>"#,
    "trash" => r#"<path d="M5 7h14M10 7V5h4v2M7 7l1 12h8l1-12"/>"#,
    "chevron" => r#"<path d="m7 10 5 5 5-5"/>"#,
    "back" => r#"<path d="m14 7-5 5 5 5"/>"#,
    "agent" => r#"<rect x="5" y="8" width="14" height="11" rx="3"/><path d="M12 8V4M9.5 13v1M14.5 13v1"/>"#,
    "chat" => r#"<path d="M20 12a7.5 7.5 0 0 1-11 6.6L4 20l1.4-4.6A7.5 7.5 0 1 1 20 12Z"/>"#,
    "tool" => r#"<path d="m7 8 4 4-4 4M13 17h5"/>"#,
    "spark" => r#"<path d="M12 4l1.8 5.2L19 11l-5.2 1.8L12 18l-1.8-5.2L5 11l5.2-1.8Z"/>"#,
    "refresh" => r#"<path d="M19 8a8 8 0 1 0 1 6M20 4v5h-5"/>"#,
}

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, data)| Cow::Borrowed(data.as_bytes())))
    }

    fn list(&self, _path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(ICONS.iter().map(|(name, _)| (*name).into()).collect())
    }
}

pub fn icon(name: &'static str, size: f32, color: u32) -> Svg {
    svg()
        .path(name)
        .size(px(size))
        .flex_none()
        .text_color(hex(color))
}

type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// A square toolbar button.
pub fn icon_button(
    id: impl Into<ElementId>,
    name: &'static str,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(28.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(7.))
        .cursor_pointer()
        .when(active, |d| d.bg(hexa(SELECTED)))
        .hover(|d| d.bg(hexa(HOVER)))
        .active(|d| d.bg(hexa(SELECTED)))
        .child(icon(name, 16., if active { TEXT } else { DIM }))
        .on_click(on_click)
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Secondary,
    Danger,
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    hint: &'static str,
    kind: Kind,
    on_click: Click,
) -> Stateful<Div> {
    let (bg, fg, border) = match kind {
        Kind::Primary => (hex(ACCENT), hex(0xffffff), hexa(0xffffff20)),
        Kind::Secondary => (hex(RAISED), hex(TEXT), hexa(BORDER_STRONG)),
        Kind::Danger => (hex(RAISED), hex(RED), hexa(0xf0707c44)),
    };
    div()
        .id(id)
        .h(px(30.))
        .px_3()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .rounded(px(8.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_color(fg)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|d| d.opacity(0.88))
        .active(|d| d.opacity(0.72))
        .child(label.into())
        .when(!hint.is_empty(), |d| {
            d.child(div().opacity(0.55).text_size(px(11.)).child(hint))
        })
        .on_click(on_click)
}

/// A rounded pill in the toolbar or composer that opens or cycles something.
pub fn pill(
    id: impl Into<ElementId>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(24.))
        .px_2()
        .flex_none()
        .flex()
        .items_center()
        .gap_1p5()
        .rounded(px(7.))
        .border_1()
        .border_color(hexa(BORDER))
        .bg(hexa(HOVER))
        .text_size(px(11.5))
        .text_color(hex(DIM))
        .cursor_pointer()
        .hover(|d| d.bg(hexa(SELECTED)).text_color(hex(TEXT)))
        .on_click(on_click)
}

pub fn dot(color: u32) -> Div {
    div().size(px(7.)).flex_none().rounded_full().bg(hex(color))
}

pub fn section_label(text: &'static str) -> Div {
    div()
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(hex(FAINT))
        .child(text)
}

/// One choice inside a segmented control.
pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(22.))
        .px_2p5()
        .flex()
        .items_center()
        .rounded(px(6.))
        .text_size(px(11.5))
        .cursor_pointer()
        .when(selected, |d| {
            d.bg(hex(0x2b2e38))
                .text_color(hex(TEXT))
                .font_weight(FontWeight::MEDIUM)
                .shadow(shadow(4., 1., 0x00000066))
        })
        .when(!selected, |d| {
            d.text_color(hex(DIM)).hover(|d| d.text_color(hex(TEXT)))
        })
        .child(label.into())
        .on_click(on_click)
}

pub fn segmented() -> Div {
    div()
        .flex()
        .flex_none()
        .gap_0p5()
        .p_0p5()
        .rounded(px(8.))
        .bg(hexa(0x00000055))
        .border_1()
        .border_color(hexa(BORDER))
}
