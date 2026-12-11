//! Apply YAML: paste or open a file of one or more objects and apply it to
//! one cluster.
//!
//! *Check* asks the cluster to try every object in a dry run (nothing is
//! stored, its validation, admission and permissions answer) and shows
//! what each would do: created, changed (with the diff against the object
//! on the cluster), unchanged, or refused. Nothing is sent before *Apply*,
//! and *Apply* sends exactly what was checked: an object that changed on
//! the cluster after the check is refused, not changed unseen (see
//! [`orrery_core::apply`]). Production clusters stay read-only until
//! changes are allowed, as for every other change.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{
    Editor, EditorState, Input, InputEvent, InputState, LineDecorationCollection,
};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::ClusterId;
use orrery_core::apply::{self, Checked, Outcome};
use orrery_core::edit;

use crate::actions::open_unlock;
use crate::pages::diffview::DiffView;
use crate::pages::yaml_editor::{
    SYNTAX_CHECK_DEBOUNCE, SavedSelections, configure_yaml_editor, create_error_decorations,
    set_error_location,
};
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

/// Files larger than this are not opened (a file of objects to apply is
/// far smaller; a larger one is likely the wrong file).
const MAX_FILE: u64 = 4 << 20;

/// How long Apply ignores clicks after the review appears (a double click
/// on Check, or one meant for it, must not apply).
const SETTLE: Duration = Duration::from_millis(800);

/// Diff rows shown per object: the review is not a virtual list, and a
/// large new object (a CustomResourceDefinition) is thousands of lines.
const MAX_ROWS: usize = 400;

/// What the page holds when it is left, to find again when it is opened.
#[derive(Clone, Debug, Default)]
pub struct ApplyDraft {
    text: String,
    selections: SavedSelections,
    namespace: String,
    cluster: Option<ClusterId>,
    file: Option<String>,
}

pub struct ApplyPage {
    pane: u64,
    state: Entity<AppState>,
    editor: Entity<EditorState>,
    error_decorations: LineDecorationCollection,
    namespace: Entity<InputState>,
    /// The cluster picked; until one is, the first usable one in the
    /// pane's selection (see [`Self::target`]).
    cluster: Option<ClusterId>,
    /// The name of the file opened, while its text is unchanged.
    file: Option<String>,
    /// Caret/selection snapshot kept across Typing ↔ Checked/Done transitions.
    saved_selections: SavedSelections,
    stage: Stage,
    /// Why the last step was refused.
    error: Option<String>,
    _task: Option<Task<()>>,
    _syntax_task: Option<Task<()>>,
    /// Redraws once Apply takes clicks (see [`SETTLE`]).
    _settle: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

enum Stage {
    Typing,
    Checking,
    Checked(Review),
    Applying(Review),
    /// Each sent object and how it went.
    Done(Vec<(String, Result<(), String>)>),
}

/// A check's result, as reviewed.
struct Review {
    cluster: ClusterId,
    namespace: String,
    /// Whether fields other managers own are taken over.
    force: bool,
    items: Vec<Item>,
    /// When the review was shown: Apply takes no click before
    /// [`SETTLE`] has passed, so it is never clicked unseen.
    shown: Instant,
}

struct Item {
    checked: Checked,
    view: Option<DiffView>,
    open: bool,
}

impl Review {
    fn sends(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.checked.outcome.sends())
            .count()
    }

    /// Objects the check refused or found in conflict: nothing is applied
    /// while there are any, so a file is never applied in part.
    fn blocking(&self) -> usize {
        self.items
            .iter()
            .filter(|i| matches!(i.checked.outcome, Outcome::Failed(_) | Outcome::Conflict(_)))
            .count()
    }

    fn conflicts(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.checked.outcome, Outcome::Conflict(_)))
    }
}

