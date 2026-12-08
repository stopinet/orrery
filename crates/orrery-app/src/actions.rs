//! The action buttons (reconcile, suspend and resume a Flux object, restart a
//! workload, delete a pod) of the detail page and the Flux overview, the
//! dialog that confirms each one and the switch that allows changes to a
//! production cluster. The command palette opens the same dialog.
//!
//! What each action sends is decided in [`orrery_core::actions`]; this module
//! asks the user and reports the outcome. Production clusters stay read-only
//! until the user types the context name, for as long as Orrery runs.

use std::cell::Cell;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::actions::{self, Action};
use orrery_core::time::{format_rfc3339, now_unix};
use orrery_core::{ClusterId, Object};

use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

/// The header's right side: a production badge with its Allow / Lock switch
/// and a button per action `obj` offers, greyed out with the reason when the
/// cluster or the object cannot take it.
pub fn header_controls(
    state: &Entity<AppState>,
    obj: Option<&Arc<Object>>,
    cluster: &ClusterId,
    cx: &App,
) -> Div {
    let manager = state.read(cx).manager.clone();
    let offered = obj.map(|o| actions::available(o)).unwrap_or_default();
    let allowed = manager.changes_allowed(cluster);
    // Allowing changes is offered only where one of them could then be made
    // (an action, or editing the YAML).
    let could_act = obj.is_some_and(|o| {
        offered
            .iter()
            .any(|a| a.blocked(o).is_none() && manager.denied(&o.key, *a).is_none())
            || manager.edit_denied(&o.key).is_none()
    });

    let mut row = h_flex().gap(px(8.)).flex_wrap();
    if actions::needs_unlock(cluster) {
        row = row.child(badge(allowed).h(px(32.)).px(px(12.)).rounded(px(8.)));
        // Lock is always at hand while changes are allowed; allowing them is
        // offered where there is something to change.
        if allowed {
            row = row.child(lock_btn(state, cluster, "act-lock"));
        } else if could_act {
            let state = state.clone();
            let id = cluster.clone();
            row = row.child(
                btn("act-unlock", "Allow changes…").on_click(move |_, window, cx| {
                    open_unlock(state.clone(), id.clone(), window, cx)
                }),
            );
        }
    }
    let Some(obj) = obj else {
        return row;
    };
    for action in offered {
        let id = SharedString::from(format!("act-{}", action.label()));
        row = row.child(action_btn(state, obj, action, id, cx));
    }
    row
}

/// Why `action` cannot be made on `obj` right now, if so: the cluster is
/// read-only or not connected, the object cannot take it, or the user's
/// account may not (asked of the cluster in the background).
pub fn why_not(
    state: &Entity<AppState>,
    obj: &Object,
    action: Action,
    cx: &App,
) -> Option<SharedString> {
    let manager = &state.read(cx).manager;
    manager
        .change_blocked(&obj.key.cluster)
        .or_else(|| action.blocked(obj))
        .map(SharedString::from)
        .or_else(|| manager.denied(&obj.key, action).map(SharedString::from))
}

/// A button that asks to confirm `action` on `obj`, or greyed out with the
/// reason as its tooltip.
pub fn action_btn(
    state: &Entity<AppState>,
    obj: &Arc<Object>,
    action: Action,
    id: impl Into<ElementId>,
    cx: &App,
) -> Stateful<Div> {
    match why_not(state, obj, action, cx) {
        Some(why) => disabled_btn(id, action.label()).tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(why.clone()).build(window, cx)
        }),
        None => {
            let state = state.clone();
            let obj = obj.clone();
            btn(id, action.label()).on_click(move |_, window, cx| {
                open_confirm(state.clone(), obj.clone(), action, window, cx);
            })
        }
    }
}

/// The cluster hub's production badge, with Lock while changes are allowed.
pub fn production_badge(state: &Entity<AppState>, cluster: &ClusterId, cx: &App) -> Div {
    let allowed = state.read(cx).manager.changes_allowed(cluster);
    h_flex()
        .gap(px(6.))
        .child(badge(allowed))
        .when(allowed, |d| {
            d.child(
                lock_btn(
                    state,
                    cluster,
                    SharedString::from(format!("hub-lock-{cluster}")),
                )
                .h(px(22.))
                .px(px(8.))
                .text_size(px(11.5)),
            )
        })
}

fn badge(allowed: bool) -> Div {
    if allowed {
        pill("Production · changes allowed", c(WARNING), c(WARNING_BG))
    } else {
        pill("Production · read-only", c(DANGER_TEXT), c(DANGER_BG))
    }
}

fn lock_btn(
    state: &Entity<AppState>,
    cluster: &ClusterId,
    id: impl Into<ElementId>,
) -> Stateful<Div> {
    let state = state.clone();
    let cluster = cluster.clone();
    btn(id, "Lock").on_click(move |_, _, cx| {
        state.update(cx, |s, cx| s.lock(&cluster, cx));
    })
}

