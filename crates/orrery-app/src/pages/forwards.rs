//! Port-forwards: the Ports card of a pod or Service (Forward per declared
//! TCP port) and the rows that show a running forward, on the object's page
//! and on Connections.
//!
//! Forwards belong to the cluster manager, so they keep running while you
//! browse elsewhere, until stopped or Orrery quits (and come back at the next
//! start when *Restore at start* is on; see [`crate::saved_forwards`]). They
//! listen on 127.0.0.1 only. A forward reads and writes whatever the port
//! serves, but changes nothing in the cluster itself, so it needs no Allow
//! changes; the account must still be allowed to forward. A Service's
//! forward goes to one of its ready pods, chosen for each connection.

use std::cell::Cell;

use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::object::ObjectData;
use orrery_core::{Kind, Object, ObjectKey};
use orrery_kube::ForwardInfo;

use crate::nav::Page;
use crate::saved_forwards;
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

/// A port to offer: its number, name, and the container that declares it
/// (pods with more than one serving container).
struct Offered {
    port: u16,
    name: Option<String>,
    container: Option<String>,
}

/// The TCP ports `obj` declares: a pod's serving containers' ports, or a
/// Service's own ports.
fn offered(obj: &Object) -> Option<Vec<Offered>> {
    let mut ports: Vec<Offered> = match &obj.data {
        ObjectData::Pod(info) => {
            let serving: Vec<_> = info.containers.iter().filter(|c| c.serves()).collect();
            let many = serving.len() > 1;
            serving
                .iter()
                .flat_map(|c| {
                    c.ports.iter().map(move |p| Offered {
                        port: p.port,
                        name: p.name.clone(),
                        container: many.then(|| c.name.clone()),
                    })
                })
                .collect()
        }
        ObjectData::Service(s) => s
            .tcp_ports
            .iter()
            .map(|p| Offered {
                port: p.port,
                name: p.name.clone(),
                container: None,
            })
            .collect(),
        _ => return None,
    };
    ports.sort_by_key(|p| p.port);
    ports.dedup_by_key(|p| p.port);
    Some(ports)
}

/// The declared TCP ports of a pod or Service, each with Forward or its
/// running forward. `None` when it declares none and has no forward.
pub fn ports_card(state: &Entity<AppState>, obj: &Object, cx: &App) -> Option<Div> {
    let manager = state.read(cx).manager.clone();
    let ports = offered(obj)?;
    let forwards: Vec<ForwardInfo> = manager
        .forwards()
        .into_iter()
        .filter(|f| f.target == obj.key)
        .collect();
    if ports.is_empty() && forwards.is_empty() {
        return None;
    }
    let blocked = manager.forward_blocked(&obj.key).map(SharedString::from);
    let mut card = card().child(
        div()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .child("Ports"),
    );
    if obj.key.kind == Kind::Service {
        card = card.child(
            div()
                .text_size(px(11.5))
                .text_color(c(LABEL))
                .child("Each connection goes to one of the Service's ready pods."),
        );
    }
    for p in &ports {
        let label = match &p.name {
            Some(n) => format!("{} · {n}", p.port),
            None => p.port.to_string(),
        };
        // A forwarded port shows its forward instead of Forward, so it is not
        // forwarded twice by accident.
        let running = forwards.iter().find(|f| f.port == p.port);
        let port = p.port;
        let right = match (running, &blocked) {
            (Some(f), _) => forward_controls(state, f, false),
            (None, Some(why)) => {
                let why = why.clone();
                h_flex().child(
                    small(disabled_btn(
                        SharedString::from(format!("fwd-{port}")),
                        "Forward",
                    ))
                    .aria_label(format!("Forward port {port}"))
                    .aria_description(why.clone())
                    .tooltip(move |window, cx| Tooltip::new(why.clone()).build(window, cx)),
                )
            }
            (None, None) => {
                let (s1, k1) = (state.clone(), obj.key.clone());
                let (s2, k2) = (state.clone(), obj.key.clone());
                h_flex()
                    .gap(px(4.))
                    .child(
                        small(btn(SharedString::from(format!("fwd-{port}")), "Forward"))
                            .aria_label(format!("Forward port {port}"))
                            .tooltip(move |window, cx| {
                                Tooltip::new(format!(
                                    "Forward from local port {port} (another if it is taken)"
                                ))
                                .build(window, cx)
                            })
                            .on_click(move |_, window, cx| {
                                if let Err(e) = start(&s1, &k1, port, None, cx) {
                                    let note = Notification::error(e)
                                        .title(format!("Could not forward port {port}"))
                                        .autohide(false);
                                    window.push_notification(note, cx);
                                }
                            }),
                    )
                    .child(
                        small(btn(SharedString::from(format!("fwd-at-{port}")), "…"))
                            .aria_label(format!("Forward port {port} from a chosen local port"))
                            .tooltip(|window, cx| {
                                Tooltip::new("Forward from a local port you choose")
                                    .build(window, cx)
                            })
                            .on_click(move |_, window, cx| {
                                open_local_port(s2.clone(), k2.clone(), port, window, cx)
                            }),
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
                                .when_some(p.container.clone(), |d, container| {
                                    d.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(c(LABEL))
                                            .child(container),
                                    )
                                }),
                        )
                        .child(right),
                )
                .children(running.and_then(error_line)),
        );
    }
    // Forwards to ports it does not declare (any longer).
    for f in forwards
        .iter()
        .filter(|f| !ports.iter().any(|p| p.port == f.port))
    {
        card = card.child(forward_row(state, f, false));
    }
    Some(card)
}

