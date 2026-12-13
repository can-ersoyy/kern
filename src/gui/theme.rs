//! Colors, fonts and metrics of the desktop window.

use gpui::{point, px, rgb, rgb_to_hsla, rgba, App, BoxShadow, Global, Hsla, SharedString};

pub fn hex(color: u32) -> Hsla {
    rgb_to_hsla(rgb(color))
}

/// `0xRRGGBBAA`.
pub fn hexa(color: u32) -> Hsla {
    rgb_to_hsla(rgba(color))
}

pub const BG: u32 = 0x0e0f13;
pub const SIDEBAR: u32 = 0x121317;
pub const TITLEBAR: u32 = 0x141519;
pub const SURFACE: u32 = 0x17191e;
pub const RAISED: u32 = 0x1d1f26;
pub const CODE_BG: u32 = 0x121418;
pub const TEXT: u32 = 0xe7e8ec;
pub const DIM: u32 = 0xa0a3ad;
pub const FAINT: u32 = 0x666a76;
pub const ACCENT: u32 = 0x5b8cff;
pub const VIOLET: u32 = 0x9d7dff;
pub const GREEN: u32 = 0x4fd08a;
pub const AMBER: u32 = 0xe8b45a;
pub const RED: u32 = 0xf0707c;
pub const CODE: u32 = 0xa9c7ff;

/// Hairlines and hover washes are translucent white, so they work on every surface.
pub const BORDER: u32 = 0xffffff12;
pub const BORDER_STRONG: u32 = 0xffffff22;
pub const HOVER: u32 = 0xffffff0c;
pub const SELECTED: u32 = 0xffffff15;

pub fn provider_color(provider: &str) -> u32 {
    match provider {
        "claude" => 0xe0906a,
        "agy" => 0x6aa8ff,
        "opencode" => 0x6fd3b0,
        _ => VIOLET,
    }
}

pub fn shadow(blur: f32, y: f32, alpha: u32) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: hexa(alpha).into(),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    }]
}

#[derive(Clone)]
pub struct Fonts {
    pub ui: SharedString,
    pub mono: SharedString,
}

impl Global for Fonts {}

/// A container often ships no interface font while the host's are mounted beside it.
fn load_host_fonts(cx: &mut App) {
    let files = [
        "adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
        "adwaita-sans-fonts/AdwaitaSans-Italic.ttf",
    ];
    let fonts: Vec<_> = files
        .iter()
        .filter_map(|f| std::fs::read(format!("/run/host/usr/share/fonts/{f}")).ok())
        .map(std::borrow::Cow::Owned)
        .collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        eprintln!("kern: could not load the host's fonts: {e}");
    }
}

/// The first installed family from a preference list, so the window looks native wherever
/// it runs.
pub fn install_fonts(cx: &mut App) {
    load_host_fonts(cx);
    let installed = cx.text_system().all_font_names();
    let pick = |wanted: &[&str], fallback: &str| -> SharedString {
        wanted
            .iter()
            .find(|w| installed.iter().any(|name| name == *w))
            .map_or_else(|| fallback.to_string().into(), |w| w.to_string().into())
    };
    let fonts = Fonts {
        ui: pick(
            &[
                "SF Pro Text",
                "Inter",
                "Adwaita Sans",
                "Cantarell",
                "Noto Sans",
                "Ubuntu",
                "Liberation Sans",
                "DejaVu Sans",
            ],
            ".SystemUIFont",
        ),
        mono: pick(
            &[
                "SF Mono",
                "JetBrains Mono",
                "JetBrainsMono Nerd Font",
                "Adwaita Mono",
                "Fira Code",
                "Noto Sans Mono",
                "DejaVu Sans Mono",
            ],
            "monospace",
        ),
    };
    cx.set_global(fonts);
}
