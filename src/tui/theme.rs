//! Colors and small styled building blocks shared by every view.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Borders};

// Neutral near-black surfaces with a single blue accent. Green, amber and red are reserved
// for status, so anything colored on screen means something.
pub const BG: Color = Color::Rgb(14, 15, 17);
pub const PANEL: Color = Color::Rgb(19, 20, 22);
pub const SURFACE: Color = Color::Rgb(27, 29, 33);
pub const SELECT: Color = Color::Rgb(38, 41, 48);
/// Text picked with the mouse.
pub const SELECTION: Color = Color::Rgb(44, 66, 118);
pub const BORDER: Color = Color::Rgb(48, 51, 58);
pub const TEXT: Color = Color::Rgb(222, 224, 228);
pub const DIM: Color = Color::Rgb(152, 156, 166);
pub const FAINT: Color = Color::Rgb(100, 104, 114);
pub const ACCENT: Color = Color::Rgb(91, 140, 255);
pub const ON_ACCENT: Color = Color::Rgb(8, 16, 31);
pub const GREEN: Color = Color::Rgb(87, 201, 138);
pub const AMBER: Color = Color::Rgb(224, 173, 90);
pub const RED: Color = Color::Rgb(232, 112, 122);
pub const CODE: Color = Color::Rgb(159, 192, 255);
pub const ADDED_BG: Color = Color::Rgb(22, 40, 31);
pub const REMOVED_BG: Color = Color::Rgb(46, 24, 28);

pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

pub fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

/// A filled, high-contrast label: the selected tab, a primary button.
pub fn solid(color: Color) -> Style {
    Style::default()
        .bg(color)
        .fg(ON_ACCENT)
        .add_modifier(Modifier::BOLD)
}

pub fn chip(label: impl std::fmt::Display, style: Style) -> Span<'static> {
    Span::styled(format!(" {label} "), style)
}

/// Rounded box used for dialogs and the composer.
pub fn card(border: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(fg(border))
        .style(Style::default().bg(PANEL).fg(TEXT))
}
