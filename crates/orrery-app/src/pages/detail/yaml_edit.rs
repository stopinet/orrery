//! Editing an object's YAML on the YAML tab.
//!
//! Edit fetches the object afresh and opens it in the editor without the
//! fields the server owns (see [`orrery_core::edit`]). *Review changes*
//! checks the text, asks the cluster to try it without storing anything (a
//! dry run, so its validation and admission webhooks answer before
//! anything changes) and shows the diff; *Save* sends it. The update
//! carries the resource version the edit started from, so a change made
//! meanwhile by someone else is refused, not overwritten: *Reload and keep
//! my edits* takes the newer object as the base, and the diff then shows
//! whatever the edit would undo of it.
//!
//! Production clusters stay read-only until changes are allowed, as for
//! every other change.

use std::ops::Range;

use gpui_kit::component::notification::Notification;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::edit;
use serde_json::Value;

use super::DetailPage;
use crate::actions::open_unlock;
use crate::pages::diffview::DiffView;
use crate::theme::*;
use crate::widgets::*;

/// The YAML tab while its object is being edited.
pub(super) struct Editing {
    /// The whole object the edit is against, as fetched.
    base: Value,
    stage: Stage,
    /// Why the last step was refused.
    error: Option<String>,
    /// The refusal was a change made meanwhile (offer to rebase).
    stale: bool,
}

enum Stage {
    /// Fetching the object to edit.
    Starting,
    Typing,
    /// The dry run is out.
    Checking,
    /// Fetching the newer object to continue against (the text is kept).
    Reloading,
    Review(Reviewed),
    Saving(Reviewed),
}

struct Reviewed {
    body: Value,
    view: DiffView,
}

impl Editing {
    /// Whether the editor takes typing.
    pub(super) fn typing(&self) -> bool {
        matches!(self.stage, Stage::Typing)
    }

    fn reviewed(&self) -> Option<&Reviewed> {
        match &self.stage {
            Stage::Review(r) | Stage::Saving(r) => Some(r),
            _ => None,
        }
    }

    fn refused(&mut self, why: String) {
        self.stale = why == orrery_kube::CHANGED_MEANWHILE;
        self.error = Some(why);
        self.stage = Stage::Typing;
    }
}