/// Asks before sending `action`: what it does, where, and the exact change.
pub fn open_confirm(
    state: Entity<AppState>,
    obj: Arc<Object>,
    action: Action,
    window: &mut Window,
    cx: &mut App,
) {
    let key = obj.key.clone();
    let kind = key.kind.meta().kind;
    let title = action.title(&obj);
    let owner = action
        .owner_key(&obj)
        .and_then(|k| state.read(cx).store.get(&k));
    let explain = action.explain(&obj, owner.as_deref());
    // The time shown is the time of the dialog; the request takes the time
    // it is sent.
    let change = action
        .request(&obj, &format_rfc3339(now_unix()))
        .describe(&key);
    window.open_dialog(cx, move |dialog, _, _| {
        let place = h_flex()
            .gap(px(8.))
            .text_size(px(12.5))
            .text_color(c(LABEL))
            .child(cluster_dot(&key.cluster, 8.))
            .child(mono().child(key.cluster.to_string()))
            .when_some(key.namespace.clone(), |d, ns| {
                d.child("/").child(ns.to_string())
            })
            .child("/")
            .child(
                mono()
                    .text_color(c(TEXT_SOFT))
                    .child(format!("{kind} {}", key.name)),
            )
            .when(key.cluster.is_production(), |d| {
                d.child(pill("Production", c(DANGER_TEXT), c(DANGER_BG)))
            });
        let confirm = {
            let state = state.clone();
            let obj = obj.clone();
            let id = SharedString::from("act-confirm");
            let b = if action.destructive() {
                danger_btn(id, action.label())
            } else {
                primary_btn(id, action.label())
            };
            b.on_click(move |_, window, cx| {
                window.close_dialog(cx);
                send(&state, &obj, action, window, cx);
            })
        };
        dialog
            .title(title.clone())
            .w(px(560.))
            // Only a click on the button sends; Enter does not close it either.
            .on_ok(|_, _, _| false)
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(place)
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(c(TEXT_SOFT))
                            .child(explain.clone()),
                    )
                    .child(caption("Change sent to the cluster"))
                    .child(
                        mono()
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(c(CODE))
                            .border_1()
                            .border_color(c(BORDER_SOFT))
                            .text_size(px(12.))
                            .text_color(c(TEXT_SOFT))
                            .whitespace_normal()
                            .children(change.lines().map(|l| div().child(l.to_string()))),
                    ),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(btn("act-cancel", "Cancel").on_click(|_, window, cx| {
                        window.close_dialog(cx);
                    }))
                    .child(confirm),
            )
    });
}

/// Sends the change and reports the cluster's answer as a notification.
fn send(state: &Entity<AppState>, obj: &Object, action: Action, window: &mut Window, cx: &mut App) {
    let rx = state.read(cx).manager.act(obj, action);
    let what = format!(
        "{} {} on {}",
        obj.key.kind.meta().kind,
        obj.key.name,
        obj.key.cluster
    );
    window
        .spawn(cx, async move |cx| {
            let result = rx.await.unwrap_or_else(|_| {
                Err("The request was cancelled before the cluster answered".into())
            });
            let note = match result {
                Ok(()) => Notification::success(what).title(action.done()),
                Err(e) => Notification::error(e)
                    .title(format!("{} failed: {what}", action.label()))
                    .autohide(false),
            };
            let _ = cx.update(|window, cx| window.push_notification(note, cx));
        })
        .detach();
}

/// Allows changes to a production cluster once its context name is typed.
pub fn open_unlock(state: Entity<AppState>, cluster: ClusterId, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| UnlockForm::new(state, cluster, window, cx));
    let first = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            let input = form.read(cx).input.clone();
            input.update(cx, |i, cx| i.focus(window, cx));
        }
        dialog
            .title("Allow changes to a production cluster?")
            .w(px(520.))
            // Enter allows only when the name matches (see `UnlockForm`), so
            // the dialog's own confirm must not close it.
            .on_ok(|_, _, _| false)
            .child(form.clone())
    });
}

struct UnlockForm {
    state: Entity<AppState>,
    cluster: ClusterId,
    input: Entity<InputState>,
    _sub: Subscription,
}

impl UnlockForm {
    fn new(
        state: Entity<AppState>,
        cluster: ClusterId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.allow(window, cx),
                _ => {}
            },
        );
        Self {
            state,
            cluster,
            input,
            _sub: sub,
        }
    }

    fn matches(&self, cx: &App) -> bool {
        actions::unlock_matches(&self.cluster, &self.input.read(cx).value())
    }

    fn allow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.matches(cx) {
            let id = self.cluster.clone();
            self.state.update(cx, |s, cx| s.allow_changes(&id, cx));
            window.close_dialog(cx);
        }
    }
}

impl Render for UnlockForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ok = self.matches(cx);
        v_flex()
            .gap(px(12.))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(cluster_dot(&self.cluster, 10.))
                    .child(
                        mono()
                            .text_size(px(13.))
                            .text_color(c(TEXT))
                            .child(self.cluster.to_string()),
                    )
                    .child(pill("Production", c(DANGER_TEXT), c(DANGER_BG))),
            )
            .child(div().text_size(px(13.)).text_color(c(TEXT_SOFT)).child(
                "Reconcile, Suspend, Resume, Restart, Delete pod and pod shells become \
                         available for this cluster until you lock it again or quit Orrery. \
                         Each change still asks first; locking closes open shells.",
            ))
            .child(caption("Type the context name to confirm"))
            .child(Input::new(&self.input))
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(btn("unlock-cancel", "Cancel").on_click(|_, window, cx| {
                        window.close_dialog(cx);
                    }))
                    .child(if ok {
                        danger_btn("unlock-ok", "Allow changes")
                            .on_click(cx.listener(|this, _, window, cx| this.allow(window, cx)))
                    } else {
                        disabled_btn("unlock-ok", "Allow changes")
                    }),
            )
    }
}
