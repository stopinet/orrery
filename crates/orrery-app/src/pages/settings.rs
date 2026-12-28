//! Settings: appearance theme, kubeconfig sources, startup defaults, and
//! configuration/log folder shortcuts.

use std::path::PathBuf;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::settings::ThemeMode;
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

pub struct SettingsPage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl SettingsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self { state, _observe }
    }

    fn render_appearance(&self, cx: &mut Context<Self>) -> Div {
        let active = crate::settings::theme_mode(cx);
        let mut choices = h_flex().gap(px(8.));
        for mode in ThemeMode::ALL {
            let on = mode == active;
            choices = choices.child(
                btn(
                    SharedString::from(format!("theme-{}", mode.as_str())),
                    mode.label(),
                )
                .aria_selected(on)
                .h(px(32.))
                .px(px(14.))
                .when(on, |b| b.bg(c(SELECTED_BG)).border_color(c(ACCENT)))
                .on_click(move |_, window, cx| {
                    crate::settings::set_theme(mode, window, cx);
                }),
            );
        }
        card()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Appearance"),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(c(MUTED))
                    .child("Choose Orrery's colour palette, or follow your operating system."),
            )
            .child(choices)
    }

    fn render_kubeconfigs(&self, cx: &mut Context<Self>) -> Div {
        let (sources, errors, manager) = {
            let s = self.state.read(cx);
            (
                s.sources.clone(),
                s.manager.kubeconfig_errors(),
                s.manager.clone(),
            )
        };
        let extras = crate::settings::extra_kubeconfigs(cx);

        let mut card = card()
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Kubeconfig files"),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                btn("settings-reload-kubeconfig", "Reload now")
                                    .h(px(28.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        crate::settings::reload_kubeconfig(
                                            this.state.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                btn("settings-add-kubeconfig", "Add kubeconfig…")
                                    .h(px(28.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        crate::settings::prompt_add_kubeconfig(
                                            this.state.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(div().text_size(px(12.5)).text_color(c(MUTED)).child(
                "Orrery merges KUBECONFIG (or ~/.kube/config) with any extra files below \
                         and reloads automatically when they change. Only file paths are saved.",
            ));

        if sources.is_empty() {
            card = card.child(
                div()
                    .text_size(px(12.5))
                    .text_color(c(MUTED))
                    .child("No kubeconfig files loaded."),
            );
        } else {
            let mut list = v_flex().gap(px(6.));
            for src in &sources {
                list = list.child(
                    h_flex()
                        .gap(px(8.))
                        .child(div().size(px(6.)).rounded_full().bg(c(OK)).flex_none())
                        .child(
                            mono()
                                .text_size(px(12.))
                                .text_color(c(TEXT_SOFT))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(src.clone()),
                        ),
                );
            }
            card = card.child(list);
        }

        if !extras.is_empty() {
            let mut extra_list = v_flex()
                .gap(px(6.))
                .pt(px(6.))
                .child(caption("Added in Orrery"));
            for (i, path) in extras.into_iter().enumerate() {
                let display = path.display().to_string();
                let mgr = manager.clone();
                extra_list = extra_list.child(
                    h_flex()
                        .justify_between()
                        .gap(px(10.))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(c(CONTROL_BG))
                        .border_1()
                        .border_color(c(ROW_BORDER))
                        .child(
                            mono()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(display),
                        )
                        .child(
                            div()
                                .id(("remove-kubeconfig", i))
                                .text_size(px(12.))
                                .text_color(c(DANGER_TEXT))
                                .cursor_pointer()
                                .child("Remove")
                                .on_click(move |_, window, cx| {
                                    crate::settings::remove_kubeconfig(
                                        path.clone(),
                                        mgr.clone(),
                                        window,
                                        cx,
                                    );
                                }),
                        ),
                );
            }
            card = card.child(extra_list);
        }

        if !errors.is_empty() {
            let mut err_list = v_flex()
                .gap(px(4.))
                .pt(px(6.))
                .child(caption("Parse errors"));
            for err in errors {
                err_list = err_list.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(DANGER_TEXT))
                        .child(err),
                );
            }
            card = card.child(err_list);
        }

        card
    }

    fn render_startup(&self, cx: &App) -> Div {
        let manager = self.state.read(cx).manager.clone();
        let restoring = crate::saved_forwards::restoring(cx);
        card()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Startup & session"),
            )
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(16.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .child("Restore port forwards at start"),
                            )
                            .child(div().text_size(px(12.)).text_color(c(MUTED)).child(
                                "Re-open active port forwards on the same local ports \
                                         the next time Orrery starts.",
                            )),
                    )
                    .child(
                        btn(
                            "settings-restore-forwards",
                            if restoring { "On" } else { "Off" },
                        )
                        .role(Role::Switch)
                        .aria_label("Restore port forwards at start")
                        .aria_toggled(if restoring {
                            accesskit::Toggled::True
                        } else {
                            accesskit::Toggled::False
                        })
                        .h(px(30.))
                        .px(px(14.))
                        .when(restoring, |b| b.bg(c(SELECTED_BG)).border_color(c(ACCENT)))
                        .on_click(move |_, _, cx| {
                            crate::saved_forwards::toggle_restore(&manager, cx);
                        }),
                    ),
            )
            .child(div().text_size(px(12.)).text_color(c(MUTED)).child(
                "Open panes, split width, and window bounds are saved automatically \
                         to layout.json.",
            ))
    }

    fn render_updates(&self, cx: &App) -> Div {
        let auto = crate::settings::auto_update(cx);
        let state = crate::updater::state(cx);
        let mode_summary = crate::updater::install_mode(cx)
            .map(|m| m.summary())
            .unwrap_or("Checks GitHub Releases for new versions.");
        let version = crate::updater::CURRENT_VERSION;
        let busy = matches!(
            state,
            orrery_update::UpdateState::Checking
                | orrery_update::UpdateState::Downloading { .. }
                | orrery_update::UpdateState::Installing { .. }
        );

        let check_button = if busy {
            disabled_btn("settings-check-updates", "Checking…").h(px(28.))
        } else {
            btn("settings-check-updates", "Check for updates")
                .h(px(28.))
                .on_click(|_, _, cx| crate::updater::check_now(cx))
        };

        let mut card = card()
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Updates"),
                            )
                            .child(
                                mono()
                                    .text_size(px(12.))
                                    .text_color(c(MUTED))
                                    .child(format!("v{version}")),
                            ),
                    )
                    .child(check_button),
            )
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(16.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .child(div().text_size(px(13.)).child("Automatic updates"))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c(MUTED))
                                    .child(mode_summary),
                            ),
                    )
                    .child(
                        btn("settings-auto-update", if auto { "On" } else { "Off" })
                            .role(Role::Switch)
                            .aria_label("Automatic updates")
                            .aria_toggled(if auto {
                                accesskit::Toggled::True
                            } else {
                                accesskit::Toggled::False
                            })
                            .h(px(30.))
                            .px(px(14.))
                            .when(auto, |b| b.bg(c(SELECTED_BG)).border_color(c(ACCENT)))
                            .on_click(move |_, _, cx| {
                                crate::settings::set_auto_update(!auto, cx);
                            }),
                    ),
            );

        match state {
            orrery_update::UpdateState::Idle => {}
            orrery_update::UpdateState::Checking => {
                card = card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child("Checking GitHub Releases for updates…"),
                );
            }
            orrery_update::UpdateState::UpToDate => {
                card = card.child(
                    h_flex()
                        .gap(px(8.))
                        .child(div().size(px(6.)).rounded_full().bg(c(OK)).flex_none())
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(c(TEXT_SOFT))
                                .child(format!("Orrery v{version} is up to date.")),
                        ),
                );
            }
            orrery_update::UpdateState::Downloading {
                version: next,
                downloaded,
                total,
            } => {
                let progress = crate::updater::format_progress(downloaded, total);
                card = card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(TEXT_SOFT))
                        .child(format!("Downloading Orrery v{next} ({progress})…")),
                );
            }
            orrery_update::UpdateState::Installing { version: next } => {
                card = card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(TEXT_SOFT))
                        .child(format!("Staging Orrery v{next}…")),
                );
            }
            orrery_update::UpdateState::ReadyToRestart {
                version: next,
                release_url,
                ..
            } => {
                card = card.child(
                    h_flex()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .child(div().size(px(6.)).rounded_full().bg(c(OK)).flex_none())
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(c(TEXT))
                                        .child(format!("Orrery v{next} is ready to install.")),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .child(
                                    btn("settings-update-notes", "Release notes")
                                        .h(px(28.))
                                        .on_click(move |_, _, cx| cx.open_url(&release_url)),
                                )
                                .child(
                                    primary_btn("settings-restart-update", "Restart to update")
                                        .h(px(28.))
                                        .on_click(|_, window, cx| {
                                            crate::updater::restart_to_update(window, cx)
                                        }),
                                ),
                        ),
                );
            }
            orrery_update::UpdateState::UpdateAvailable {
                version: next,
                release_url,
                ..
            } => {
                card = card.child(
                    h_flex()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .child(div().size(px(6.)).rounded_full().bg(c(INFO)).flex_none())
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(c(TEXT))
                                        .child(format!("Orrery v{next} is available.")),
                                ),
                        )
                        .child(
                            btn("settings-open-release", "View release")
                                .h(px(28.))
                                .on_click(move |_, _, cx| cx.open_url(&release_url)),
                        ),
                );
            }
            orrery_update::UpdateState::Failed(err) => {
                card = card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(DANGER_TEXT))
                        .child(format!("Update check failed: {err}")),
                );
            }
        }

        card
    }

    fn render_paths(&self) -> Div {
        let row = |id: &'static str, label: &'static str, path: Option<PathBuf>| {
            let display = path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Unavailable".into());
            h_flex()
                .justify_between()
                .gap(px(12.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(caption(label))
                        .child(
                            mono()
                                .text_size(px(12.))
                                .text_color(c(TEXT_SOFT))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(display.clone()),
                        ),
                )
                .when_some(path, |d, p| {
                    let copy_text = display;
                    d.child(
                        h_flex()
                            .gap(px(6.))
                            .child(
                                btn(SharedString::from(format!("{id}-copy")), "Copy")
                                    .aria_label(format!("Copy {label}"))
                                    .h(px(28.))
                                    .on_click(move |_, window, cx| {
                                        crate::export::copy_text(
                                            copy_text.clone(),
                                            label.to_lowercase(),
                                            window,
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                btn(SharedString::from(format!("{id}-reveal")), "Reveal")
                                    .aria_label(format!("Reveal {label}"))
                                    .h(px(28.))
                                    .on_click(move |_, _, cx| {
                                        cx.reveal_path(&p);
                                    }),
                            ),
                    )
                })
        };
        card()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Files & diagnostics"),
            )
            .child(row("cfg-dir", "Configuration folder", crate::config::dir()))
            .child(row("log-dir", "Log folder", crate::logfile::default_dir()))
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("settings")
            .size_full()
            .overflow_y_scroll()
            .px(px(40.))
            .pt(px(32.))
            .pb(px(48.))
            .gap(px(20.))
            .child(
                v_flex()
                    .child(
                        div()
                            .text_size(px(26.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Settings"),
                    )
                    .child(
                        div()
                            .mt(px(6.))
                            .text_size(px(14.))
                            .text_color(c(MUTED))
                            .child("Appearance, kubeconfig sources, and local application preferences."),
                    ),
            )
            .child(
                v_flex()
                    .max_w(px(760.))
                    .gap(px(16.))
                    .child(self.render_appearance(cx))
                    .child(self.render_kubeconfigs(cx))
                    .child(self.render_startup(cx))
                    .child(self.render_updates(cx))
                    .child(self.render_paths()),
            )
    }
}