/// Starts a forward the user asked for, and remembers it for the next start
/// when restoring is on.
fn start(
    state: &Entity<AppState>,
    key: &ObjectKey,
    port: u16,
    local: Option<u16>,
    cx: &mut App,
) -> Result<ForwardInfo, String> {
    let info = state.read(cx).manager.start_forward(key, port, local)?;
    saved_forwards::remember(key, port, info.local.port(), cx);
    Ok(info)
}

fn stop(state: &Entity<AppState>, f: &ForwardInfo, cx: &mut App) {
    state.read(cx).manager.stop_forward(f.id);
    saved_forwards::forget(&f.target, f.port, cx);
}

fn small(b: Stateful<Div>) -> Stateful<Div> {
    b.h(px(24.)).px(px(8.)).text_size(px(12.))
}

/// `namespace/name` for a pod, `namespace/svc/name` for a Service.
fn target_label(key: &ObjectKey) -> String {
    let prefix = if key.kind == Kind::Service {
        "svc/"
    } else {
        ""
    };
    format!(
        "{}/{prefix}{}",
        key.namespace.as_deref().unwrap_or_default(),
        key.name
    )
}

/// A running forward: where to connect, its connections and last failure,
/// with Open, Copy and Stop. `with_target` names the pod or Service (as a
/// link) too.
pub fn forward_row(state: &Entity<AppState>, f: &ForwardInfo, with_target: bool) -> Div {
    let mut row = h_flex().gap(px(8.)).flex_wrap().text_size(px(12.5));
    if with_target {
        let (state, key) = (state.clone(), f.target.clone());
        let label = target_label(&f.target);
        row = row.child(
            div()
                .id(SharedString::from(format!("fwd-target-{}", f.id)))
                .role(Role::Link)
                .aria_label(label.clone())
                .text_color(c(LINK))
                .cursor_pointer()
                .child(label)
                .on_click(move |e: &ClickEvent, _, cx| {
                    let page = Page::Detail(key.clone());
                    let beside = e.modifiers().secondary(cx);
                    state.update(cx, |s, cx| s.open(page, beside, cx));
                }),
        );
    }
    v_flex()
        .gap(px(4.))
        .child(row.child(forward_controls(state, f, true)))
        .children(error_line(f))
}

