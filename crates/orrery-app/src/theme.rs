//! Orrery's dark and light palettes and theme installation.

use std::borrow::Cow;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::{Theme, ThemeSet};
use gpui_kit::*;
use orrery_core::view::Tone;

use crate::settings::ThemeMode;

// Base tokens (dark values; `c()` remaps them when the light palette is active).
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
pub const CONTROL_HOVER_BG: u32 = 0x1C222B;
pub const ROW_HOVER_BG: u32 = 0x161C24;
pub const SELECTED_BG: u32 = 0x1A2230;
pub const SORT_SECONDARY_BG: u32 = 0x141B25;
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
pub const ACCENT_HOVER: u32 = 0x5182C2;
pub const LINK: u32 = 0x8DAFD8;
pub const LINK_HOVER: u32 = 0xB2C8E3;
pub const MATCH_TEXT: u32 = 0xD6BD80;
pub const PROVIDER_BG: u32 = 0x1A2130;
pub const PROVIDER_FG: u32 = 0xA9C3E8;

// Status
pub const OK: u32 = 0x5E9E6E;
pub const OK_BORDER: u32 = 0x33503B;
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

static LIGHT: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// Maps dark palette tokens to their light-theme equivalents. Non-palette
/// colours (such as cluster identity dots) pass through unchanged.
fn light_hex(hex: u32) -> u32 {
    match hex {
        WINDOW => 0xF6F8FA,
        SIDEBAR => 0xEFF2F5,
        PANEL => 0xFFFFFF,
        TABLE => 0xFFFFFF,
        CODE => 0xFAFBFD,
        BORDER => 0xD0D7DE,
        BORDER_SOFT => 0xD8DEE4,
        ROW_BORDER => 0xE5E9EE,
        CONTROL_BORDER => 0xC5CDD6,
        CONTROL_BG => 0xFFFFFF,
        CONTROL_HOVER_BG => 0xF0F3F6,
        ROW_HOVER_BG => 0xF0F4F8,
        SELECTED_BG => 0xE6EEF8,
        SORT_SECONDARY_BG => 0xEDF2F9,
        ACTIVE_ITEM_BG => 0xE2E8F0,
        TEXT => 0x1F2328,
        TEXT_SOFT => 0x32383F,
        MUTED => 0x59636E,
        LABEL => 0x656D76,
        FAINT => 0x6E7781,
        DISABLED => 0x8C959F,
        ACCENT => 0x2F63A8,
        ACCENT_HOVER => 0x275490,
        LINK => 0x1D5CA8,
        LINK_HOVER => 0x164885,
        MATCH_TEXT => 0x9A6700,
        PROVIDER_BG => 0xE6F0FB,
        PROVIDER_FG => 0x204B87,
        OK => 0x1A7F37,
        OK_BORDER => 0x8CD9A3,
        WARNING => 0x9A6700,
        DANGER => 0xB83B35,
        DANGER_TEXT => 0xA4262C,
        INFO => 0x2B62A6,
        NEUTRAL => 0x59636E,
        COMPLETED_BAR => 0x9CA3AF,
        OK_BG => 0xDAFBE1,
        WARNING_BG => 0xFFF8C5,
        DANGER_BG => 0xFFEBE9,
        NEUTRAL_BG => 0xECEFF3,
        ERROR_ROW_BG => 0xFFF0EE,
        PROBLEM_ROW_BG => 0xFFF5F5,
        LIMIT_TICK => 0xC24A42,
        0x3A4452 => 0xBAC4D0, // graph edges
        other => other,
    }
}

/// Text colour for a tone.
pub fn tone_fg(tone: Tone) -> Hsla {
    c(match tone {
        Tone::Ok => OK,
        Tone::Warning => WARNING,
        Tone::Danger => DANGER_TEXT,
        Tone::Info => INFO,
        Tone::Neutral => NEUTRAL,
        Tone::Default => TEXT,
        Tone::Muted => MUTED,
    })
}

/// Pill background for a tone.
pub fn tone_bg(tone: Tone) -> Hsla {
    c(match tone {
        Tone::Ok => OK_BG,
        Tone::Warning => WARNING_BG,
        Tone::Danger => DANGER_BG,
        Tone::Info => PROVIDER_BG,
        _ => NEUTRAL_BG,
    })
}

pub fn c(hex: u32) -> Hsla {
    let resolved = if is_light() { light_hex(hex) } else { hex };
    rgb(resolved).into()
}

/// Resolves whether a [`ThemeMode`] and platform [`WindowAppearance`] should
/// render the light palette.
pub fn resolves_light(mode: ThemeMode, appearance: WindowAppearance) -> bool {
    match mode {
        ThemeMode::Dark => false,
        ThemeMode::Light => true,
        ThemeMode::System => matches!(
            appearance,
            WindowAppearance::Light | WindowAppearance::VibrantLight
        ),
    }
}

/// Registers the bundled fonts and installs the initial Orrery theme.
pub fn install(mode: ThemeMode, cx: &mut App) {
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

    apply_light(mode == ThemeMode::Light, cx);
}

/// Switches Orrery and `gpui-kit` components to the dark or light palette.
pub fn apply(mode: ThemeMode, appearance: WindowAppearance, cx: &mut App) {
    apply_light(resolves_light(mode, appearance), cx);
}

fn apply_light(light: bool, cx: &mut App) {
    LIGHT.store(light, Ordering::Relaxed);
    let raw = if light {
        include_str!("../assets/orrery-light.json")
    } else {
        include_str!("../assets/orrery-dark.json")
    };
    let set: ThemeSet = serde_json::from_str(raw).expect("bundled theme is valid");
    if let Some(config) = set.themes.into_iter().next() {
        let config = Rc::new(config);
        Theme::update(cx, |theme| theme.apply_config(&config));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn bundled_dark_and_light_themes_parse() {
        let dark: ThemeSet =
            serde_json::from_str(include_str!("../assets/orrery-dark.json")).unwrap();
        let light: ThemeSet =
            serde_json::from_str(include_str!("../assets/orrery-light.json")).unwrap();
        assert_eq!(dark.themes.len(), 1);
        assert_eq!(light.themes.len(), 1);
    }

    #[test]
    fn light_hex_remaps_surface_tokens_and_preserves_cluster_colors() {
        assert_ne!(light_hex(WINDOW), WINDOW);
        assert_ne!(light_hex(TEXT), TEXT);
        assert_ne!(light_hex(SORT_SECONDARY_BG), SORT_SECONDARY_BG);
        // Arbitrary cluster colour passes through unchanged.
        assert_eq!(light_hex(0xB07A98), 0xB07A98);
    }

    #[test]
    fn theme_mode_resolution_honours_system_appearance() {
        assert!(!resolves_light(ThemeMode::Dark, WindowAppearance::Light));
        assert!(resolves_light(ThemeMode::Light, WindowAppearance::Dark));
        assert!(resolves_light(ThemeMode::System, WindowAppearance::Light));
        assert!(resolves_light(
            ThemeMode::System,
            WindowAppearance::VibrantLight
        ));
        assert!(!resolves_light(ThemeMode::System, WindowAppearance::Dark));
    }
}
