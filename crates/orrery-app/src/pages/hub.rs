//! Cluster hub (start screen, matches `Main.dc.html`).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::{ClusterInfo, Kind, SessionState};

use crate::nav::Page;
use crate::sidebar::state_color;
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

pub struct HubPage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl HubPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self { state, _observe }
    }
}

fn summary(clusters: &[ClusterInfo], sources: &[String]) -> String {
    let n = clusters.len();
    let live = clusters
        .iter()
        .filter(|c| c.state == SessionState::Live)
        .count();
    let degraded = clusters
        .iter()
        .filter(|c| c.state == SessionState::Degraded)
        .count();
    let attention = clusters
        .iter()
        .filter(|c| matches!(c.state, SessionState::AuthExpired | SessionState::Offline))
        .count();
    let connecting = clusters
        .iter()
        .filter(|c| c.state == SessionState::Connecting)
        .count();
    let mut parts = vec![format!("{live} live")];
    if degraded > 0 {
        parts.push(format!("{degraded} degraded"));
    }
    if attention > 0 {
        parts.push(format!("{attention} need attention"));
    }
    if connecting > 0 {
        parts.push(format!("{connecting} connecting"));
    }
    let src = match sources {
        [] => "no kubeconfig found".to_string(),
        [one] => short_path(one),
        many => format!("{} kubeconfig files", many.len()),
    };
    format!(
        "{n} {} from {src} · {}",
        if n == 1 { "context" } else { "contexts" },
        parts.join(", ")
    )
}

fn short_path(p: &str) -> String {
    if let Some(home) = std::env::var_os("HOME").map(|h| h.to_string_lossy().to_string())
        && let Some(rest) = p.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    p.to_string()
}

fn host_of(server: &str) -> String {
    server
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

impl HubPage {
    fn card(&self, info: &ClusterInfo, cx: &mut Context<Self>) -> impl IntoElement {
        let (fg, bg) = state_color(info.state);
        let id = info.id.clone();
        let dash = |v: Option<usize>| v.map(fmt_count).unwrap_or_else(|| "–".into());
        let usable = info.state.is_usable();
        let warn_color = match info.warnings {
            Some(n) if n > 0 && usable => c(WARNING),
            _ => c(TEXT),
        };
        let stat = |label: &'static str, value: String, color: Hsla| {
            v_flex().flex_1().child(caption(label)).child(
                div()
                    .mt(px(2.))
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(value),
            )
        };
        let subtitle = [
            info.distribution.clone(),
            Some(host_of(&info.server)),
            info.version
                .clone()
                .map(|v| v.split('+').next().unwrap_or(&v).to_string()),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let (action, action_id): (&str, &str) = match info.state {
            SessionState::Live | SessionState::Degraded => ("Open", "open"),
            SessionState::AuthExpired => ("Sign in again", "signin"),
            SessionState::Offline => ("Retry", "retry"),
            SessionState::Connecting => ("Connecting…", "wait"),
        };
        let open_id = id.clone();
        let open = btn(SharedString::from(format!("hub-{action_id}-{id}")), action)
            .flex_1()
            .justify_center()
            .when(info.state == SessionState::Connecting, |b| {
                b.opacity(0.6).cursor_default()
            })
            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                let beside = e.modifiers().secondary(cx);
                let state = this.state.clone();
                let (st, mgr) = {
                    let s = state.read(cx);
                    (s.info(&open_id).map(|i| i.state), s.manager.clone())
                };
                match st {
                    Some(SessionState::Live | SessionState::Degraded) => {
                        state.update(cx, |s, cx| {
                            s.open(Page::Resources(Kind::Pod), beside, cx);
                            s.select_only(&open_id, cx);
                        })
                    }
                    Some(SessionState::AuthExpired) => mgr.sign_in(&open_id),
                    Some(SessionState::Offline) => mgr.retry(&open_id),
                    _ => {}
                }
            }));

        v_flex()
            .flex_1()
            .min_w_0()
            .border_1()
            .border_color(c(BORDER))
            .bg(c(PANEL))
            .rounded(px(12.))
            .p(px(18.))
            .gap(px(16.))
            .child(
                h_flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(4.))
                            .min_w_0()
                            .child(
                                h_flex().gap(px(8.)).child(cluster_dot(&id, 10.)).child(
                                    mono()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_size(px(15.))
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(id.to_string()),
                                ),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(c(MUTED))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(subtitle),
                            ),
                    )
                    .child(dot_pill(info.state.label(), c(fg), c(bg))),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_start()
                    .child(stat(
                        "Nodes",
                        if usable {
                            dash(info.nodes)
                        } else {
                            "–".into()
                        },
                        c(TEXT),
                    ))
                    .child(stat(
                        "Pods",
                        if usable {
                            dash(info.pods)
                        } else {
                            "–".into()
                        },
                        c(TEXT),
                    ))
                    .child(stat(
                        "Warnings",
                        if usable {
                            dash(info.warnings)
                        } else {
                            "–".into()
                        },
                        warn_color,
                    )),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(pill(info.provider.clone(), c(PROVIDER_FG), c(PROVIDER_BG)))
                    .when(info.production, |d| {
                        d.child(crate::actions::production_badge(&self.state, &info.id, cx))
                    })
                    .when(info.flux, |d| {
                        d.child(pill("Flux", c(MUTED), c(NEUTRAL_BG)))
                    })
                    .when(!info.metrics && usable, |d| {
                        d.child(pill("no metrics-server", c(LABEL), c(NEUTRAL_BG)))
                    }),
            )
            .when_some(
                info.message
                    .clone()
                    .filter(|_| info.state != SessionState::Live),
                |d, msg| {
                    d.child(
                        div()
                            .text_size(px(12.))
                            .text_color(c(if info.state == SessionState::Degraded {
                                WARNING
                            } else {
                                MUTED
                            }))
                            .line_clamp(2)
                            .child(msg),
                    )
                },
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(c(BORDER_SOFT))
                    .pt(px(14.))
                    .child(open),
            )
    }
}