impl DetailPage {
    /// The view toolbar's Edit button: greyed out with the reason when the
    /// object cannot be edited now, or *Allow changes…* on a production
    /// cluster that is still read-only.
    pub(super) fn edit_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let manager = self.state.read(cx).manager.clone();
        let cluster = &self.key.cluster;
        let locked = orrery_core::actions::needs_unlock(cluster)
            && !manager.changes_allowed(cluster)
            && manager.edit_denied(&self.key).is_none();
        if locked {
            let (state, id) = (self.state.clone(), cluster.clone());
            return btn("yaml-unlock", "Allow changes…")
                .h(px(30.))
                .on_click(move |_, window, cx| open_unlock(state.clone(), id.clone(), window, cx))
                .into_any_element();
        }
        match manager.edit_blocked(&self.key) {
            Some(why) => {
                let why = SharedString::from(why);
                disabled_btn("yaml-edit", "Edit")
                    .h(px(30.))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(why.clone()).build(window, cx)
                    })
                    .into_any_element()
            }
            None => btn("yaml-edit", "Edit")
                .h(px(30.))
                .on_click(cx.listener(|this, _, window, cx| this.start_edit(window, cx)))
                .into_any_element(),
        }
    }

    fn start_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit = Some(Editing {
            base: Value::Null,
            stage: Stage::Starting,
            error: None,
            stale: false,
        });
        let rx = self.state.read(cx).manager.fetch_object(&self.key);
        self._edit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let fetched = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let _ = this.update_in(cx, |p, window, cx| {
                let started = fetched.and_then(|v| edit::start(&v).map(|text| (v, text)));
                match started {
                    Ok((base, text)) => {
                        p.editor.update(cx, |e, cx| e.set_value(text, window, cx));
                        if let Some(e) = &mut p.edit {
                            e.base = base;
                            e.stage = Stage::Typing;
                        }
                    }
                    Err(why) => {
                        p.edit = None;
                        window.push_notification(
                            Notification::error(why)
                                .title("Cannot edit")
                                .autohide(false),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit = None;
        self._edit_task = None;
        self.sync_editor(window, cx);
        cx.notify();
    }

    /// Checks the text and asks the cluster to try it (a dry run).
    fn review_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let Some(e) = &mut self.edit else {
            return;
        };
        let prepared = match edit::prepare(&self.key, &e.base, &text) {
            Ok(p) => p,
            Err(why) => {
                e.refused(why);
                cx.notify();
                return;
            }
        };
        e.error = None;
        e.stage = Stage::Checking;
        let rx = self
            .state
            .read(cx)
            .manager
            .update_object(&self.key, prepared.body.clone(), true);
        let theme = DiffView::theme(cx);
        self._edit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let checked = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let highlighted = match checked {
                Ok(()) => {
                    let diff = prepared.diff;
                    let view = cx
                        .background_executor()
                        .spawn(async move { DiffView::with_theme(diff, &theme) })
                        .await;
                    Ok(view)
                }
                Err(why) => Err(why),
            };
            let _ = this.update(cx, |p, cx| {
                if let Some(e) = &mut p.edit
                    && matches!(e.stage, Stage::Checking)
                {
                    match highlighted {
                        Ok(view) => {
                            e.stage = Stage::Review(Reviewed {
                                body: prepared.body,
                                view,
                            })
                        }
                        Err(why) => e.refused(why),
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn back_to_typing(&mut self, cx: &mut Context<Self>) {
        if let Some(e) = &mut self.edit {
            e.stage = Stage::Typing;
        }
        cx.notify();
    }

    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = &mut self.edit else {
            return;
        };
        // Only from Review (a second click lands before Save is redrawn
        // as Saving…).
        if !matches!(e.stage, Stage::Review(_)) {
            return;
        }
        let Stage::Review(reviewed) = std::mem::replace(&mut e.stage, Stage::Typing) else {
            return;
        };
        let rx = self
            .state
            .read(cx)
            .manager
            .update_object(&self.key, reviewed.body.clone(), false);
        e.stage = Stage::Saving(reviewed);
        let what = format!("{} {}", self.key.kind.meta().kind, self.key.name);
        self._edit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let saved = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let _ = this.update_in(cx, |p, window, cx| {
                match saved {
                    Ok(()) => {
                        p.edit = None;
                        window.push_notification(Notification::success(what).title("Saved"), cx);
                        p.fetch_yaml(window, cx);
                    }
                    Err(why) => {
                        if let Some(e) = &mut p.edit {
                            e.refused(why);
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Takes the object as it is now as the edit's base, keeping the text.
    fn rebase_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = self.state.read(cx).manager.fetch_object(&self.key);
        if let Some(e) = &mut self.edit {
            e.stage = Stage::Reloading;
            e.error = None;
            e.stale = false;
        }
        self._edit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let fetched = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let _ = this.update(cx, |p, cx| {
                if let Some(e) = &mut p.edit
                    && matches!(e.stage, Stage::Reloading)
                {
                    // The same object (not one created again under its name),
                    // and one that can be edited.
                    match fetched.and_then(|newer| edit::rebase(&e.base, newer)) {
                        Ok(base) => {
                            e.base = base;
                            e.stage = Stage::Typing;
                        }
                        Err(why) => e.refused(why),
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The YAML tab's toolbar while editing.
    pub(super) fn edit_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = &self.edit else {
            return div().into_any_element();
        };
        let production = self.key.cluster.is_production();
        // Once Save is sent it cannot be called back: no Cancel then.
        let cancel = if matches!(e.stage, Stage::Saving(_)) {
            disabled_btn("yaml-cancel", "Cancel")
        } else {
            btn("yaml-cancel", "Cancel")
                .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)))
        };
        let mut bar = h_flex().gap(px(8.)).child(cancel.h(px(30.)));
        let note: String = match &e.stage {
            Stage::Starting => {
                bar = bar.child(disabled_btn("yaml-review", "Loading…").h(px(30.)));
                String::new()
            }
            Stage::Typing => {
                bar = bar.child(
                    primary_btn("yaml-review", "Review changes")
                        .h(px(30.))
                        .on_click(cx.listener(|this, _, window, cx| this.review_edit(window, cx))),
                );
                "Status and server fields are not shown and stay as they are".into()
            }
            Stage::Checking => {
                bar = bar.child(disabled_btn("yaml-review", "Checking…").h(px(30.)));
                "Asking the cluster to try it without saving".into()
            }
            Stage::Reloading => {
                bar = bar.child(disabled_btn("yaml-review", "Reloading…").h(px(30.)));
                "Fetching the object as it is now; your text stays".into()
            }
            Stage::Review(r) => {
                let save = if production {
                    danger_btn("yaml-save", format!("Save to {}", self.key.cluster))
                } else {
                    primary_btn("yaml-save", "Save")
                };
                bar = bar
                    .child(
                        btn("yaml-back", "Back to editing")
                            .h(px(30.))
                            .on_click(cx.listener(|this, _, _, cx| this.back_to_typing(cx))),
                    )
                    .child(
                        save.h(px(30.)).on_click(
                            cx.listener(|this, _, window, cx| this.save_edit(window, cx)),
                        ),
                    );
                let n = orrery_core::diff::changed_lines(&r.view.diff.edits);
                format!(
                    "{n} line{} changed · the cluster accepted it in a dry run",
                    if n == 1 { "" } else { "s" }
                )
            }
            Stage::Saving(_) => {
                bar = bar.child(disabled_btn("yaml-save", "Saving…").h(px(30.)));
                String::new()
            }
        };
        bar.child(div().flex_1())
            .when(production, |d| {
                d.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(DANGER_TEXT))
                        .child("Production"),
                )
            })
            .child(div().text_size(px(12.)).text_color(c(LABEL)).child(note))
            .into_any_element()
    }

    /// Why the last step was refused, above the editor.
    pub(super) fn edit_error(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let e = self.edit.as_ref()?;
        let why = e.error.clone()?;
        // Locked meanwhile (from another page or pane): allow again here
        // without losing the text.
        let manager = &self.state.read(cx).manager;
        let cluster = &self.key.cluster;
        let locked =
            orrery_core::actions::needs_unlock(cluster) && !manager.changes_allowed(cluster);
        let (state, id) = (self.state.clone(), cluster.clone());
        Some(
            h_flex()
                .gap(px(10.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(c(DANGER_BG))
                .text_size(px(12.5))
                .text_color(c(DANGER_TEXT))
                .child(div().flex_1().min_w_0().child(why))
                .when(locked, |d| {
                    d.child(
                        btn("yaml-unlock-again", "Allow changes…")
                            .h(px(28.))
                            .on_click(move |_, window, cx| {
                                open_unlock(state.clone(), id.clone(), window, cx)
                            }),
                    )
                })
                .when(e.stale, |d| {
                    d.child(
                        btn("yaml-rebase", "Reload and keep my edits")
                            .h(px(28.))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.rebase_edit(window, cx)),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    /// The diff under review, if that is what the tab shows.
    pub(super) fn edit_diff(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rows = self.edit.as_ref()?.reviewed()?.view.rows().len();
        let entity = cx.entity().downgrade();
        let list = uniform_list(
            "yaml-diff",
            rows,
            cx.processor(move |this, range: Range<usize>, _window, _cx| {
                let Some(r) = this.edit.as_ref().and_then(Editing::reviewed) else {
                    return Vec::new();
                };
                range
                    .map(|ix| {
                        let entity = entity.clone();
                        r.view.render_row("yaml-diff", ix, move |old, _, cx| {
                            let _ = entity.update(cx, |p, cx| {
                                if let Some(Editing {
                                    stage: Stage::Review(r) | Stage::Saving(r),
                                    ..
                                }) = &mut p.edit
                                {
                                    r.view.expand(old);
                                }
                                cx.notify();
                            });
                        })
                    })
                    .collect()
            }),
        )
        .size_full();
        Some(
            v_flex()
                .size_full()
                .border_1()
                .border_color(c(BORDER))
                .rounded(px(10.))
                .overflow_hidden()
                .bg(c(CODE))
                .py(px(6.))
                .child(list)
                .into_any_element(),
        )
    }

    /// Whether the object to edit is still being fetched.
    pub(super) fn edit_loading(&self) -> bool {
        matches!(
            self.edit,
            Some(Editing {
                stage: Stage::Starting,
                ..
            })
        )
    }
}
