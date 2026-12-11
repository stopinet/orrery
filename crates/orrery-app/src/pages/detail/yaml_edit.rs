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

use gpui_kit::component::diff::{DiffMode, DiffState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{WindowExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::edit;
use serde_json::Value;

use super::DetailPage;
use crate::actions::open_unlock;
use crate::pages::yaml_editor::{
    SYNTAX_CHECK_DEBOUNCE, SavedSelections, diff_file_from_text_diff, diff_mode_toggle,
    render_diff_surface, set_error_location,
};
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
    /// Caret/selection snapshot kept across Review and Reload transitions.
    selections: SavedSelections,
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
    diff_state: Entity<DiffState>,
    changed_lines: usize,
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
    /// Runs a debounced background YAML syntax check while the user is typing
    /// and updates the inline line decoration on the failing row.
    pub(super) fn schedule_yaml_syntax_check(&mut self, cx: &mut Context<Self>) {
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        self._syntax_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SYNTAX_CHECK_DEBOUNCE).await;
            let text = this
                .read_with(cx, |p, cx| {
                    p.edit
                        .as_ref()
                        .is_some_and(Editing::typing)
                        .then(|| p.editor.read(cx).value().to_string())
                })
                .ok()
                .flatten();
            let Some(text) = text else {
                return;
            };
            let checked_text = text.clone();
            let location = cx
                .background_executor()
                .spawn(async move {
                    edit::check_syntax(&checked_text)
                        .err()
                        .and_then(|e| e.location)
                })
                .await;
            let _ = this.update(cx, |p, cx| {
                if p.edit.as_ref().is_some_and(Editing::typing)
                    && p.editor.read(cx).value().as_ref() == text.as_str()
                {
                    set_error_location(&p.error_decorations, &p.editor, location, cx);
                }
            });
        }));
    }

    fn restore_edit_selections(&self, cx: &mut Context<Self>) {
        let Some(selections) = self
            .edit
            .as_ref()
            .map(|e| e.selections.clone())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        self.editor
            .update(cx, |ed, cx| ed.set_selections(selections, cx));
    }

    fn set_diff_mode(&mut self, mode: DiffMode, cx: &mut Context<Self>) {
        self.diff_mode = mode;
        if let Some(reviewed) = self.edit.as_ref().and_then(Editing::reviewed) {
            reviewed.diff_state.update(cx, |s, cx| s.set_mode(mode, cx));
        }
        cx.notify();
    }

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
                    .aria_description(why.clone())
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
        self._syntax_task = None;
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        self.yaml_saved_notice = None;
        self.edit = Some(Editing {
            base: Value::Null,
            stage: Stage::Starting,
            error: None,
            stale: false,
            selections: Vec::new(),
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
                        let focus = p.editor.read(cx).focus_handle(cx);
                        window.focus(&focus, cx);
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
        self._syntax_task = None;
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        self.sync_editor(window, cx);
        cx.notify();
    }

    /// Checks the text and asks the cluster to try it (a dry run).
    fn review_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, selections) = {
            let editor = self.editor.read(cx);
            (editor.value().to_string(), editor.selections())
        };
        self._syntax_task = None;
        let Some(e) = &mut self.edit else {
            return;
        };
        e.selections = selections;
        let prepared = match edit::prepare(&self.key, &e.base, &text) {
            Ok(p) => p,
            Err(err) => {
                let loc = err.location;
                e.refused(err.message);
                set_error_location(&self.error_decorations, &self.editor, loc, cx);
                cx.notify();
                return;
            }
        };
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        let Some(e) = &mut self.edit else {
            return;
        };
        e.error = None;
        e.stage = Stage::Checking;
        let rx = self
            .state
            .read(cx)
            .manager
            .update_object(&self.key, prepared.body.clone(), true);
        let path = format!(
            "{}.yaml",
            orrery_core::export::sanitize_filename(&self.key.name)
        );
        self._edit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let checked = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let built = match checked {
                Ok(()) => {
                    let diff = prepared.diff;
                    let (file, changed_lines) = cx
                        .background_executor()
                        .spawn(async move {
                            let changed = orrery_core::diff::changed_lines(&diff.edits);
                            let file = diff_file_from_text_diff(&path, &diff);
                            (file, changed)
                        })
                        .await;
                    Ok((file, changed_lines))
                }
                Err(why) => Err(why),
            };
            let _ = this.update(cx, |p, cx| {
                let mut should_restore = false;
                if let Some(e) = &mut p.edit
                    && matches!(e.stage, Stage::Checking)
                {
                    match built {
                        Ok((file, changed_lines)) => {
                            let mode = p.diff_mode;
                            let diff_state =
                                cx.new(|cx| DiffState::new([file], cx).with_mode(mode));
                            e.stage = Stage::Review(Reviewed {
                                body: prepared.body,
                                diff_state,
                                changed_lines,
                            });
                        }
                        Err(why) => {
                            e.refused(why);
                            should_restore = true;
                        }
                    }
                }
                if should_restore {
                    p.restore_edit_selections(cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn back_to_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = &mut self.edit {
            e.stage = Stage::Typing;
        }
        self.restore_edit_selections(cx);
        let focus = self.editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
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
                        p._syntax_task = None;
                        set_error_location(&p.error_decorations, &p.editor, None, cx);
                        p.yaml_saved_notice = Some(format!("Saved {what}"));
                        window.push_notification(Notification::success(what).title("Saved"), cx);
                        p.fetch_yaml(window, cx);
                    }
                    Err(why) => {
                        if let Some(e) = &mut p.edit {
                            e.refused(why);
                        }
                        p.restore_edit_selections(cx);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Takes the object as it is now as the edit's base, keeping the text.
    fn rebase_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selections = self.editor.read(cx).selections();
        let rx = self.state.read(cx).manager.fetch_object(&self.key);
        self._syntax_task = None;
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        if let Some(e) = &mut self.edit {
            e.selections = selections;
            e.stage = Stage::Reloading;
            e.error = None;
            e.stale = false;
        }
        self._edit_task = Some(cx.spawn_in(window, async move |this, cx| {
            let fetched = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let _ = this.update_in(cx, |p, window, cx| {
                let mut returned_to_typing = false;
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
                    returned_to_typing = true;
                }
                if returned_to_typing {
                    p.restore_edit_selections(cx);
                    p.schedule_yaml_syntax_check(cx);
                    let focus = p.editor.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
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
                "Fetching the object to edit".into()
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
                let entity = cx.entity().downgrade();
                bar = bar
                    .child(btn("yaml-back", "Back to editing").h(px(30.)).on_click(
                        cx.listener(|this, _, window, cx| this.back_to_typing(window, cx)),
                    ))
                    .child(
                        save.h(px(30.)).on_click(
                            cx.listener(|this, _, window, cx| this.save_edit(window, cx)),
                        ),
                    )
                    .child(diff_mode_toggle(
                        "yaml-diff-mode",
                        self.diff_mode,
                        move |mode, _, cx| {
                            let _ = entity.update(cx, |p, cx| p.set_diff_mode(mode, cx));
                        },
                    ));
                let n = r.changed_lines;
                format!(
                    "{n} line{} changed · the cluster accepted it in a dry run",
                    if n == 1 { "" } else { "s" }
                )
            }
            Stage::Saving(_) => {
                bar = bar.child(disabled_btn("yaml-save", "Saving…").h(px(30.)));
                "Saving changes to the cluster".into()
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
            .child(
                LiveRegion::new(("yaml-edit-status", self.pane), note)
                    .text_size(px(12.))
                    .text_color(c(LABEL)),
            )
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
                .child(
                    LiveRegion::new(("yaml-edit-error", self.pane), why)
                        .assertive()
                        .flex_1()
                        .min_w_0(),
                )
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
    pub(super) fn edit_diff(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        let reviewed = self.edit.as_ref()?.reviewed()?;
        Some(render_diff_surface(&reviewed.diff_state))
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
