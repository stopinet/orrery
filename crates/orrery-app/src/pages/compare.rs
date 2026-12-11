//! The Compare tab: the object next to the same object (kind, namespace and
//! name) in another connected cluster, as a line diff of their normalised
//! YAML (see `orrery_core::compare`). Secrets are compared key by key, by
//! fingerprints taken where they were fetched; their values are never shown.

use gpui_kit::component::diff::DiffState;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;
use orrery_core::compare::{Comparison, KeyState};
use orrery_core::inventory::{EntryState, absent};
use orrery_core::view::Tone;
use orrery_core::{ClusterId, Kind, ObjectKey};

use crate::pace::{Pace, REFETCH_EVERY};
use crate::pages::yaml_editor::{diff_file_from_text_diff, diff_mode_toggle, render_diff_surface};
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::widgets::*;

/// Whether objects of `kind` can be compared across clusters. Events and
/// Helm release Secrets are about one cluster's history.
pub fn comparable(kind: Kind) -> bool {
    !matches!(kind, Kind::Event | Kind::HelmChartRelease)
}

/// Connected clusters other than `this`, in display order.
pub fn other_clusters(state: &AppState, this: &ClusterId) -> Vec<ClusterId> {
    state
        .clusters
        .iter()
        .filter(|c| &c.id != this && c.state.is_usable())
        .map(|c| c.id.clone())
        .collect()
}

/// What a finished fetch was for: the other cluster and both objects'
/// resource versions, so a change on either side fetches again.
type FetchKey = (ClusterId, String, String);

pub struct ComparePanel {
    key: ObjectKey,
    state: Entity<AppState>,
    /// The cluster picked by the user; otherwise the default.
    picked: Option<ClusterId>,
    result: Option<(FetchKey, Result<Comparison, String>)>,
    /// Retained diff surface: preserves mode, scroll, selection, and expanded
    /// folds when status-only refetches produce identical normalized YAML.
    diff_state: Entity<DiffState>,
    loading: Option<FetchKey>,
    /// Refetches after either object changed, at most every two seconds.
    pace: Pace,
    /// Whether the Compare tab is currently visible.
    active: bool,
    _fetch: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl ComparePanel {
    pub fn new(key: ObjectKey, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let diff_state = cx.new(|cx| DiffState::new([], cx));
        let subs = vec![
            cx.observe(&tick, |this: &mut Self, _: Entity<StoreTick>, cx| {
                if this.active {
                    cx.notify();
                }
            }),
            cx.observe(&state, |this: &mut Self, _, cx| {
                if this.active {
                    cx.notify();
                }
            }),
        ];
        let this = Self {
            key,
            state,
            picked: None,
            result: None,
            diff_state,
            loading: None,
            pace: Pace::new(REFETCH_EVERY),
            active: true,
            _fetch: None,
            _subs: subs,
        };
        this.touch(cx);
        this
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
            self.loading = None;
            self.pace.cancel();
        }
    }

    /// Watches the kind in the other clusters, so the store knows whether
    /// they have the object. Called with the page's keep-alive.
    pub fn touch(&self, cx: &App) {
        let s = self.state.read(cx);
        let others = other_clusters(s, &self.key.cluster);
        s.manager.watch(&others, &[self.key.kind]);
    }

    fn other_key(&self, other: &ClusterId) -> ObjectKey {
        ObjectKey {
            cluster: other.clone(),
            ..self.key.clone()
        }
    }

    /// The picked cluster, or the first other connected cluster that has the
    /// object (the first one at all while none has).
    fn other(&self, cx: &App) -> Option<ClusterId> {
        let s = self.state.read(cx);
        let others = other_clusters(s, &self.key.cluster);
        if let Some(p) = self.picked.as_ref().filter(|p| others.contains(p)) {
            return Some(p.clone());
        }
        others
            .iter()
            .find(|c| s.store.get(&self.other_key(c)).is_some())
            .or(others.first())
            .cloned()
    }

