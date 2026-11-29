//! The Revisions tab of Deployments, StatefulSets and DaemonSets: their
//! rollout history (ReplicaSets or ControllerRevisions, newest first), what
//! changed in each against the one before, and that change as a diff of the
//! pod template. Read-only: there is no rollback.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::rollout::{self, Revision};
use orrery_core::time::{ago, now_unix};
use orrery_core::view::Tone;
use orrery_core::{Kind, ObjectKey};

use crate::nav::Page;
use crate::pages::diffview::DiffView;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::widgets::*;

/// The least time between two fetches while the workload keeps changing.
const REFETCH_EVERY: Duration = Duration::from_secs(2);
/// Diff rows shown under a revision before the rest is cut off.
const MAX_DIFF_ROWS: usize = 400;

pub struct RevisionsPanel {
    key: ObjectKey,
    state: Entity<AppState>,
    revisions: Option<Result<Vec<Revision>, String>>,
    /// The workload's resource version the shown history was fetched at.
    fetched_rv: Option<String>,
    loading: bool,
    last_fetch: Option<Instant>,
    /// Revisions whose template diff is open, by name.
    open: Vec<String>,
    /// Template diffs against the previous revision, by revision name.
    diffs: HashMap<String, DiffView>,
    _fetch: Option<Task<()>>,
    _wake: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl RevisionsPanel {
    pub fn new(key: ObjectKey, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let subs = vec![cx.observe(&tick, |_, _: Entity<StoreTick>, cx| cx.notify())];
        Self {
            key,
            state,
            revisions: None,
            fetched_rv: None,
            loading: false,
            last_fetch: None,
            open: Vec::new(),
            diffs: HashMap::new(),
            _fetch: None,
            _wake: None,
            _subs: subs,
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
        if let Some(wait) = self
            .last_fetch
            .map(|t| REFETCH_EVERY.saturating_sub(t.elapsed()))
            .filter(|w| !w.is_zero())
        {
            if self._wake.is_none() {
                self._wake = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |p, cx| {
                        p._wake = None;
                        cx.notify();
                    });
                }));
            }
            return;
        }
        self.fetch(rv, cx);
    }

    fn fetch(&mut self, rv: Option<String>, cx: &mut Context<Self>) {
        self.loading = true;
        self.last_fetch = Some(Instant::now());
        let rx = self.state.read(cx).manager.fetch_revisions(&self.key);
        self._fetch = Some(cx.spawn(async move |this, cx| {
            let result = rx
                .await
                .unwrap_or_else(|_| Err("request cancelled".into()))
                .map(|(owner, items)| rollout::revisions(&owner, &items));
            let _ = this.update(cx, |p, cx| {
                p.loading = false;
                p.fetched_rv = rv;
                // Diffs are rebuilt from the new templates when shown.
                p.diffs.clear();
                p.revisions = Some(result);
                cx.notify();
            });
        }));
    }

    fn toggle(&mut self, name: &str) {
        if let Some(i) = self.open.iter().position(|n| n == name) {
            self.open.remove(i);
        } else {
            self.open.push(name.to_string());
        }
    }

    /// The template diff of revision `i` against revision `i + 1`.
    fn diff_view(&mut self, i: usize, cx: &App) -> Option<&DiffView> {
        let revs = self.revisions.as_ref()?.as_ref().ok()?;
        let (rev, prev) = (revs.get(i)?, revs.get(i + 1)?);
        if !self.diffs.contains_key(&rev.name) {
            let diff = rollout::template_diff(&prev.template, &rev.template);
            let view = DiffView::new(diff, cx);
            self.diffs.insert(rev.name.clone(), view);
        }
        self.diffs.get(&rev.name)
    }

    fn render_diff(&mut self, i: usize, name: &str, cx: &mut Context<Self>) -> Div {
        let entity = cx.entity().downgrade();
        let name = name.to_string();
        let Some(view) = self.diff_view(i, cx) else {
            return div()
                .text_size(px(12.))
                .text_color(c(MUTED))
                .child("The oldest revision kept: nothing to compare it with.");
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

    fn render_revision(&mut self, i: usize, cx: &mut Context<Self>) -> Option<Div> {
        let revs = self.revisions.as_ref()?.as_ref().ok()?;
        let rev = revs.get(i)?.clone();
        let changes = revs
            .get(i + 1)
            .map(|prev| rollout::changes(&prev.template, &rev.template));
        let prev_number = revs.get(i + 1).map(|p| p.number);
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
                .text_color(c(LINK))
                .cursor_pointer()
                .hover(|s| s.text_color(c(0xB2C8E3)))
                .child(rev.name.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    let key = key.clone();
                    this.state
                        .update(cx, |s, cx| s.navigate(Page::Detail(key), cx));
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
        match (&changes, prev_number) {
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
            row = row.child(self.render_diff(i, &name, cx));
        }
        Some(row)
    }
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
            .child(div().flex_1())
            .child(caption(
                "Read-only: roll back with kubectl or your GitOps tool",
            ));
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
            Some(Ok(revs)) => {
                let n = revs.len();
                for i in 0..n {
                    if let Some(row) = self.render_revision(i, cx) {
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
