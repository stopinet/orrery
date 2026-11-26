//! Orrery's palette (from the design) and theme installation.

use std::borrow::Cow;
use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeSet};
use gpui_kit::*;
use orrery_core::view::Tone;

// Base
pub const WINDOW: u32 = 0x0E1116;
pub const SIDEBAR: u32 = 0x0B0E12;
pub const PANEL: u32 = 0x12171E;
pub const TABLE: u32 = 0x0F141A;
pub const CODE: u32 = 0x0A0D11;
pub const BORDER: u32 = 0x222A34;
pub const BORDER_SOFT: u32 = 0x1F252E;
pub const ROW_BORDER: u32 = 0x1A2028;
pub const CONTROL_BORDER: u32 = 0x2A323D;
pub const CONTROL_BG: u32 = 0x161B22;
pub const SELECTED_BG: u32 = 0x1A2230;
pub const ACTIVE_ITEM_BG: u32 = 0x1F2733;
pub const TRACK: u32 = 0x222A34;
pub const TEXT: u32 = 0xE6EAF0;
pub const TEXT_SOFT: u32 = 0xC9D1D9;
pub const MUTED: u32 = 0x9AA4B2;
pub const LABEL: u32 = 0x7D8590;
pub const FAINT: u32 = 0x6E7681;
pub const DISABLED: u32 = 0x4D5662;

// Accent
pub const ACCENT: u32 = 0x4474B4;
pub const LINK: u32 = 0x8DAFD8;
pub const PROVIDER_BG: u32 = 0x1A2130;
pub const PROVIDER_FG: u32 = 0xA9C3E8;

// Status
pub const OK: u32 = 0x5E9E6E;
pub const WARNING: u32 = 0xC4A35A;
pub const DANGER: u32 = 0xC2645D;
pub const DANGER_TEXT: u32 = 0xDB9A94;
pub const INFO: u32 = 0x6B93C4;
pub const NEUTRAL: u32 = 0x8B949E;
pub const COMPLETED_BAR: u32 = 0x484F58;
pub const OK_BG: u32 = 0x12261A;
pub const WARNING_BG: u32 = 0x2A2210;
pub const DANGER_BG: u32 = 0x2A1618;
pub const NEUTRAL_BG: u32 = 0x1C2128;
pub const ERROR_ROW_BG: u32 = 0x1E1114;
pub const PROBLEM_ROW_BG: u32 = 0x161015;
pub const LIMIT_TICK: u32 = 0xCF847C;
pub const REQUEST_TICK: u32 = 0xC9D1D9;

pub const UI_FONT: &str = "Inter";
pub const MONO_FONT: &str = "JetBrains Mono";

/// Text colour for a tone.
pub fn tone_fg(tone: Tone) -> Hsla {
    rgb(match tone {
        Tone::Ok => OK,
        Tone::Warning => WARNING,
        Tone::Danger => DANGER_TEXT,
        Tone::Info => INFO,
        Tone::Neutral => NEUTRAL,
        Tone::Default => TEXT,
        Tone::Muted => MUTED,
    })
    .into()
}

/// Pill background for a tone.
pub fn tone_bg(tone: Tone) -> Hsla {
    rgb(match tone {
        Tone::Ok => OK_BG,
        Tone::Warning => WARNING_BG,
        Tone::Danger => DANGER_BG,
        Tone::Info => PROVIDER_BG,
        _ => NEUTRAL_BG,
    })
    .into()
}

pub fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// Registers the bundled fonts and installs the Orrery dark theme.
pub fn install(cx: &mut App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/Inter-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf")),
    ];
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        tracing::warn!("failed to register bundled fonts: {err:#}");
    }

    let set: ThemeSet = serde_json::from_str(include_str!("../assets/orrery-dark.json"))
        .expect("bundled theme is valid");
    if let Some(config) = set.themes.into_iter().next() {
        let config = Rc::new(config);
        Theme::update(cx, |theme| theme.apply_config(&config));
    }
}
