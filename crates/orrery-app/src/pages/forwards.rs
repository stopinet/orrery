//! Port-forwards: a pod's Ports card (Forward per declared TCP port) and the
//! rows that show a running forward, on the pod's page and on Connections.
//!
//! Forwards belong to the cluster manager, so they keep running while you
//! browse elsewhere, until stopped or Orrery quits. They listen on 127.0.0.1
//! only. A forward reads and writes whatever the pod's port serves, but
//! changes nothing in the cluster itself, so it needs no Allow changes; the
//! account must still be allowed to forward.

use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::Object;
use orrery_kube::ForwardInfo;

use crate::nav::Page;
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

/// The pod's declared TCP ports, each with Forward or its running forward.
/// `None` when the pod declares none and has no forward.
pub fn ports_card(state: &Entity<AppState>, pod: &Object, cx: &App) -> Option<Div> {
    let manager = state.read(cx).manager.clone();
    let info = pod.pod()?;
    let forwards: Vec<ForwardInfo> = manager
        .forwards()
        .into_iter()
        .filter(|f| f.pod == pod.key)
        .collect();
    let mut ports: Vec<(u16, Option<String>, String)> = info
        .containers
        .iter()
        .filter(|c| c.serves())
        .flat_map(|c| {
            c.ports
                .iter()
                .map(|p| (p.port, p.name.clone(), c.name.clone()))
        })
        .collect();
    ports.sort_by_key(|p| p.0);
    ports.dedup_by_key(|p| p.0);
    if ports.is_empty() && forwards.is_empty() {
        return None;
    }
    let blocked = manager.forward_blocked(&pod.key).map(SharedString::from);
    // Containers are named only when there is more than one.
    let many = info.containers.iter().filter(|c| c.serves()).count() > 1;
    let mut card = card().child(
        div()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .child("Ports"),
    );
    for (port, name, container) in &ports {
        let label = match name {
            Some(n) => format!("{port} · {n}"),
            None => port.to_string(),
        };
        // A forwarded port shows its forward instead of Forward, so it is not
        // forwarded twice by accident.
        let running = forwards.iter().find(|f| f.port == *port);
        let right = match (running, &blocked) {
            (Some(f), _) => forward_controls(state, f, false),
            (None, Some(why)) => {
                let why = why.clone();
                h_flex().child(
                    small(disabled_btn(
                        SharedString::from(format!("fwd-{port}")),
                        "Forward",
                    ))
                    .tooltip(move |window, cx| Tooltip::new(why.clone()).build(window, cx)),
                )
            }
            (None, None) => {
                let (state, key, port) = (state.clone(), pod.key.clone(), *port);
                h_flex().child(
                    small(btn(SharedString::from(format!("fwd-{port}")), "Forward")).on_click(
                        move |_, window, cx| {
                            let result = state.read(cx).manager.start_forward(&key, port, None);
                            if let Err(e) = result {
                                let note = Notification::error(e)
                                    .title(format!("Could not forward port {port}"))
                                    .autohide(false);
                                window.push_notification(note, cx);
                            }
                        },
                    ),
                )
            }
        };
        card = card.child(
            v_flex()
                .gap(px(4.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .justify_between()
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .min_w_0()
                                .child(mono().text_size(px(12.5)).child(label))
                                .when(many, |d| {
                                    d.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(c(LABEL))
                                            .child(container.clone()),
                                    )
                                }),
                        )
                        .child(right),
                )
                .children(running.and_then(error_line)),
        );
    }
    // Forwards to ports the pod does not declare (any longer).
    for f in forwards
        .iter()
        .filter(|f| !ports.iter().any(|p| p.0 == f.port))
    {
        card = card.child(forward_row(state, f, false));
    }
    Some(card)
}

fn small(b: Stateful<Div>) -> Stateful<Div> {
    b.h(px(24.)).px(px(8.)).text_size(px(12.))
}

/// A running forward: where to connect, its connections and last failure,
/// with Open, Copy and Stop. `with_pod` names the pod (as a link) too.
pub fn forward_row(state: &Entity<AppState>, f: &ForwardInfo, with_pod: bool) -> Div {
    let mut row = h_flex().gap(px(8.)).flex_wrap().text_size(px(12.5));
    if with_pod {
        let (state, key) = (state.clone(), f.pod.clone());
        row = row.child(
            div()
                .id(SharedString::from(format!("fwd-pod-{}", f.id)))
                .text_color(c(LINK))
                .cursor_pointer()
                .child(format!(
                    "{}/{}",
                    f.pod.namespace.as_deref().unwrap_or_default(),
                    f.pod.name
                ))
                .on_click(move |_, _, cx| {
                    let page = Page::Detail(key.clone());
                    state.update(cx, |s, cx| s.navigate(page, cx));
                }),
        );
    }
    v_flex()
        .gap(px(4.))
        .child(row.child(forward_controls(state, f, true)))
        .children(error_line(f))
}

/// A dot (green, or amber after a failure), the local address and the open
/// connections, then Open, Copy and Stop.
fn forward_controls(state: &Entity<AppState>, f: &ForwardInfo, with_port: bool) -> Div {
    let address = f.local.to_string();
    let url = format!("http://{address}");
    let id = f.id;
    let connections = match f.connections {
        0 => "idle".to_string(),
        1 => "1 connection".to_string(),
        n => format!("{n} connections"),
    };
    let target = if with_port {
        format!("{address} → {}", f.port)
    } else {
        address.clone()
    };
    let state = state.clone();
    h_flex()
        .gap(px(8.))
        .text_size(px(12.5))
        .child(
            div()
                .size(px(7.))
                .rounded_full()
                .bg(c(if f.error.is_some() { WARNING } else { OK })),
        )
        .child(mono().child(target))
        .child(div().text_color(c(MUTED)).child(connections))
        .child(
            small(btn(SharedString::from(format!("fwd-open-{id}")), "Open"))
                .on_click(move |_, _, cx| cx.open_url(&url)),
        )
        .child(
            small(btn(SharedString::from(format!("fwd-copy-{id}")), "Copy")).on_click(
                move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(address.clone())),
            ),
        )
        .child(
            small(btn(SharedString::from(format!("fwd-stop-{id}")), "Stop"))
                .on_click(move |_, _, cx| state.read(cx).manager.stop_forward(id)),
        )
}

/// The last connection's failure, under the forward.
fn error_line(f: &ForwardInfo) -> Option<Div> {
    let e = f.error.clone()?;
    Some(
        div()
            .pl(px(15.))
            .text_size(px(11.5))
            .text_color(c(WARNING))
            .line_clamp(2)
            .child(e),
    )
}
