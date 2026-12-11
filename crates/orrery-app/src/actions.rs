//! The action buttons (reconcile, suspend and resume a Flux object or a
//! CronJob, restart, scale, pause or roll back a workload, run a CronJob now,
//! cordon a node, delete a pod) of the
//! detail page, the Revisions tab and the Flux overview, the
//! dialog that confirms each one and the switch that allows changes to a
//! production cluster. The command palette opens the same dialog.
//!
//! What each action sends is decided in [`orrery_core::actions`]; this module
//! asks the user and reports the outcome. Production clusters stay read-only
//! until the user types the context name, for as long as Orrery runs.

use std::cell::Cell;
use std::sync::Arc;

use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::actions::{self, Action, Arg};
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
    arg_btn(state, obj, action, None, id, action.label(), cx)
}

/// [`action_btn`] for an action made with `arg` (a roll back's revision).
pub fn arg_btn(
    state: &Entity<AppState>,
    obj: &Arc<Object>,
    action: Action,
    arg: Option<Arg>,
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    match why_not(state, obj, action, cx) {
        Some(why) => disabled_btn(id, label)
            .aria_description(why.clone())
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(why.clone()).build(window, cx)
            }),
        None => {
            let state = state.clone();
            let obj = obj.clone();
            btn(id, label).on_click(move |_, window, cx| {
                open_confirm(state.clone(), obj.clone(), action, arg.clone(), window, cx);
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
/// `arg` is what a roll back returns to; a scale asks for the count here.
pub fn open_confirm(
    state: Entity<AppState>,
    obj: Arc<Object>,
    action: Action,
    arg: Option<Arg>,
    window: &mut Window,
    cx: &mut App,
) {
    let form = cx.new(|cx| ConfirmForm::new(state, obj, action, arg, window, cx));
    let first = Cell::new(true);
    let id = window.open_dialog(cx, {
        let form = form.clone();
        move |dialog, window, cx| {
            if first.replace(false)
                && let Some(input) = form.read(cx).replicas.clone()
            {
                input.update(cx, |i, cx| i.focus(window, cx));
            }
            let title = form.read(cx).title(cx);
            dialog
                .title(title)
                .w(px(560.))
                // Only a click on the button sends; Enter does not close it either.
                .on_ok(|_, _, _| false)
                .child(form.clone())
        }
    });
    form.update(cx, |f, _| f.dialog_id = Some(id));
}

/// The confirm dialog's body, redrawn as a scale's count is typed.
struct ConfirmForm {
    state: Entity<AppState>,
    obj: Arc<Object>,
    action: Action,
    /// Given by the caller (a roll back's revision).
    arg: Option<Arg>,
    /// A scale's count, starting at the current desired count.
    replicas: Option<Entity<InputState>>,
    owner: Option<Arc<Object>>,
    /// The time shown is the time of the dialog; the request takes the time
    /// it is sent.
    now: String,
    dialog_id: Option<DialogId>,
    _sub: Option<Subscription>,
}

impl ConfirmForm {
    fn new(
        state: Entity<AppState>,
        obj: Arc<Object>,
        action: Action,
        arg: Option<Arg>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let owner = action
            .owner_key(&obj)
            .and_then(|k| state.read(cx).store.get(&k));
        let (replicas, sub) = if action == Action::Scale && arg.is_none() {
            // Empty when the count is not known, rather than a zero that
            // would stop every pod.
            let desired = obj
                .workload()
                .map(|w| w.desired.to_string())
                .unwrap_or_default();
            let input = cx.new(|cx| InputState::new(window, cx).default_value(desired));
            // Enter does not send: scaling to zero, above all on production,
            // takes a click on the red button.
            let sub = cx.subscribe_in(&input, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify()
                }
            });
            (Some(input), Some(sub))
        } else {
            (None, None)
        };
        Self {
            state,
            obj,
            action,
            arg,
            replicas,
            owner,
            now: format_rfc3339(now_unix()),
            dialog_id: None,
            _sub: sub,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog_id {
            window.close_dialog_by_id(id, cx);
        }
    }

    /// The argument as it stands: the caller's, or the typed count when it
    /// is a whole number in range.
    fn arg(&self, cx: &App) -> Option<Arg> {
        match &self.replicas {
            Some(input) => actions::parse_replicas(&input.read(cx).value()).map(Arg::Replicas),
            None => self.arg.clone(),
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        self.action.title(&self.obj, self.arg(cx).as_ref()).into()
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let arg = self.arg(cx);
        if self
            .action
            .request(&self.obj, &self.now, arg.as_ref())
            .is_none()
        {
            return;
        }
        self.close(window, cx);
        send(&self.state, &self.obj, self.action, arg, window, cx);
    }
}

impl Render for ConfirmForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let key = &self.obj.key;
        let kind = key.kind.meta().kind;
        let arg = self.arg(cx);
        let explain = self
            .action
            .explain(&self.obj, self.owner.as_deref(), arg.as_ref());
        let change = self
            .action
            .request(&self.obj, &self.now, arg.as_ref())
            .map(|r| r.describe(key));
        // Sendable only when there is a request to send: a count typed, a
        // revision with a template.
        let ready = change.is_some();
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
        let label = self.action.label();
        let confirm = if !ready {
            disabled_btn("act-confirm", label)
        } else if self.action.destructive(arg.as_ref()) {
            danger_btn("act-confirm", label)
        } else {
            primary_btn("act-confirm", label)
        }
        .when(ready, |b| {
            b.on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))
        });
        v_flex()
            .gap(px(12.))
            .child(place)
            .when_some(self.replicas.clone(), |d, input| {
                d.child(caption("Replicas"))
                    .child(Input::new(&input))
                    .when(arg.is_none(), |d| {
                        d.child(
                            LiveRegion::new(
                                ("act-replicas-err", cx.entity_id()),
                                format!("A whole number from 0 to {}", actions::MAX_REPLICAS),
                            )
                            .text_size(px(12.))
                            .text_color(c(DANGER_TEXT)),
                        )
                    })
            })
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(c(TEXT_SOFT))
                    .child(explain),
            )
            .when_some(change, |d, change| {
                d.child(caption("Change sent to the cluster")).child(
                    // A roll back sends a whole pod template: it scrolls, so
                    // the buttons stay in view.
                    mono()
                        .id("act-change")
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(c(CODE))
                        .border_1()
                        .border_color(c(BORDER_SOFT))
                        .text_size(px(12.))
                        .text_color(c(TEXT_SOFT))
                        .whitespace_normal()
                        .children(change.lines().map(|l| div().child(l.to_string()))),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        btn("act-cancel", "Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(confirm),
            )
    }
}

/// Sends the change and reports the cluster's answer as a notification.
fn send(
    state: &Entity<AppState>,
    obj: &Object,
    action: Action,
    arg: Option<Arg>,
    window: &mut Window,
    cx: &mut App,
) {
    let rx = state.read(cx).manager.act(obj, action, arg);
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
    let id = window.open_dialog(cx, {
        let form = form.clone();
        move |dialog, window, cx| {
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
        }
    });
    form.update(cx, |f, _| f.dialog_id = Some(id));
}

struct UnlockForm {
    state: Entity<AppState>,
    cluster: ClusterId,
    input: Entity<InputState>,
    dialog_id: Option<DialogId>,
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
            dialog_id: None,
            _sub: sub,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog_id {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn matches(&self, cx: &App) -> bool {
        actions::unlock_matches(&self.cluster, &self.input.read(cx).value())
    }

    fn allow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.matches(cx) {
            let id = self.cluster.clone();
            self.state.update(cx, |s, cx| s.allow_changes(&id, cx));
            self.close(window, cx);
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
                "Every action (reconcile, suspend, resume, pause, restart, scale, roll back, \
                 run now, cordon, delete pod), Edit YAML and pod shells become available \
                 for this cluster until you lock it again or quit Orrery. Each change still \
                 asks first; locking closes open shells.",
            ))
            .child(caption("Type the context name to confirm"))
            .child(Input::new(&self.input))
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        btn("unlock-cancel", "Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(if ok {
                        danger_btn("unlock-ok", "Allow changes")
                            .on_click(cx.listener(|this, _, window, cx| this.allow(window, cx)))
                    } else {
                        disabled_btn("unlock-ok", "Allow changes")
                    }),
            )
    }
}