    fn fetch(&mut self, key: FetchKey, cx: &mut Context<Self>) {
        self.loading = Some(key.clone());
        let manager = self.state.read(cx).manager.clone();
        let left = manager.fetch_for_compare(&self.key);
        let right = manager.fetch_for_compare(&self.other_key(&key.0));
        let kind = self.key.kind;
        let other = key.0.clone();
        let this_cluster = self.key.cluster.clone();
        let path = format!(
            "{}.yaml",
            orrery_core::export::sanitize_filename(&self.key.name)
        );
        self._fetch = Some(cx.spawn(async move |this, cx| {
            let cancelled = || Err::<serde_json::Value, String>("request cancelled".into());
            let l = left.await.unwrap_or_else(|_| cancelled());
            let r = right.await.unwrap_or_else(|_| cancelled());
            let built = match (l, r) {
                (Ok(l), Ok(r)) => {
                    let compared = cx
                        .background_executor()
                        .spawn(async move {
                            let comparison = Comparison::new(kind, &l, &r);
                            let file = diff_file_from_text_diff(&path, &comparison.diff);
                            (comparison, file)
                        })
                        .await;
                    Ok(compared)
                }
                (Err(e), _) => Err(format!("{this_cluster}: {e}")),
                (_, Err(e)) => Err(format!("{other}: {e}")),
            };
            let _ = this.update(cx, |p, cx| {
                let result = built.map(|(comparison, file)| {
                    // Most refetches follow a status write and leave the
                    // normalized YAML alone: skip reinstalling files to keep
                    // expanded context, scroll position, and selection.
                    let unchanged = matches!(&p.result, Some((k, Ok(old)))
                        if k.0 == other && old.diff.same_text(&comparison.diff));
                    if !unchanged {
                        p.diff_state.update(cx, |s, cx| s.set_files([file], cx));
                    }
                    comparison
                });
                p.result = Some((key, result));
                p.loading = None;
                cx.notify();
            });
        }));
    }

    fn render_picker(&self, other: Option<&ClusterId>, cx: &mut Context<Self>) -> Div {
        let others = other_clusters(self.state.read(cx), &self.key.cluster);
        let mut chips = h_flex().flex_wrap().gap(px(6.)).items_center();
        for id in others {
            let on = other == Some(&id);
            let pick = id.clone();
            chips = chips.child(
                h_flex()
                    .id(SharedString::from(format!("cmp-{id}")))
                    .role(Role::Button)
                    .aria_label(id.to_string())
                    .aria_selected(on)
                    .gap(px(6.))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(if on { ACCENT } else { CONTROL_BORDER }))
                    .bg(c(if on { SELECTED_BG } else { CONTROL_BG }))
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .text_color(c(TEXT))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(ACTIVE_ITEM_BG)))
                    .child(cluster_dot(&id, 7.))
                    .child(id.to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.picked = Some(pick.clone());
                        cx.notify();
                    })),
            );
        }
        h_flex()
            .gap(px(10.))
            .items_center()
            .flex_wrap()
            .child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .text_size(px(12.5))
                    .text_color(c(LABEL))
                    .child(cluster_dot(&self.key.cluster, 7.))
                    .child(
                        mono()
                            .text_color(c(TEXT_SOFT))
                            .child(self.key.cluster.to_string()),
                    )
                    .child("compared with"),
            )
            .child(chips)
    }

    fn render_secret_keys(&self, keys: &[(String, KeyState)], other: &ClusterId) -> Div {
        let mut rows = v_flex();
        for (k, state) in keys {
            let (text, tone) = match state {
                KeyState::Same => ("Same".to_string(), Tone::Ok),
                KeyState::Differs => ("Differs".to_string(), Tone::Warning),
                KeyState::OnlyLeft => (format!("Only in {}", self.key.cluster), Tone::Danger),
                KeyState::OnlyRight => (format!("Only in {other}"), Tone::Danger),
            };
            rows = rows.child(
                h_flex()
                    .py(px(5.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(c(ROW_BORDER))
                    .text_size(px(12.5))
                    .child(mono().flex_1().min_w_0().child(k.clone()))
                    .child(div().flex_none().child(tone_pill(text, tone))),
            );
        }
        if keys.is_empty() {
            rows = rows.child(caption("Neither Secret has data."));
        }
        card()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Secret keys"),
                    )
                    .child(caption("Values are compared in memory and never shown.")),
            )
            .child(rows)
    }
}

/// A clear note in place of the diff.
fn note(title: impl Into<SharedString>, tone: Tone, body: impl Into<SharedString>) -> Div {
    v_flex()
        .gap(px(8.))
        .p(px(16.))
        .border_1()
        .border_color(c(BORDER))
        .rounded(px(10.))
        .bg(c(PANEL))
        .child(h_flex().child(tone_pill(title, tone)))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(c(TEXT_SOFT))
                .child(body.into()),
        )
}