pub fn fmt_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

impl Render for HubPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (clusters, sources) = {
            let s = self.state.read(cx);
            (s.clusters.clone(), s.sources.clone())
        };
        let mut grid = v_flex().gap(px(16.));
        for row in clusters.chunks(3) {
            let mut r = h_flex().items_stretch().gap(px(16.));
            for info in row {
                r = r.child(self.card(info, cx));
            }
            for _ in row.len()..3 {
                r = r.child(div().flex_1());
            }
            grid = grid.child(r);
        }
        if clusters.is_empty() {
            grid = grid.child(empty_state(
                "No kubeconfig contexts",
                "Orrery reads ~/.kube/config or the files listed in KUBECONFIG.",
            ));
        }
        v_flex()
            .id("hub")
            .size_full()
            .overflow_y_scroll()
            .px(px(40.))
            .pt(px(32.))
            .pb(px(48.))
            .gap(px(28.))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_end()
                    .justify_between()
                    .gap(px(16.))
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_size(px(26.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Clusters"),
                            )
                            .child(
                                div()
                                    .mt(px(6.))
                                    .text_size(px(14.))
                                    .text_color(c(MUTED))
                                    .child(summary(&clusters, &sources)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .child(
                                btn("reload-kubeconfig", "Reload")
                                    .h(px(36.))
                                    .px(px(14.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        crate::settings::reload_kubeconfig(
                                            this.state.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                btn("add-kubeconfig", "Add kubeconfig")
                                    .h(px(36.))
                                    .px(px(14.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        crate::settings::prompt_add_kubeconfig(
                                            this.state.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                primary_btn("open-combined", "Open combined view")
                                    .h(px(36.))
                                    .px(px(14.))
                                    .on_click(cx.listener(|this, e: &ClickEvent, _, cx| {
                                        let beside = e.modifiers().secondary(cx);
                                        this.state.update(cx, |s, cx| {
                                            s.open(Page::Resources(Kind::Pod), beside, cx);
                                            s.select_all(cx);
                                        })
                                    })),
                            ),
                    ),
            )
            .child(grid)
    }
}

#[cfg(test)]
mod tests {
    use super::{fmt_count, summary};
    use orrery_core::ClusterId;
    use orrery_core::{ClusterInfo, SessionState};

    #[test]
    fn counts() {
        assert_eq!(fmt_count(1412), "1,412");
        assert_eq!(fmt_count(64), "64");
        assert_eq!(fmt_count(1_000_000), "1,000,000");
    }

    #[test]
    fn summary_text() {
        let mut a = ClusterInfo::new(ClusterId::new("a"));
        a.state = SessionState::Live;
        let mut b = ClusterInfo::new(ClusterId::new("b"));
        b.state = SessionState::AuthExpired;
        let s = summary(&[a, b], &["/x/config".into()]);
        assert_eq!(s, "2 contexts from /x/config · 1 live, 1 need attention");
    }
}
