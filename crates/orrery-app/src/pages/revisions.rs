//! The Revisions tab of Deployments, StatefulSets and DaemonSets: their
//! rollout history (ReplicaSets or ControllerRevisions, newest first), what
//! changed in each against the one before, and that change as a diff of the
//! pod template. Each earlier revision offers a roll back to it, confirmed
//! and guarded as the other actions are.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::actions::{Action, Arg, RollbackTo};
use orrery_core::rollout::{self, Entry};
use orrery_core::time::{ago, now_unix};
use orrery_core::view::Tone;
use orrery_core::{Kind, ObjectKey};

use crate::nav::Page;
use crate::pace::{Pace, REFETCH_EVERY};
use crate::pages::diffview::DiffView;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::widgets::*;

/// Diff rows shown under a revision before the rest is cut off.
const MAX_DIFF_ROWS: usize = 400;

pub struct RevisionsPanel {
    key: ObjectKey,
    state: Entity<AppState>,
    /// Each revision with its changes, worked out once per fetch.
    revisions: Option<Result<Arc<Vec<Entry>>, String>>,
    /// The workload's resource version the shown history was fetched at.
    fetched_rv: Option<String>,
    loading: bool,
    pace: Pace,
    /// Revisions whose template diff is open, by name.
    open: Vec<String>,
    /// Template diffs against the previous revision, by revision name.
    diffs: HashMap<String, DiffView>,
    /// In-flight background syntax-highlighting tasks per revision name.
    diff_tasks: HashMap<String, Task<()>>,
    /// Whether the Revisions tab is currently visible.
    active: bool,
    _fetch: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl RevisionsPanel {
    pub fn new(key: ObjectKey, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&tick, |this: &mut Self, _: Entity<StoreTick>, cx| {
                if this.active {
                    cx.notify();
                }
            }),
        ];
        Self {
            key,
            state,
            revisions: None,
            fetched_rv: None,
            loading: false,
            pace: Pace::new(REFETCH_EVERY),
            open: Vec::new(),
            diffs: HashMap::new(),
            diff_tasks: HashMap::new(),
            active: true,
            _fetch: None,
            _subs: subs,
        }
    }

    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            cx.notify();
        } else {
            self._fetch = None;
            self.loading = false;
            self.diff_tasks.clear();
            self.pace.cancel();
        }
    }

    /// Fetches the history again when the workload changed (a rollout
    /// changes its status and generation), at most every two seconds.
    fn maybe_fetch(&mut self, cx: &mut Context<Self>) {
        let rv = self
            .state
            .read(cx)
            .store
            .get(&self.key)
            .map(|o| o.resource_version.clone());
        if self.loading || (rv == self.fetched_rv && self.revisions.is_some()) {
            return;
        }
        if self.pace.start(cx, |p| &mut p.pace) {
            self.fetch(rv, cx);
        }
    }

    fn fetch(&mut self, rv: Option<String>, cx: &mut Context<Self>) {
        self.loading = true;
        let rx = self.state.read(cx).manager.fetch_revisions(&self.key);
        self._fetch = Some(cx.spawn(async move |this, cx| {
            let fetched = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let result = match fetched {
                Ok((owner, items)) => {
                    let entries = cx
                        .background_executor()
                        .spawn(async move { Arc::new(rollout::history(&owner, &items)) })
                        .await;
                    Ok(entries)
                }
                Err(e) => Err(e),
            };
            let _ = this.update(cx, |p, cx| {
                p.loading = false;
                p.fetched_rv = rv;
                // A diff stays (with the runs opened in it) while its two
                // templates are unchanged: most refetches follow status
                // writes. Others are rebuilt when shown.
                match &result {
                    Ok(entries) => p.diffs.retain(|name, view| {
                        template_diff(entries, name).is_some_and(|d| view.diff.same_text(&d))
                    }),
                    Err(_) => p.diffs.clear(),
                }
                p.diff_tasks.clear();
                p.revisions = Some(result);
                cx.notify();
            });
        }));
    }

    fn toggle(&mut self, name: &str) {
        if let Some(i) = self.open.iter().position(|n| n == name) {
            self.open.remove(i);
            self.diff_tasks.remove(name);
        } else {
            self.open.push(name.to_string());
        }
    }

    /// Ensures the template diff of revision `name` is highlighted in the
    /// background, returning it once ready.
    fn ensure_diff(&mut self, name: &str, cx: &mut Context<Self>) -> Option<Option<&DiffView>> {
        let entries = self.revisions.as_ref()?.as_ref().ok()?;
        let has_prev = entries
            .iter()
            .position(|e| e.revision.name == name)
            .is_some_and(|i| i + 1 < entries.len());
        if !has_prev {
            return None;
        }
        if !self.diffs.contains_key(name) && !self.diff_tasks.contains_key(name) {
            let entries = entries.clone();
            let rev_name = name.to_string();
            let theme = DiffView::theme(cx);
            let task = cx.spawn(async move |this, cx| {
                let target = rev_name.clone();
                let view = cx
                    .background_executor()
                    .spawn(async move {
                        template_diff(&entries, &target).map(|d| DiffView::with_theme(d, &theme))
                    })
                    .await;
                let _ = this.update(cx, |p, cx| {
                    p.diff_tasks.remove(&rev_name);
                    if let Some(view) = view {
                        p.diffs.insert(rev_name, view);
                    }
                    cx.notify();
                });
            });
            self.diff_tasks.insert(name.to_string(), task);
        }
        Some(self.diffs.get(name))
    }

    fn render_diff(&mut self, name: &str, cx: &mut Context<Self>) -> Div {
        let entity = cx.entity().downgrade();
        let name = name.to_string();
        let view = match self.ensure_diff(&name, cx) {
            None => {
                return div()
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .child("The oldest revision kept: nothing to compare it with.");
            }
            Some(None) => {
                return div()
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .child("Highlighting diff…");
            }
            Some(Some(view)) => view,
        };
        let rows = view.rows().len();
        let mut list = v_flex();
        for ix in 0..rows.min(MAX_DIFF_ROWS) {
            let (entity, name) = (entity.clone(), name.clone());
            list = list.child(
                view.render_row(&format!("rev-{name}"), ix, move |old, _, cx| {
                    let _ = entity.update(cx, |p, cx| {
                        if let Some(v) = p.diffs.get_mut(&name) {
                            v.expand(old);
                        }
                        cx.notify();
                    });
                }),
            );
        }
        if rows > MAX_DIFF_ROWS {
            list = list.child(caption(format!(
                "… {} more lines (see the YAML of both revisions)",
                rows - MAX_DIFF_ROWS
            )));
        }
        div()
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(8.))
            .overflow_hidden()
            .bg(c(CODE))
            .py(px(4.))
            .child(list)
    }

    fn render_revision(
        &mut self,
        entries: &[Entry],
        i: usize,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let rev = &entries.get(i)?.revision;
        let changes = &entries[i].changes;
        let prev_number = entries.get(i + 1).map(|p| p.revision.number);
        let open = self.open.contains(&rev.name);
        let now = now_unix();
        let name_el: AnyElement = if rev.replica_set {
            let key = ObjectKey::new(
                self.key.cluster.clone(),
                Kind::ReplicaSet,
                self.key.namespace.as_deref(),
                &rev.name,
            );
            div()
                .id(SharedString::from(format!("rev-link-{}", rev.name)))
                .role(Role::Link)
                .aria_label(rev.name.clone())
                .text_color(c(LINK))
                .cursor_pointer()
                .hover(|s| s.text_color(c(0xB2C8E3)))
                .child(rev.name.clone())
                .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                    let key = key.clone();
                    let beside = e.modifiers().secondary(cx);
                    this.state
                        .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
                }))
                .into_any_element()
        } else {
            div()
                .text_color(c(TEXT_SOFT))
                .child(rev.name.clone())
                .into_any_element()
        };
        let mut header = h_flex()
            .gap(px(12.))
            .items_center()
            .child(
                mono()
                    .w(px(48.))
                    .flex_none()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("#{}", rev.number)),
            )
            .child(
                div()
                    .min_w_0()
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(name_el),
            )
            .when(rev.current, |d| d.child(tone_pill("Current", Tone::Ok)))
            .child(div().flex_1());
        // A revision without a template (an odd item) offers no roll back.
        if !rev.current
            && rev.restore.is_object()
            && let Some(obj) = self.state.read(cx).store.get(&self.key)
            && Action::Rollback.kinds().contains(&obj.key.kind)
        {
            let id = SharedString::from(format!("rev-rollback-{}", rev.name));
            let same = entries
                .iter()
                .any(|e| e.revision.current && e.revision.template == rev.template);
            let btn = if same {
                // As kubectl, which skips such a roll back.
                disabled_btn(id, "Roll back to this")
                    .aria_description(
                        "Same pod template as the current revision: nothing would change",
                    )
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            "Same pod template as the current revision: nothing would change",
                        )
                        .build(window, cx)
                    })
            } else {
                let arg = Arg::Revision(RollbackTo {
                    number: rev.number,
                    template: rev.restore.clone(),
                });
                crate::actions::arg_btn(
                    &self.state,
                    &obj,
                    Action::Rollback,
                    Some(arg),
                    id,
                    "Roll back to this",
                    cx,
                )
            };
            header = header.child(btn.h(px(24.)).px(px(8.)).text_size(px(11.5)));
        }
        if let Some(r) = rev.replicas {
            header = header.child(
                div()
                    .text_size(px(12.))
                    .text_color(c(if r.desired > 0 { TEXT_SOFT } else { MUTED }))
                    .child(if r.desired == 0 {
                        "0 replicas".to_string()
                    } else {
                        format!("{}/{} ready", r.ready, r.desired)
                    }),
            );
        }
        header = header.child(
            div()
                .w(px(80.))
                .flex_none()
                .text_right()
                .text_size(px(12.))
                .text_color(c(MUTED))
                .child(ago(rev.created, now)),
        );
        let mut body = v_flex().gap(px(4.)).pl(px(60.));
        body = body.child(
            h_flex()
                .gap(px(8.))
                .items_baseline()
                .child(caption(if rev.images.len() == 1 {
                    "Image"
                } else {
                    "Images"
                }))
                .child(
                    mono()
                        .min_w_0()
                        .text_size(px(12.))
                        .text_color(c(TEXT_SOFT))
                        .child(rev.images.join(", ")),
                ),
        );
        if let Some(cause) = &rev.change_cause {
            body = body.child(
                h_flex()
                    .gap(px(8.))
                    .items_baseline()
                    .child(caption("Change cause"))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(c(TEXT_SOFT))
                            .child(cause.clone()),
                    ),
            );
        }
        match (changes, prev_number) {
            (Some(changes), Some(prev)) => {
                let mut list = v_flex().gap(px(2.));
                if changes.is_empty() {
                    list = list.child(
                        div()
                            .text_size(px(12.))
                            .text_color(c(MUTED))
                            .child("Same pod template"),
                    );
                }
                for ch in changes.iter().take(12) {
                    list = list.child(
                        div()
                            .text_size(px(12.))
                            .font_family(MONO_FONT)
                            .text_color(c(TEXT_SOFT))
                            .child(ch.text()),
                    );
                }
                if changes.len() > 12 {
                    list = list.child(caption(format!("… {} more", changes.len() - 12)));
                }
                let name = rev.name.clone();
                body = body.child(
                    h_flex()
                        .gap(px(8.))
                        .items_start()
                        .child(caption(format!("Since #{prev}")))
                        .child(list.flex_1().min_w_0())
                        .child(
                            div()
                                .id(SharedString::from(format!("rev-diff-{name}")))
                                .role(Role::Button)
                                .aria_label(if open { "Hide diff" } else { "Show diff" })
                                .aria_expanded(open)
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(c(LINK))
                                .cursor_pointer()
                                .hover(|s| s.text_color(c(0xB2C8E3)))
                                .child(if open { "Hide diff" } else { "Show diff" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle(&name);
                                    cx.notify();
                                })),
                        ),
                );
            }
            _ => {
                body = body.child(caption("The oldest revision kept"));
            }
        }
        let mut row = v_flex()
            .gap(px(8.))
            .py(px(12.))
            .border_b_1()
            .border_color(c(ROW_BORDER))
            .child(header)
            .child(body);
        if open && changes.is_some() {
            let name = rev.name.clone();
            row = row.child(self.render_diff(&name, cx));
        }
        Some(row)
    }
}