/// A dot (green, or amber after a failure), the local address and the open
/// connections (and the pod a Service's went to), then Open, Copy and Stop.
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
    let f = f.clone();
    h_flex()
        .gap(px(8.))
        .text_size(px(12.5))
        .child(
            div()
                .size(px(7.))
                .rounded_full()
                .bg(c(if f.error.is_some() { WARNING } else { OK })),
        )
        .child(mono().child(target.clone()))
        .child(div().text_color(c(MUTED)).child(connections))
        .when_some(f.via.clone(), |d, pod| {
            d.child(div().text_color(c(MUTED)).child(format!("via {pod}")))
        })
        .child(
            small(btn(SharedString::from(format!("fwd-open-{id}")), "Open"))
                .aria_label(format!("Open forward {address}"))
                .on_click(move |_, _, cx| cx.open_url(&url)),
        )
        .child(
            small(btn(SharedString::from(format!("fwd-copy-{id}")), "Copy"))
                .aria_label(format!("Copy forward address {address}"))
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(address.clone()))
                }),
        )
        .child(
            small(btn(SharedString::from(format!("fwd-stop-{id}")), "Stop"))
                .aria_label(format!("Stop forward {target}"))
                .on_click(move |_, _, cx| stop(&state, &f, cx)),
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

/// A local port as typed: a number from 1 to 65535, or 0 for any free one.
fn parse_local_port(text: &str) -> Result<u16, String> {
    text.trim()
        .parse::<u16>()
        .map_err(|_| "A port is a number from 1 to 65535 (0: any free port)".to_string())
}

/// Asks which local port to forward `port` of `key` from.
fn open_local_port(
    state: Entity<AppState>,
    key: ObjectKey,
    port: u16,
    window: &mut Window,
    cx: &mut App,
) {
    let form = cx.new(|cx| LocalPortForm::new(state, key, port, window, cx));
    let first = Cell::new(true);
    let id = window.open_dialog(cx, {
        let form = form.clone();
        move |dialog, window, cx| {
            if first.replace(false) {
                let input = form.read(cx).input.clone();
                input.update(cx, |i, cx| i.focus(window, cx));
            }
            dialog
                .title(format!("Forward port {port}"))
                .w(px(420.))
                .on_ok(|_, _, _| false)
                .child(form.clone())
        }
    });
    form.update(cx, |f, _| f.dialog_id = Some(id));
}

struct LocalPortForm {
    state: Entity<AppState>,
    key: ObjectKey,
    port: u16,
    input: Entity<InputState>,
    error: Option<String>,
    dialog_id: Option<DialogId>,
    _sub: Subscription,
}

impl LocalPortForm {
    fn new(
        state: Entity<AppState>,
        key: ObjectKey,
        port: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(port.to_string(), window, cx);
            input
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.forward(window, cx),
                _ => {}
            },
        );
        Self {
            state,
            key,
            port,
            input,
            error: None,
            dialog_id: None,
            _sub: sub,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog_id {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = parse_local_port(&self.input.read(cx).value())
            .and_then(|local| start(&self.state, &self.key, self.port, Some(local), cx));
        match result {
            Ok(_) => self.close(window, cx),
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }
}

impl Render for LocalPortForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(c(TEXT_SOFT))
                    .child(format!(
                        "Forwards 127.0.0.1 to port {} of {}. 0 picks any free port.",
                        self.port,
                        target_label(&self.key)
                    )),
            )
            .child(caption("Local port"))
            .child(Input::new(&self.input))
            .when_some(self.error.clone(), |d, e| {
                d.child(
                    LiveRegion::new(("fwd-error", cx.entity_id()), e)
                        .assertive()
                        .text_size(px(12.))
                        .text_color(c(WARNING)),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        btn("fwd-cancel", "Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        primary_btn("fwd-ok", "Forward")
                            .on_click(cx.listener(|this, _, window, cx| this.forward(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn local_ports_are_numbers() {
        assert_eq!(parse_local_port(" 8080 "), Ok(8080));
        assert_eq!(parse_local_port("0"), Ok(0));
        assert!(parse_local_port("65536").is_err());
        assert!(parse_local_port("http").is_err());
        assert!(parse_local_port("").is_err());
    }
}