impl ApplyPage {
    pub fn new(
        pane: u64,
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = state.read(cx).apply_draft.borrow().clone();
        let editor = cx.new(|cx| {
            configure_yaml_editor(EditorState::new(window, cx))
                .placeholder("Paste YAML here, or open a file. Separate objects with ---")
                .default_value(draft.text.clone())
        });
        if !draft.selections.is_empty() {
            let selections = draft.selections.clone();
            editor.update(cx, |e, cx| e.set_selections(selections, cx));
        }
        let error_decorations = create_error_decorations(&editor, cx);
        let namespace = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("default")
                .default_value(draft.namespace.clone())
        });
        let subs = vec![
            cx.subscribe(
                &editor,
                |this: &mut Self, _, ev: &InputEvent, cx| match ev {
                    InputEvent::Change => {
                        this.file = None;
                        this.save_draft(cx);
                        if this.typing() {
                            this.schedule_syntax_check(cx);
                        }
                    }
                    InputEvent::Blur => this.save_draft(cx),
                    _ => {}
                },
            ),
            cx.subscribe(&namespace, |this: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.save_draft(cx);
                    cx.notify();
                }
            }),
            cx.observe(&state, |_, _, cx| cx.notify()),
        ];
        let mut this = Self {
            pane,
            state,
            editor,
            error_decorations,
            namespace,
            cluster: draft.cluster,
            file: draft.file,
            saved_selections: draft.selections,
            stage: Stage::Typing,
            error: None,
            _task: None,
            _syntax_task: None,
            _settle: None,
            _subs: subs,
        };
        if !draft.text.trim().is_empty() {
            this.schedule_syntax_check(cx);
        }
        this
    }

    fn save_draft(&self, cx: &App) {
        let editor = self.editor.read(cx);
        *self.state.read(cx).apply_draft.borrow_mut() = ApplyDraft {
            text: editor.value().to_string(),
            selections: editor.selections(),
            namespace: self.namespace.read(cx).value().to_string(),
            cluster: self.cluster.clone(),
            file: self.file.clone(),
        };
    }

    fn schedule_syntax_check(&mut self, cx: &mut Context<Self>) {
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        self._syntax_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SYNTAX_CHECK_DEBOUNCE).await;
            let text = this
                .read_with(cx, |p, cx| {
                    p.typing().then(|| p.editor.read(cx).value().to_string())
                })
                .ok()
                .flatten();
            let Some(text) = text else {
                return;
            };
            if text.trim().is_empty() {
                return;
            }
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
                if p.typing() && p.editor.read(cx).value().as_ref() == text.as_str() {
                    set_error_location(&p.error_decorations, &p.editor, location, cx);
                }
            });
        }));
    }

    fn restore_saved_selections(&self, cx: &mut Context<Self>) {
        if self.saved_selections.is_empty() {
            return;
        }
        let selections = self.saved_selections.clone();
        self.editor
            .update(cx, |e, cx| e.set_selections(selections, cx));
    }

    /// The namespace for objects that name none.
    fn default_namespace(&self, cx: &App) -> String {
        let typed = self.namespace.read(cx).value().trim().to_string();
        if typed.is_empty() {
            "default".into()
        } else {
            typed
        }
    }

    /// The cluster to apply to: the one picked, or else the first usable
    /// one the pane shows (the page can open before clusters connect).
    fn target(&self, cx: &App) -> Option<ClusterId> {
        self.cluster.clone().or_else(|| {
            self.state
                .read(cx)
                .usable_scope_in(self.pane)
                .into_iter()
                .next()
        })
    }

    fn typing(&self) -> bool {
        matches!(self.stage, Stage::Typing)
    }

    fn pick_cluster(&mut self, id: ClusterId, cx: &mut Context<Self>) {
        if self.typing() {
            self.cluster = Some(id);
            self.error = None;
            self.save_draft(cx);
            cx.notify();
        }
    }

    fn open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let path: PathBuf = match picked.await {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => paths.remove(0),
                Ok(Err(e)) => {
                    let _ = this.update(cx, |p, cx| {
                        p.error = Some(format!("The file picker could not be opened: {e}"));
                        cx.notify();
                    });
                    return;
                }
                _ => return,
            };
            let read = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { read_file(&path) }
                })
                .await;
            let _ = this.update_in(cx, |p, window, cx| {
                match read {
                    Ok(text) => {
                        let has_text = !text.trim().is_empty();
                        p._syntax_task = None;
                        p.saved_selections.clear();
                        set_error_location(&p.error_decorations, &p.editor, None, cx);
                        p.editor.update(cx, |e, cx| e.set_value(text, window, cx));
                        // After set_value: its change event clears the name.
                        p.file = path.file_name().map(|n| n.to_string_lossy().into_owned());
                        p.error = None;
                        p.stage = Stage::Typing;
                        p.save_draft(cx);
                        if has_text {
                            p.schedule_syntax_check(cx);
                        }
                    }
                    Err(why) => p.error = Some(why),
                }
                cx.notify();
            });
        }));
    }

    /// Reads the text and asks the cluster to try every object.
    fn check(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cluster) = self.target(cx) else {
            self.error = Some("Pick the cluster to apply to".into());
            cx.notify();
            return;
        };
        let (text, selections) = {
            let editor = self.editor.read(cx);
            (editor.value().to_string(), editor.selections())
        };
        if self.typing() {
            self.saved_selections = selections;
        }
        self._syntax_task = None;
        let objects = match apply::parse(&text) {
            Ok(o) => o,
            Err(err) => {
                set_error_location(&self.error_decorations, &self.editor, err.location, cx);
                self.error = Some(err.message);
                self.stage = Stage::Typing;
                cx.notify();
                return;
            }
        };
        set_error_location(&self.error_decorations, &self.editor, None, cx);
        let namespace = self.default_namespace(cx);
        let rx =
            self.state
                .read(cx)
                .manager
                .check_apply(&cluster, objects, namespace.clone(), force);
        self.error = None;
        self.stage = Stage::Checking;
        let theme = DiffView::theme(cx);
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let checked = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let built = match checked {
                Ok(checked) => {
                    let items = cx
                        .background_executor()
                        .spawn(async move {
                            checked
                                .into_iter()
                                .map(|checked| {
                                    let view = checked
                                        .outcome
                                        .diff()
                                        .map(|d| DiffView::with_theme(d.clone(), &theme));
                                    // Changes open, whole new objects closed.
                                    let open = matches!(checked.outcome, Outcome::Change(_));
                                    Item {
                                        checked,
                                        view,
                                        open,
                                    }
                                })
                                .collect::<Vec<_>>()
                        })
                        .await;
                    Ok(items)
                }
                Err(why) => Err(why),
            };
            let _ = this.update(cx, |p, cx| {
                if !matches!(p.stage, Stage::Checking) {
                    return;
                }
                match built {
                    Ok(items) => {
                        p.stage = Stage::Checked(Review {
                            cluster,
                            namespace,
                            force,
                            items,
                            shown: Instant::now(),
                        });
                        p._settle = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(SETTLE).await;
                            let _ = this.update(cx, |_, cx| cx.notify());
                        }));
                    }
                    Err(why) => {
                        p.error = Some(why);
                        p.stage = Stage::Typing;
                        p.restore_saved_selections(cx);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn back_to_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            self.stage,
            Stage::Checked(_) | Stage::Done(_) | Stage::Typing
        ) {
            self.stage = Stage::Typing;
            self.error = None;
            self.restore_saved_selections(cx);
            let focus = self.editor.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Only from a review with nothing refused (a second click lands
        // before the button is redrawn as Applying…).
        let ready = matches!(&self.stage, Stage::Checked(r)
            if r.blocking() == 0 && r.sends() > 0 && r.shown.elapsed() >= SETTLE);
        if !ready {
            return;
        }
        let Stage::Checked(review) = std::mem::replace(&mut self.stage, Stage::Typing) else {
            return;
        };
        let checked = review.items.iter().map(|i| i.checked.clone()).collect();
        let rx = self.state.read(cx).manager.apply_checked(
            &review.cluster,
            checked,
            review.namespace.clone(),
            review.force,
        );
        self.stage = Stage::Applying(review);
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let sent = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let _ = this.update(cx, |p, cx| {
                match sent {
                    Ok(results) => p.stage = Stage::Done(results),
                    // Refused as a whole (locked meanwhile, disconnected):
                    // back to the review, nothing was sent.
                    Err(why) => {
                        if let Stage::Applying(review) =
                            std::mem::replace(&mut p.stage, Stage::Typing)
                        {
                            p.stage = Stage::Checked(review);
                        }
                        p.error = Some(why);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toggle(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Stage::Checked(r) | Stage::Applying(r) = &mut self.stage
            && let Some(item) = r.items.get_mut(ix)
        {
            item.open = !item.open;
        }
        cx.notify();
    }

    fn expand(&mut self, ix: usize, old: usize, cx: &mut Context<Self>) {
        if let Stage::Checked(r) | Stage::Applying(r) = &mut self.stage
            && let Some(view) = r.items.get_mut(ix).and_then(|i| i.view.as_mut())
        {
            view.expand(old);
        }
        cx.notify();
    }
}

fn read_file(path: &std::path::Path) -> Result<String, String> {
    let name = path.display();
    let len = std::fs::metadata(path)
        .map_err(|e| format!("{name} cannot be read: {e}"))?
        .len();
    if len > MAX_FILE {
        return Err(format!(
            "{name} is larger than {} MB; apply it in parts",
            MAX_FILE >> 20
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{name} cannot be read: {e}"))?;
    String::from_utf8(bytes).map_err(|_| format!("{name} is not UTF-8 text"))
}

fn outcome_colors(o: &Outcome) -> (u32, u32) {
    match o {
        Outcome::Create(_) => (OK, OK_BG),
        Outcome::Change(_) => (INFO, PROVIDER_BG),
        Outcome::Unchanged => (NEUTRAL, NEUTRAL_BG),
        Outcome::Waits(_) => (WARNING, WARNING_BG),
        Outcome::Conflict(_) | Outcome::Failed(_) => (DANGER_TEXT, DANGER_BG),
    }
}

impl ApplyPage {
    fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let target = self.target(cx);
        let s = self.state.read(cx);
        let typing = self.typing();
        let mut clusters = h_flex().flex_wrap().gap(px(6.));
        for info in &s.clusters {
            let id = info.id.clone();
            let on = target.as_ref() == Some(&id);
            let usable = info.state.is_usable();
            let chip_label = if id.is_production() {
                format!("{id} (production)")
            } else {
                id.to_string()
            };
            let chip = h_flex()
                .id(SharedString::from(format!("apply-cluster-{id}")))
                .role(Role::Button)
                .aria_label(chip_label)
                .aria_selected(on)
                .h(px(26.))
                .px(px(8.))
                .gap(px(6.))
                .rounded(px(6.))
                .border_1()
                .border_color(c(if on { ACCENT } else { CONTROL_BORDER }))
                .bg(c(if on { SELECTED_BG } else { CONTROL_BG }))
                .text_size(px(12.))
                .text_color(c(if usable { TEXT } else { DISABLED }))
                .child(cluster_dot(&id, 8.))
                .child(id.to_string())
                .when(id.is_production(), |d| {
                    d.child(
                        div()
                            .text_size(px(11.))
                            .text_color(c(DANGER_TEXT))
                            .child("prod"),
                    )
                })
                .when(typing, |d| {
                    d.cursor_pointer().on_click(
                        cx.listener(move |this, _, _, cx| this.pick_cluster(id.clone(), cx)),
                    )
                });
            clusters = clusters.child(chip);
        }
        let label = |t: &'static str| {
            div()
                .w(px(150.))
                .flex_none()
                .text_size(px(12.))
                .text_color(c(LABEL))
                .child(t)
        };
        v_flex()
            .gap(px(8.))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_start()
                    .child(label("Cluster").pt(px(5.)))
                    .child(div().flex_1().min_w_0().child(clusters)),
            )
            .child(
                h_flex()
                    .gap(px(10.))
                    .child(label("Namespace if none given"))
                    .child(
                        div()
                            .w(px(240.))
                            .child(Input::new(&self.namespace).disabled(!typing)),
                    ),
            )
            .into_any_element()
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = h_flex().gap(px(8.));
        let note: String =
            match &self.stage {
                Stage::Typing => {
                    // Check first: where it is, the review shows Back to
                    // editing, never Apply (a second click must not apply).
                    bar = bar
                        .child(primary_btn("apply-check", "Check").h(px(30.)).on_click(
                            cx.listener(|this, _, window, cx| this.check(false, window, cx)),
                        ))
                        .child(btn("apply-open", "Open file…").h(px(30.)).on_click(
                            cx.listener(|this, _, window, cx| this.open_file(window, cx)),
                        ));
                    match &self.file {
                        Some(f) => format!("{f} · nothing is sent until you apply"),
                        None => "Nothing is sent until you apply".into(),
                    }
                }
                Stage::Checking => {
                    bar = bar.child(disabled_btn("apply-check", "Checking…").h(px(30.)));
                    "Asking the cluster to try each object without storing it".into()
                }
                Stage::Checked(r) => {
                    bar = bar.child(btn("apply-back", "Back to editing").h(px(30.)).on_click(
                        cx.listener(|this, _, window, cx| this.back_to_typing(window, cx)),
                    ));
                    if r.conflicts() && !r.force {
                        bar = bar.child(
                            btn("apply-force", "Take over the fields and check again")
                                .h(px(30.))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.check(true, window, cx)),
                                ),
                        );
                    }
                    let manager = &self.state.read(cx).manager;
                    let locked = orrery_core::actions::needs_unlock(&r.cluster)
                        && !manager.changes_allowed(&r.cluster);
                    let n = r.sends();
                    let what = format!("{n} object{}", if n == 1 { "" } else { "s" });
                    if r.blocking() > 0 {
                        bar = bar.child(disabled_btn("apply-go", "Apply").h(px(30.)));
                    } else if n == 0 {
                        bar = bar.child(disabled_btn("apply-go", "Nothing to apply").h(px(30.)));
                    } else if locked {
                        let (state, id) = (self.state.clone(), r.cluster.clone());
                        bar = bar.child(btn("apply-unlock", "Allow changes…").h(px(30.)).on_click(
                            move |_, window, cx| open_unlock(state.clone(), id.clone(), window, cx),
                        ));
                    } else {
                        let label = if r.cluster.is_production() {
                            format!("Apply {what} to {}", r.cluster)
                        } else {
                            format!("Apply {what}")
                        };
                        // Greyed out for a moment after the review appears:
                        // shown, not silently ignored (see `apply`).
                        let go = if r.shown.elapsed() < SETTLE {
                            disabled_btn("apply-go", label)
                        } else if r.cluster.is_production() {
                            danger_btn("apply-go", label)
                        } else {
                            primary_btn("apply-go", label)
                        };
                        bar =
                            bar.child(go.h(px(30.)).on_click(
                                cx.listener(|this, _, window, cx| this.apply(window, cx)),
                            ));
                    }
                    let checked: Vec<Checked> = r.items.iter().map(|i| i.checked.clone()).collect();
                    let mut note = apply::summary(&checked);
                    let refused = r
                        .items
                        .iter()
                        .any(|i| matches!(i.checked.outcome, Outcome::Failed(_)));
                    if refused {
                        note.push_str(" · fix or remove the refused objects to apply");
                    } else if r.blocking() > 0 {
                        note.push_str(" · take over the fields or remove those objects to apply");
                    } else if r.force {
                        note.push_str(" · taking over fields other managers own");
                    }
                    note
                }
                Stage::Applying(_) => {
                    bar = bar.child(disabled_btn("apply-go", "Applying…").h(px(30.)));
                    "Applying changes to the cluster".into()
                }
                Stage::Done(results) => {
                    bar = bar.child(btn("apply-back", "Back to editing").h(px(30.)).on_click(
                        cx.listener(|this, _, window, cx| this.back_to_typing(window, cx)),
                    ));
                    let failed = results.iter().filter(|(_, r)| r.is_err()).count();
                    let ok = results.len() - failed;
                    if failed == 0 {
                        format!("{ok} applied")
                    } else {
                        format!("{ok} applied · {failed} refused")
                    }
                }
            };
        let cluster = match &self.stage {
            Stage::Checked(r) | Stage::Applying(r) => Some(r.cluster.clone()),
            _ => self.target(cx),
        };
        let urgent = matches!(
            &self.stage,
            Stage::Done(results) if results.iter().any(|(_, r)| r.is_err())
        );
        bar.child(div().flex_1())
            .when(cluster.is_some_and(|c| c.is_production()), |d| {
                d.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(DANGER_TEXT))
                        .child("Production"),
                )
            })
            .child(
                LiveRegion::new(("apply-status", self.pane), note)
                    .when(urgent, |r| r.assertive())
                    .text_size(px(12.))
                    .text_color(c(LABEL)),
            )
            .into_any_element()
    }

    fn render_error(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let why = self.error.clone()?;
        // Locked meanwhile: allow again here without losing the review.
        let cluster = match &self.stage {
            Stage::Checked(r) => Some(r.cluster.clone()),
            _ => None,
        };
        let locked = cluster.as_ref().is_some_and(|id| {
            orrery_core::actions::needs_unlock(id)
                && !self.state.read(cx).manager.changes_allowed(id)
        });
        let state = self.state.clone();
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
                    LiveRegion::new(("apply-error", self.pane), why)
                        .assertive()
                        .flex_1()
                        .min_w_0(),
                )
                .when_some(cluster.filter(|_| locked), |d, id| {
                    d.child(
                        btn("apply-unlock-again", "Allow changes…")
                            .h(px(28.))
                            .on_click(move |_, window, cx| {
                                open_unlock(state.clone(), id.clone(), window, cx)
                            }),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_review(&self, review: &Review, cx: &mut Context<Self>) -> AnyElement {
        let mut list = v_flex().gap(px(6.));
        for (ix, item) in review.items.iter().enumerate() {
            let o = &item.checked.outcome;
            let (fg, bg) = outcome_colors(o);
            let changed = item
                .view
                .as_ref()
                .map(|v| orrery_core::diff::changed_lines(&v.diff.edits));
            let has_diff = item.view.is_some();
            let header =
                h_flex()
                    .id(("apply-item", ix))
                    .gap(px(10.))
                    .h(px(30.))
                    .px(px(10.))
                    .text_size(px(12.5))
                    .child(div().w(px(14.)).text_color(c(MUTED)).child(
                        match (has_diff, item.open) {
                            (false, _) => "",
                            (true, true) => "▾",
                            (true, false) => "▸",
                        },
                    ))
                    .child(pill(o.label(), c(fg), c(bg)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(MONO_FONT)
                            .text_color(c(TEXT))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(item.checked.label.clone()),
                    )
                    .when_some(
                        changed.filter(|_| matches!(o, Outcome::Change(_))),
                        |d, n| {
                            d.child(div().text_size(px(12.)).text_color(c(LABEL)).child(format!(
                                "{n} line{} changed",
                                if n == 1 { "" } else { "s" }
                            )))
                        },
                    )
                    .when(has_diff, |d| {
                        d.role(Role::Button)
                            .aria_label(format!("{}: {}", o.label(), item.checked.label))
                            .aria_expanded(item.open)
                            .cursor_pointer()
                            .hover(|s| s.bg(c(SELECTED_BG)))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(ix, cx)))
                    });
            let mut card = v_flex()
                .border_1()
                .border_color(c(BORDER))
                .rounded(px(8.))
                .overflow_hidden()
                .bg(c(PANEL))
                .child(header);
            if let Some(why) = o.reason() {
                card = card.child(
                    div()
                        .px(px(34.))
                        .pb(px(8.))
                        .text_size(px(12.))
                        .text_color(c(fg))
                        .child(why.to_string()),
                );
            }
            if let (Some(view), true) = (&item.view, item.open) {
                let entity = cx.entity().downgrade();
                let mut rows = v_flex().bg(c(CODE)).py(px(4.));
                let total = view.rows().len();
                for row in 0..total.min(MAX_ROWS) {
                    let entity = entity.clone();
                    rows = rows.child(view.render_row(
                        &format!("apply-diff-{ix}"),
                        row,
                        move |old, _, cx| {
                            let _ = entity.update(cx, |p, cx| p.expand(ix, old, cx));
                        },
                    ));
                }
                if total > MAX_ROWS {
                    rows = rows.child(
                        div()
                            .px(px(12.))
                            .py(px(4.))
                            .text_size(px(12.))
                            .text_color(c(MUTED))
                            .child(format!(
                                "{} more rows not shown; the object's YAML tab shows it whole once applied",
                                total - MAX_ROWS
                            )),
                    );
                }
                card = card.child(div().border_t_1().border_color(c(BORDER)).child(rows));
            }
            list = list.child(card);
        }
        div()
            .id("apply-review")
            .size_full()
            .overflow_y_scroll()
            .child(list)
            .into_any_element()
    }

    fn render_done(&self, results: &[(String, Result<(), String>)]) -> AnyElement {
        let mut list = v_flex().gap(px(4.));
        if results.is_empty() {
            list = list.child(caption("Nothing was sent."));
        }
        for (label, result) in results {
            let (mark, fg, why) = match result {
                Ok(()) => ("Applied", OK, None),
                Err(e) => ("Refused", DANGER_TEXT, Some(e.clone())),
            };
            list = list.child(
                v_flex()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(BORDER))
                    .bg(c(PANEL))
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .text_size(px(12.5))
                            .child(div().w(px(64.)).text_color(c(fg)).child(mark))
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_color(c(TEXT))
                                    .child(label.clone()),
                            ),
                    )
                    .when_some(why, |d, why| {
                        d.child(
                            div()
                                .pl(px(74.))
                                .text_size(px(12.))
                                .text_color(c(DANGER_TEXT))
                                .child(why),
                        )
                    }),
            );
        }
        div()
            .id("apply-done")
            .size_full()
            .overflow_y_scroll()
            .child(list)
            .into_any_element()
    }

    fn render_editor(&self) -> AnyElement {
        let typing = self.typing();
        div()
            .size_full()
            .border_1()
            .border_color(c(if typing { ACCENT } else { BORDER }))
            .rounded(px(10.))
            .overflow_hidden()
            .bg(c(CODE))
            .font_family(MONO_FONT)
            .child(
                Editor::new(&self.editor)
                    .readonly(!typing)
                    .bordered(false)
                    .h_full(),
            )
            .into_any_element()
    }
}

impl Render for ApplyPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.stage {
            Stage::Typing | Stage::Checking => self.render_editor(),
            Stage::Checked(r) | Stage::Applying(r) => self.render_review(r, cx),
            Stage::Done(results) => self.render_done(results),
        };
        v_flex()
            .size_full()
            .p(px(16.))
            .gap(px(12.))
            .bg(c(WINDOW))
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Apply YAML"),
            )
            .child(self.render_settings(cx))
            .child(self.render_toolbar(cx))
            .when_some(self.render_error(cx), |d, e| d.child(e))
            .child(div().flex_1().min_h_0().child(body))
    }
}