/// The template diff of revision `name` against the one before it.
fn template_diff(entries: &[Entry], name: &str) -> Option<orrery_core::compare::TextDiff> {
    let i = entries.iter().position(|e| e.revision.name == name)?;
    let prev = &entries.get(i + 1)?.revision;
    Some(rollout::template_diff(
        &prev.template,
        &entries[i].revision.template,
    ))
}

impl Render for RevisionsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.maybe_fetch(cx);
        let source = match self.key.kind {
            Kind::Deployment => "ReplicaSets",
            _ => "ControllerRevisions",
        };
        let mut col = v_flex().gap(px(4.));
        let header = h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Rollout history"),
            )
            .when_some(
                self.revisions.as_ref().and_then(|r| r.as_ref().ok()),
                |d, revs| {
                    d.child(caption(format!(
                        "{} revisions · from its {source}",
                        revs.len()
                    )))
                },
            )
            .when(self.loading, |d| d.child(caption("Loading…")))
            .child(div().flex_1());
        col = col.child(header);
        match &self.revisions {
            None => {
                col = col.child(caption(format!("Fetching its {source}…")));
            }
            Some(Err(e)) => {
                col = col.child(
                    v_flex()
                        .gap(px(6.))
                        .py(px(8.))
                        .child(h_flex().child(tone_pill("Couldn't load", Tone::Warning)))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SOFT))
                                .child(format!("Orrery cannot list its {source}: {e}")),
                        ),
                );
            }
            Some(Ok(revs)) if revs.is_empty() => {
                col = col.child(caption(format!("No {source} yet.")));
            }
            Some(Ok(entries)) => {
                // A cheap clone of the list, so rows can borrow it while the
                // panel builds diffs.
                let entries = entries.clone();
                for i in 0..entries.len() {
                    if let Some(row) = self.render_revision(&entries, i, cx) {
                        col = col.child(row);
                    }
                }
            }
        }
        v_flex()
            .id("revisions-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(div().max_w(px(900.)).child(card().child(col)))
    }
}