impl Render for ComparePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let other = self.other(cx);
        let mut col = v_flex()
            .size_full()
            .gap(px(12.))
            .child(self.render_picker(other.as_ref(), cx));
        let Some(other) = other else {
            return col.child(note(
                "No other cluster",
                Tone::Neutral,
                "Connect another cluster to compare this object with it.",
            ));
        };
        let s = self.state.read(cx);
        let kind = self.key.kind;
        let what = format!(
            "{} {}{}",
            kind.kind_name(),
            self.key
                .namespace
                .as_deref()
                .map(|ns| format!("{ns}/"))
                .unwrap_or_default(),
            self.key.name
        );
        let Some(left) = s.store.get(&self.key) else {
            return col.child(note(
                "Loading…",
                Tone::Neutral,
                "Waiting for this object to appear in the watch (it may have been deleted).",
            ));
        };
        let right_key = self.other_key(&other);
        let right = s.store.get(&right_key);
        let Some(right) = right else {
            let info = s.info(&other);
            let served = |k: Kind| info.and_then(|c| c.serves(k)) != Some(false);
            let (title, tone, body) = match absent(&s.store, &other, kind, &served) {
                EntryState::Missing => (
                    "Missing".to_string(),
                    Tone::Danger,
                    format!("{other} has no {what}."),
                ),
                EntryState::NotWatched => (
                    "Not watched".to_string(),
                    Tone::Neutral,
                    format!("{other} does not serve {}.", kind.title()),
                ),
                EntryState::Failed(e) => (
                    "Couldn't load".to_string(),
                    Tone::Warning,
                    format!("Orrery cannot list {} in {other}: {e}", kind.title()),
                ),
                EntryState::Loading | EntryState::Found(_) => (
                    "Loading…".to_string(),
                    Tone::Neutral,
                    format!("{other} is still loading {}.", kind.title()),
                ),
            };
            return col.child(note(title, tone, body));
        };
        let key: FetchKey = (
            other.clone(),
            left.resource_version.clone(),
            right.resource_version.clone(),
        );
        let current = self.result.as_ref().filter(|(k, _)| k.0 == other);
        let stale = current.is_none_or(|(k, _)| k != &key);
        if stale && self.loading.as_ref() != Some(&key) {
            // A first fetch for this cluster goes at once; refetches are paced.
            if current.is_none() || self.pace.start(cx, |p| &mut p.pace) {
                self.fetch(key, cx);
            }
        }
        let Some((_, result)) = self.result.as_ref().filter(|(k, _)| k.0 == other) else {
            return col.child(note(
                "Loading…",
                Tone::Neutral,
                format!("Fetching {what} from both clusters."),
            ));
        };
        let cmp = match result {
            Ok(c) => c,
            Err(e) => return col.child(note("Couldn't load", Tone::Warning, e.clone())),
        };
        let tone = if cmp.identical() {
            Tone::Ok
        } else {
            Tone::Warning
        };
        let entity = cx.entity().downgrade();
        let diff_mode = self.diff_state.read(cx).mode();
        col = col.child(
            h_flex()
                .gap(px(12.))
                .items_center()
                .flex_wrap()
                .child(tone_pill(cmp.summary(), tone))
                .child(
                    h_flex()
                        .gap(px(14.))
                        .text_size(px(12.))
                        .text_color(c(LABEL))
                        .child(
                            h_flex()
                                .gap(px(5.))
                                .child(div().text_color(c(DANGER_TEXT)).child("−"))
                                .child(self.key.cluster.to_string()),
                        )
                        .child(
                            h_flex()
                                .gap(px(5.))
                                .child(div().text_color(c(OK)).child("+"))
                                .child(other.to_string()),
                        ),
                )
                .child(diff_mode_toggle(
                    "cmp-diff-mode",
                    diff_mode,
                    move |mode, _, cx| {
                        let _ = entity.update(cx, |p, cx| {
                            p.diff_state.update(cx, |s, cx| s.set_mode(mode, cx));
                            cx.notify();
                        });
                    },
                ))
                .child(div().flex_1())
                .child(caption(
                    "Status, server-set metadata and per-cluster IPs and node ports are ignored",
                )),
        );
        if let Some(keys) = &cmp.secret_keys {
            col = col.child(self.render_secret_keys(keys, &other));
        }
        col.child(
            div()
                .flex_1()
                .min_h(px(120.))
                .child(render_diff_surface(&self.diff_state)),
        )
    }
}
