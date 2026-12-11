//! The window's title bar, drawn by Orrery instead of the system so it continues
//! the sidebar: the logo and back/forward sit above the sidebar on its colour, the
//! rest is the page background, and the window buttons use the app's theme. On
//! macOS the traffic lights stay where the system draws them, over the left end.

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, TitleBar, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::sidebar::{SIDEBAR_WIDTH, logo};
use crate::state::AppState;
use crate::theme::*;
use crate::{GoBack, GoForward};

/// Room for the traffic lights on macOS.
#[cfg(target_os = "macos")]
const LEFT_INSET: f32 = 78.;
#[cfg(not(target_os = "macos"))]
const LEFT_INSET: f32 = 10.;

/// Window options for a window that draws [`title_bar`] itself.
pub fn window_options() -> WindowOptions {
    WindowOptions {
        // Linux: ask for client-side decorations so there is one bar, not the
        // window manager's above ours. A compositor may still insist on its own;
        // the bar then stays as the app's header without window buttons.
        window_decorations: Some(WindowDecorations::Client),
        ..TitleBar::window_options()
    }
}

pub fn title_bar(state: &Entity<AppState>, cx: &App) -> TitleBar {
    let state = state.read(cx);
    let can_back = state.history().can_back();
    let can_forward = state.history().can_forward();
    let nav_btn = |id: &'static str,
                   label: &'static str,
                   shortcut: &'static str,
                   icon: IconName,
                   enabled: bool| {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .aria_keyshortcuts(shortcut)
            // Takes the press from the bar: on Windows the bar is the caption, and
            // a press reaching it would move the window instead of clicking.
            .occlude()
            .w(px(24.))
            .h(px(22.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .text_color(c(if enabled { TEXT_SOFT } else { DISABLED }))
            .when(enabled, |d| {
                d.cursor_pointer().hover(|s| s.bg(c(CONTROL_BG)))
            })
            .child(Icon::new(icon).with_size(px(14.)))
    };

    TitleBar::new()
        .pl(px(0.))
        .bg(c(WINDOW))
        .border_b_0()
        .child(
            h_flex()
                .w(px(SIDEBAR_WIDTH))
                .h_full()
                .flex_none()
                .pl(px(LEFT_INSET))
                .pr(px(8.))
                .gap(px(4.))
                .bg(c(SIDEBAR))
                .border_r_1()
                .border_color(c(BORDER_SOFT))
                .child(logo(18.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ml(px(5.))
                        .font_weight(FontWeight::BOLD)
                        .text_size(px(13.))
                        .text_color(c(TEXT))
                        .child("Orrery"),
                )
                .child(
                    nav_btn(
                        "nav-back",
                        "Back",
                        if cfg!(target_os = "macos") {
                            "Meta+["
                        } else {
                            "Alt+Left"
                        },
                        IconName::ArrowLeft,
                        can_back,
                    )
                    .when(can_back, |d| {
                        d.on_click(|_, window, cx| window.dispatch_action(Box::new(GoBack), cx))
                    }),
                )
                .child(
                    nav_btn(
                        "nav-forward",
                        "Forward",
                        if cfg!(target_os = "macos") {
                            "Meta+]"
                        } else {
                            "Alt+Right"
                        },
                        IconName::ArrowRight,
                        can_forward,
                    )
                    .when(can_forward, |d| {
                        d.on_click(|_, window, cx| window.dispatch_action(Box::new(GoForward), cx))
                    }),
                ),
        )
        .child(div().flex_1().h_full())
}
