//! Connections: how each cluster is reached. v0.1 lists the per-cluster provider
//! (only Direct exists yet), state and source; configuring Tailscale, NetBird and
//! Cloudflare Access providers comes later (see the design's Connections screen).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;
use orrery_core::SessionState;

use crate::sidebar::state_color;
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

pub struct ConnectionsPage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl ConnectionsPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self { state, _observe }
    }
}

impl ConnectionsPage {
    /// The running port-forwards, of every cluster.
    fn render_forwards(&self, cx: &App) -> Option<Div> {
        let manager = self.state.read(cx).manager.clone();
        let forwards = manager.forwards();
        let restoring = crate::saved_forwards::restoring(cx);
        if forwards.is_empty() && !restoring {
            return None;
        }
        // Whether the forwards come back at the next start.
        let restore = h_flex()
            .id("fwd-restore")
            .h(px(24.))
            .px(px(8.))
            .gap(px(6.))
            .rounded(px(6.))
            .border_1()
            .border_color(c(if restoring { ACCENT } else { CONTROL_BORDER }))
            .bg(c(CONTROL_BG))
            .text_size(px(12.))
            .text_color(c(if restoring { TEXT } else { MUTED }))
            .cursor_pointer()
            .child(if restoring {
                "Restore at start: on"
            } else {
                "Restore at start: off"
            })
            .tooltip(|window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(
                    "On: forwards you start are started again, on the same local ports, \
                     the next time Orrery starts.",
                )
                .build(window, cx)
            })
            .on_click(move |_, _, cx| {
                let running = manager
                    .forwards()
                    .into_iter()
                    .map(|f| crate::saved_forwards::Saved {
                        target: f.target,
                        port: f.port,
                        local: f.local.port(),
                    })
                    .collect();
                crate::saved_forwards::set_restore(!restoring, running, cx);
                cx.refresh_windows();
            });
        let mut card = card().child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Port forwards"),
                )
                .child(restore),
        );
        // Remembered ones that did not come back at this start.
        for (s, why) in crate::saved_forwards::failed(cx) {
            let ns = s.target.namespace.as_deref().unwrap_or_default();
            let what = match s.target.kind {
                orrery_core::Kind::Service => format!("svc/{}", s.target.name),
                _ => s.target.name.to_string(),
            };
            card = card.child(
                h_flex()
                    .gap(px(10.))
                    .child(cluster_chip(&s.target.cluster))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(c(WARNING))
                            .child(format!(
                                "Not restored: {ns}/{what}:{} on 127.0.0.1:{}. {why}",
                                s.port, s.local
                            )),
                    ),
            );
        }
        if forwards.is_empty() {
            card = card.child(
                div()
                    .text_size(px(12.5))
                    .text_color(c(MUTED))
                    .child("None running. Forward a port from a pod's or Service's page."),
            );
        }
        for f in &forwards {
            card = card.child(
                h_flex()
                    .gap(px(10.))
                    .child(cluster_chip(&f.target.cluster))
                    .child(crate::pages::forwards::forward_row(&self.state, f, true)),
            );
        }
        Some(card)
    }
}

impl Render for ConnectionsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let clusters = self.state.read(cx).clusters.clone();
        let th = |label: &'static str, w: Option<f32>| {
            let d = div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(LABEL))
                .child(label);
            match w {
                Some(w) => d.w(px(w)),
                None => d.flex_1(),
            }
        };
        let mut table = v_flex()
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(10.))
            .bg(c(TABLE))
            .child(
                h_flex()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(c(BORDER))
                    .child(th("Cluster", Some(220.)))
                    .child(th("Provider", Some(110.)))
                    .child(th("Local proxy", Some(110.)))
                    .child(th("State", Some(130.)))
                    .child(th("API server", None))
                    .child(th("Kubeconfig", Some(220.))),
            );
        for info in &clusters {
            let (fg, bg) = state_color(info.state);
            let id = info.id.clone();
            let manager = self.state.read(cx).manager.clone();
            let action = match info.state {
                SessionState::AuthExpired => Some("Sign in again"),
                SessionState::Offline | SessionState::Degraded => Some("Retry"),
                _ => None,
            };
            table = table.child(
                h_flex()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(c(ROW_BORDER))
                    .text_size(px(13.))
                    .child(div().w(px(220.)).child(cluster_chip(&info.id)))
                    .child(div().w(px(110.)).child(pill(
                        info.provider.clone(),
                        c(PROVIDER_FG),
                        c(PROVIDER_BG),
                    )))
                    .child(div().w(px(110.)).text_color(c(MUTED)).child("none"))
                    .child(
                        h_flex()
                            .w(px(130.))
                            .gap(px(6.))
                            .child(dot_pill(info.state.label(), c(fg), c(bg)))
                            .children(action.map(|a| {
                                div()
                                    .id(SharedString::from(format!("conn-{id}")))
                                    .text_size(px(12.))
                                    .text_color(c(LINK))
                                    .cursor_pointer()
                                    .child(a)
                                    .on_click(move |_, _, _| {
                                        if a == "Retry" {
                                            manager.retry(&id)
                                        } else {
                                            manager.sign_in(&id)
                                        }
                                    })
                            })),
                    )
                    .child(
                        mono()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(12.))
                            .child(info.server.clone()),
                    )
                    .child(
                        mono()
                            .w(px(220.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(12.))
                            .text_color(c(MUTED))
                            .child(info.source.clone()),
                    ),
            );
        }
        v_flex()
            .id("connections")
            .size_full()
            .overflow_y_scroll()
            .px(px(40.))
            .pt(px(32.))
            .pb(px(48.))
            .gap(px(24.))
            .child(
                v_flex()
                    .child(div().text_size(px(26.)).font_weight(FontWeight::SEMIBOLD).child("Connections"))
                    .child(div().mt(px(6.)).text_size(px(14.)).text_color(c(MUTED)).child(
                        "How each cluster is reached. Every cluster has its own provider; kube-rs always gets its proxy from it.",
                    )),
            )
            .child(table)
            .children(self.render_forwards(cx))
            .child(
                card()
                    .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("More providers"))
                    .child(div().text_size(px(13.)).text_color(c(MUTED)).child(
                        "Tailscale, NetBird and Cloudflare Access providers plug in behind the same interface: \
                         each runs a local SOCKS5 or HTTP proxy for its clusters. They are planned after v0.1.",
                    )),
            )
    }
}
