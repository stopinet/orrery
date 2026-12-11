//! The resource graph of a Flux object (source → Kustomization / HelmRelease →
//! applied objects → what they own), a workload, a pod, a Service or an Ingress. Drag or scroll to pan, Ctrl/⌘ + scroll or
//! pinch to zoom, click a node to open it and a "N more" node to expand it.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::graph::{self, Graph, Node, NodeState};
use orrery_core::view::{Tone, class_tone};
use orrery_core::{Kind, ObjectKey};

use crate::nav::Page;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::throttle::{REBUILD_EVERY, Throttled};
use crate::widgets::*;

/// Node size and gaps at zoom 1.
/// Wide enough for the kind icon (9 + 28) beside the 236 the text needs.
const NODE_W: f32 = 273.;
const NODE_H: f32 = 56.;
const GAP_X: f32 = 72.;
const GAP_Y: f32 = 14.;
const PAD: f32 = 24.;
const MIN_ZOOM: f32 = 0.25;
/// Space kept clear above and below revealed nodes: the toolbar and the hint.
const TOP_CLEAR: f32 = 52.;
const BOTTOM_CLEAR: f32 = 36.;
const MAX_ZOOM: f32 = 2.;
/// Healthy edges.
const EDGE: u32 = 0x3A4452;
/// Selector, route and reference edges (a Service's pods, a workload's ConfigMaps).
const SELECT_EDGE: u32 = 0x3E5F86;
/// What is not part of a highlighted object's copies fades to this.
const DIMMED: f32 = 0.3;

/// Pan, zoom and expanded groups, remembered per object so that going back
/// to a graph shows it as it was left.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphView {
    pan: Point<Pixels>,
    zoom: f32,
    expanded: HashSet<String>,
    /// Zoom and pan were set (by Fit or by the user); otherwise fit on next paint.
    fitted: bool,
    /// The graph's size, pan and zoom of the last fit, while nobody has moved
    /// the view since: a graph that grows as its kinds load (a pod's owners)
    /// is fitted again.
    auto: Option<((f32, f32), Point<Pixels>, f32)>,
}

impl GraphView {
    /// Whether to fit now: not fitted yet, or the graph (now `size`) changed
    /// size since the last fit and the view was not moved after it.
    fn should_fit(&self, size: (f32, f32)) -> bool {
        !self.fitted
            || self
                .auto
                .is_some_and(|(s, pan, zoom)| s != size && pan == self.pan && zoom == self.zoom)
    }
}

impl Default for GraphView {
    fn default() -> Self {
        Self {
            pan: point(px(PAD), px(PAD)),
            zoom: 1.,
            expanded: HashSet::new(),
            fitted: false,
            auto: None,
        }
    }
}

/// What an open added to the graph. Node indices pick the occurrence (one
/// object can appear more than once); ids are checked against them.
enum Reveal {
    /// A nested Kustomization or HelmRelease: its node and everything below.
    Nested { index: usize, id: String },
    /// An "N more" group: the members it hid.
    Group {
        parent: usize,
        parent_id: String,
        kind: String,
        group: String,
    },
}

pub struct GraphPanel {
    key: ObjectKey,
    /// The pane it is in (by id), for remembering its view.
    pane: u64,
    state: Entity<AppState>,
    view: GraphView,
    /// Mouse position and pan when a drag started.
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// The drag moved far enough to not count as a click.
    dragged: bool,
    /// Viewport bounds in window coordinates, recorded while painting.
    viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The laid-out graph, keyed by the open nodes.
    graph: Throttled<(HashSet<String>, u64), Option<Arc<Graph>>>,
    /// Something was just opened: bring what it added into view on the next
    /// paint that knows the viewport.
    reveal: Option<Reveal>,
    /// The node under the pointer when its object is drawn more than once
    /// (index and id: the id is checked against a rebuilt graph).
    hovered: Option<(usize, String)>,
    /// The window's scale factor at the last render, for sizing icons.
    scale: f32,
    /// Whether the Graph tab is currently visible.
    active: bool,
    _subs: Vec<Subscription>,
}

impl GraphPanel {
    /// Pans while the left button is held after a press on the graph, once
    /// the pointer has moved more than a few pixels.
    fn drag_to(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some((start, pan)) = self.drag else {
            return;
        };
        if e.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let d = e.position - start;
        if f32::from(d.x).abs() + f32::from(d.y).abs() > 3. {
            self.dragged = true;
            // Its hover-out would come mid-drag and be ignored.
            self.hovered = None;
        }
        if self.dragged {
            self.view.pan = pan + d;
            cx.notify();
        }
    }

    pub fn new(key: ObjectKey, pane: u64, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&tick, |this: &mut Self, _: Entity<StoreTick>, cx| {
                if this.active {
                    cx.notify();
                }
            }),
        ];
        let view = state
            .read(cx)
            .detail_memory(pane, &key)
            .graph
            .unwrap_or_default();
        Self {
            key,
            pane,
            state,
            view,
            drag: None,
            dragged: false,
            scale: 1.,
            active: true,
            viewport: Rc::new(Cell::new(None)),
            graph: Throttled::new(REBUILD_EVERY),
            reveal: None,
            hovered: None,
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
            self.graph.cancel();
        }
    }

    fn set_zoom(&mut self, zoom: f32, around: Point<Pixels>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = zoom / self.view.zoom;
        // Keep the point under the cursor in place.
        self.view.pan = around - (around - self.view.pan) * ratio;
        self.view.zoom = zoom;
    }

    /// Zoom and pan so the whole graph fits (never above 100%).
    fn fit(&mut self, g: &Graph) {
        let Some(view) = self.viewport.get() else {
            return;
        };
        let (w, h) = extent(g);
        let zx = (f32::from(view.size.width) - 2. * PAD) / w;
        let zy = (f32::from(view.size.height) - 2. * PAD) / h;
        self.view.zoom = zx.min(zy).clamp(MIN_ZOOM, 1.);
        // Centre vertically when it is shorter than the viewport.
        let top = ((f32::from(view.size.height) - h * self.view.zoom) / 2.).max(PAD);
        self.view.pan = point(px(PAD), px(top));
        self.view.fitted = true;
        self.view.auto = Some(((w, h), self.view.pan, self.view.zoom));
    }

    fn should_fit(&self, g: &Graph) -> bool {
        self.view.should_fit(extent(g))
    }

    fn center(&self) -> Point<Pixels> {
        self.viewport
            .get()
            .map(|b| point(b.size.width / 2., b.size.height / 2.))
            .unwrap_or(point(px(300.), px(200.)))
    }

    /// `parent_ns`: whether `n` is named without its namespace: its parent
    /// shares it (a node's pods are not), or it is the root. `has_copies`: its
    /// object is drawn more than once, so hovering it highlights them all.
    /// `lit`: while some object's copies are highlighted, whether `n` is one.
    fn render_node(
        &self,
        i: usize,
        n: &Node,
        parent_ns: bool,
        has_copies: bool,
        lit: Option<bool>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let z = self.view.zoom;
        let (x, y) = position(n);
        let tone = match (&n.state, n.class()) {
            _ if n.warning && !n.problem => Tone::Warning,
            // Services report their type and metadata-only kinds nothing at all.
            (NodeState::Found(o), _)
                if o.key.kind == Kind::Service || o.status_text().is_empty() =>
            {
                Tone::Neutral
            }
            (_, Some(class)) => class_tone(class),
            _ => Tone::Muted,
        };
        let status: String = match &n.state {
            _ if n.note.is_some() => n.note.clone().unwrap_or_default(),
            NodeState::Found(o) => {
                let t = o.status_text();
                if o.key.kind == Kind::Service {
                    t
                } else if t.is_empty() {
                    "Present".into()
                } else {
                    t
                }
            }
            NodeState::Missing => "Missing".into(),
            NodeState::Loading => "Loading…".into(),
            NodeState::NotWatched => "Not watched".into(),
            NodeState::Failed(_) => "Couldn't load".into(),
            NodeState::Group { problems, .. } if *problems > 0 => {
                format!("{problems} need attention")
            }
            NodeState::Group { .. } => "Show all".into(),
        };
        let accent = match tone {
            Tone::Muted | Tone::Neutral | Tone::Default => c(CONTROL_BORDER),
            t => tone_fg(t),
        };
        let is_group = matches!(n.state, NodeState::Group { .. });
        let failed = match &n.state {
            NodeState::Failed(e) => Some(e.clone()),
            _ => None,
        };
        let is_root = n.key.as_ref() == Some(&self.key);
        let border = if is_root {
            c(ACCENT)
        } else if lit == Some(true) {
            c(LINK)
        } else if n.problem {
            c(DANGER)
        } else {
            c(BORDER)
        };
        let name = match (&n.namespace, &n.state) {
            (_, NodeState::Group { .. }) => n.name.clone(),
            // Pods and ReplicaSets share their parent's namespace (not a
            // node's: it has none).
            (Some(_), NodeState::Found(o))
                if parent_ns && matches!(o.key.kind, Kind::Pod | Kind::ReplicaSet) =>
            {
                n.name.clone()
            }
            (Some(ns), _) => format!("{ns}/{}", n.name),
            (None, _) => n.name.clone(),
        };
        let clickable = (n.key.is_some() && !is_root) || is_group;
        let key = n.key.clone();
        // A group's id starts with its parent's id, before the last `#`.
        let group = is_group
            .then(|| {
                let (parent_id, _) = n.id.rsplit_once('#')?;
                Some((
                    n.id.clone(),
                    n.parent?,
                    parent_id.to_string(),
                    n.kind.clone(),
                    n.group.clone(),
                ))
            })
            .flatten();
        // Nested Kustomizations / HelmReleases open in place from a strip on the right.
        let toggle = n.nested.filter(|n| n.objects > 0).map(|nested| {
            let open_id = format!("{}{}", graph::OPEN_PREFIX, n.id);
            let node_id = n.id.clone();
            let shown_open = nested.open;
            let (label, color) = if nested.open {
                ("−".to_string(), c(MUTED))
            } else if nested.problems > 0 {
                (format!("+{}", nested.objects), c(DANGER_TEXT))
            } else {
                (format!("+{}", nested.objects), c(LINK))
            };
            div()
                .id(("graph-toggle", i))
                .w(px(34. * z))
                .h_full()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .border_l_1()
                .border_color(c(BORDER))
                .text_size(px(11.5 * z))
                .text_color(color)
                .cursor_pointer()
                .hover(|s| s.bg(c(ACTIVE_ITEM_BG)))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if this.dragged {
                        return;
                    }
                    // Does what the button shows, so a second click while
                    // the rebuilt graph is still on its way does not undo
                    // the first.
                    // The user is arranging the graph: stop fitting it.
                    this.view.auto = None;
                    if shown_open {
                        this.view.expanded.remove(&open_id);
                    } else if this.view.expanded.insert(open_id.clone()) {
                        this.reveal = Some(Reveal::Nested {
                            index: i,
                            id: node_id.clone(),
                        });
                    }
                    cx.notify();
                }))
        });
        div()
            .id(("graph-node", i))
            .when_some(failed, |d, err| {
                d.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(err.clone()).build(window, cx)
                })
            })
            .absolute()
            .left(px(x * z) + self.view.pan.x)
            .top(px(y * z) + self.view.pan.y)
            .w(px(NODE_W * z))
            .h(px(NODE_H * z))
            .flex()
            .rounded(px(7. * z))
            .border_1()
            .border_color(border)
            .when(lit == Some(false), |d| d.opacity(DIMMED))
            .when(has_copies, |d| {
                let id = n.id.clone();
                d.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    // Nodes slide under the pointer while it pans the graph.
                    if this.drag.is_some() && this.dragged {
                        return;
                    }
                    let here = this
                        .hovered
                        .as_ref()
                        .is_some_and(|(at, hid)| *at == i && *hid == id);
                    if *hovered && !here {
                        this.hovered = Some((i, id.clone()));
                        cx.notify();
                    } else if !*hovered && here {
                        this.hovered = None;
                        cx.notify();
                    }
                }))
            })
            .when(is_group, |d| d.border_dashed())
            .bg(c(if lit == Some(true) {
                SELECTED_BG
            } else if n.problem {
                PROBLEM_ROW_BG
            } else {
                PANEL
            }))
            .overflow_hidden()
            .when(clickable, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(c(SELECTED_BG)))
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        if this.dragged {
                            return;
                        }
                        if let Some((id, parent, parent_id, kind, api_group)) = &group {
                            this.view.auto = None;
                            this.view.expanded.insert(id.clone());
                            this.reveal = Some(Reveal::Group {
                                parent: *parent,
                                parent_id: parent_id.clone(),
                                kind: kind.clone(),
                                group: api_group.clone(),
                            });
                            cx.notify();
                        } else if let Some(key) = key.clone() {
                            let beside = e.modifiers().secondary(cx);
                            this.state
                                .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
                        }
                    }))
            })
            .child(div().w(px(3. * z)).h_full().flex_none().bg(accent))
            // The slot is kept on nodes without an icon (groups, Flux objects),
            // so names line up down a column of mixed kinds.
            .child(
                div()
                    .flex_none()
                    .h_full()
                    .flex()
                    .items_center()
                    .pl(px(9. * z))
                    .child(
                        div()
                            .size(px(28. * z))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when_some(
                                node_icon(n).filter(|_| !is_group).and_then(|icon| {
                                    crate::assets::icon_image(icon, 28. * z, self.scale, cx)
                                }),
                                |d, (image, draw)| d.child(img(image).size(draw).flex_none()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .justify_center()
                    .gap(px(3. * z))
                    .px(px(9. * z))
                    .child(
                        h_flex()
                            .gap(px(6. * z))
                            .min_w_0()
                            .text_size(px(10.5 * z))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(c(LABEL))
                                    .child(n.kind.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(130. * z))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(match tone {
                                        Tone::Muted | Tone::Default => c(MUTED),
                                        t => tone_fg(t),
                                    })
                                    .child(status),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(if is_group { UI_FONT } else { MONO_FONT })
                            .text_size(px(12. * z))
                            .text_color(c(if is_group { LINK } else { TEXT }))
                            .child(name),
                    ),
            )
            .children(toggle)
            .into_any_element()
    }
}

/// A line from a parent to a child, at zoom 1.
struct Edge {
    from: Point<f32>,
    to: Point<f32>,
    /// On the way to a problem.
    bad: bool,
    /// A selector, route or reference rather than ownership.
    selected: bool,
    /// While some object's copies are highlighted: whether this leads to one.
    lit: Option<bool>,
}

/// Extra screen-pixel margin around the viewport kept when culling nodes/edges
/// so elements entering view render smoothly without edge clipping.
const CULL_MARGIN: f32 = 100.;

/// Visible region in zoom-1 graph coordinates `(min_x, min_y, max_x, max_y)`.
fn visible_graph_rect(
    view_size: (f32, f32),
    pan: (f32, f32),
    zoom: f32,
    margin: f32,
) -> (f32, f32, f32, f32) {
    let z = zoom.max(MIN_ZOOM);
    (
        (-margin - pan.0) / z,
        (-margin - pan.1) / z,
        (view_size.0 + margin - pan.0) / z,
        (view_size.1 + margin - pan.1) / z,
    )
}

fn node_visible(pos: (f32, f32), rect: (f32, f32, f32, f32)) -> bool {
    let (x, y) = pos;
    let (min_x, min_y, max_x, max_y) = rect;
    x + NODE_W >= min_x && x <= max_x && y + NODE_H >= min_y && y <= max_y
}

fn edge_visible(from: Point<f32>, to: Point<f32>, rect: (f32, f32, f32, f32)) -> bool {
    let (min_x, min_y, max_x, max_y) = rect;
    let ex0 = from.x.min(to.x);
    let ex1 = from.x.max(to.x);
    let ey0 = from.y.min(to.y);
    let ey1 = from.y.max(to.y);
    ex1 >= min_x && ex0 <= max_x && ey1 >= min_y && ey0 <= max_y
}

/// Top-left corner of a node at zoom 1.
fn position(n: &Node) -> (f32, f32) {
    (n.depth as f32 * (NODE_W + GAP_X), n.row * (NODE_H + GAP_Y))
}

/// Width and height of the laid-out graph at zoom 1.
fn extent(g: &Graph) -> (f32, f32) {
    let w = g.columns as f32 * (NODE_W + GAP_X) - GAP_X;
    let h = g.rows.max(1) as f32 * (NODE_H + GAP_Y) - GAP_Y;
    (w.max(1.), h.max(1.))
}

/// Whether objects may still appear in `g`: a kind it needs is on its first
/// list and actually being watched (an unreachable or signed-out cluster never
/// lists, so it is not "loading" forever).
pub fn loading(
    manager: &orrery_kube::ClusterManager,
    cluster: &orrery_core::ClusterId,
    g: &Graph,
) -> bool {
    g.listing.iter().any(|&k| manager.is_watching(cluster, k))
}

/// The area (x, y, width, height at zoom 1) of what `r` added, if it is there.
fn revealed_area(g: &Graph, r: &Reveal) -> Option<(f32, f32, f32, f32)> {
    let nodes = match r {
        Reveal::Nested { index, id } => g.subtree(*index, id)?,
        Reveal::Group {
            parent,
            parent_id,
            kind,
            group,
        } => g.group_members(*parent, parent_id, kind, group),
    };
    if nodes.is_empty() {
        return None;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for n in nodes.into_iter().map(|i| &g.nodes[i]) {
        let (x, y) = position(n);
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x + NODE_W);
        y1 = y1.max(y + NODE_H);
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// The pan and zoom that bring `area` (at zoom 1) into a viewport of `size`
/// with the least change: zoom out only as far as it needs to fit (never in),
/// then pan the least distance, favouring its top-left corner when it cannot
/// fit. `None` when it is already in view.
fn reveal(
    size: (f32, f32),
    pan: (f32, f32),
    zoom: f32,
    area: (f32, f32, f32, f32),
) -> Option<((f32, f32), f32)> {
    let (ax, ay, aw, ah) = area;
    let fit = ((size.0 - 2. * PAD) / aw).min((size.1 - TOP_CLEAR - BOTTOM_CLEAR) / ah);
    let z = fit.min(zoom).max(MIN_ZOOM.min(zoom));
    // Keep the area's top-left corner where it is on screen while zooming.
    let mut x = ax * zoom + pan.0 - ax * z;
    let mut y = ay * zoom + pan.1 - ay * z;
    // How far to move [start, start + len] into [min, max], the start winning.
    let shift = |start: f32, len: f32, min: f32, max: f32| {
        if start < min {
            min - start
        } else if start + len > max {
            (max - start - len).max(min - start)
        } else {
            0.
        }
    };
    x += shift(ax * z + x, aw * z, PAD, size.0 - PAD);
    y += shift(ay * z + y, ah * z, TOP_CLEAR, size.1 - BOTTOM_CLEAR);
    let moved = (x - pan.0).abs() > 0.5 || (y - pan.1).abs() > 0.5 || z != zoom;
    moved.then_some(((x, y), z))
}

impl Render for GraphPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scale = window.scale_factor();
        let state = self.state.read(cx);
        let store = state.store.clone();
        let info = state
            .clusters
            .iter()
            .find(|c| c.id == self.key.cluster)
            .cloned();
        // Rebuilt as soon as nodes open or close, at most once a second when
        // only the store changed, and never for a pan or zoom. Keyed by the
        // cluster's served signature too: discovery changes what shows as "Not
        // watched" without bumping the store revision.
        let signature = info.as_ref().map_or(0, |c| c.served_signature());
        let (key, expanded) = (self.key.clone(), self.view.expanded.clone());
        let wanted = (expanded.clone(), signature);
        let built = self.graph.get(
            &wanted,
            store.revision(),
            cx,
            |p| &mut p.graph,
            move || {
                let served = |k: Kind| info.as_ref().and_then(|c| c.serves(k)) != Some(false);
                let started = std::time::Instant::now();
                let g = graph::build(
                    &store,
                    &key,
                    &graph::Options {
                        expanded: &expanded,
                        expand_all: false,
                        served: &served,
                    },
                );
                tracing::debug!(
                    target: "orrery::perf",
                    us = started.elapsed().as_micros() as u64,
                    nodes = g.as_ref().map_or(0, |g| g.nodes.len()),
                    "graph built"
                );
                g.map(Arc::new)
            },
        );
        // Whether the graph shown already has what was just opened or closed.
        let current = built.as_ref().is_some_and(|(k, _)| *k == wanted);
        let g = match built {
            Some((_, Some(g))) => g,
            // The first build is still running (blank rather than a message
            // that would flash for a few milliseconds).
            None => return div().size_full().into_any_element(),
            Some((_, None)) => {
                return div()
                    .size_full()
                    .child(empty_state(
                        "Not loaded",
                        "The object is not in the store yet.",
                    ))
                    .into_any_element();
            }
        };
        if self.viewport.get().is_some() && self.should_fit(&g) {
            self.fit(&g);
        }
        // Kept until the viewport is known and the graph with the change is
        // built; dropped if the node is gone.
        if current
            && let Some(view) = self.viewport.get()
            && let Some(r) = self.reveal.take()
            && let Some(area) = revealed_area(&g, &r)
        {
            let size = (f32::from(view.size.width), f32::from(view.size.height));
            let pan = (f32::from(self.view.pan.x), f32::from(self.view.pan.y));
            if let Some(((x, y), zoom)) = reveal(size, pan, self.view.zoom, area) {
                self.view.pan = point(px(x), px(y));
                self.view.zoom = zoom;
            }
        }
        self.state
            .read(cx)
            .remember_graph(self.pane, &self.key, self.view.clone());
        let z = self.view.zoom;
        let pan = self.view.pan;

        let visible = self.viewport.get().map(|v| {
            visible_graph_rect(
                (f32::from(v.size.width), f32::from(v.size.height)),
                (f32::from(pan.x), f32::from(pan.y)),
                z,
                CULL_MARGIN,
            )
        });

        // The copies of the object under the pointer, when it has several. A
        // rebuild can move the node or take its copies away (and with them
        // its hover listener), or culling can hide it off-screen: then the
        // highlight ends.
        let copied = g.copied();
        if let Some((i, id)) = &self.hovered
            && !(g.nodes.get(*i).is_some_and(|n| {
                n.id == *id && visible.is_none_or(|rect| node_visible(position(n), rect))
            }) && copied[*i])
        {
            self.hovered = None;
        }
        let lit: HashSet<usize> = self
            .hovered
            .as_ref()
            .map(|(i, _)| g.copies(*i).into_iter().collect())
            .unwrap_or_default();
        let caption = self
            .hovered
            .as_ref()
            .and_then(|(i, _)| g.copies_caption(*i));
        let lit_state = |i: usize| (!lit.is_empty()).then(|| lit.contains(&i));

        // Edges: parent's right edge to child's left edge, problem paths in red;
        // while copies are highlighted, the lines to them stand out. Off-screen
        // edges are culled once the viewport is known.
        let edges: Vec<Edge> = g
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                let p = &g.nodes[n.parent?];
                let (px_, py) = position(p);
                let (cx_, cy) = position(n);
                let from = point(px_ + NODE_W, py + NODE_H / 2.);
                let to = point(cx_, cy + NODE_H / 2.);
                if let Some(rect) = visible
                    && !edge_visible(from, to, rect)
                {
                    return None;
                }
                Some(Edge {
                    from,
                    to,
                    bad: n.problem_below,
                    selected: n.selected,
                    lit: lit_state(i),
                })
            })
            .collect();
        let viewport = self.viewport.clone();
        let panel = cx.entity().downgrade();
        let tracker = panel.clone();
        let edges_canvas = canvas(
            move |bounds, _, _| bounds,
            move |bounds, _, window, cx| {
                // A pan follows the pointer wherever it goes, also over the
                // toolbar, which hides the panel from listeners on it.
                let mover = tracker.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        let _ = mover.update(cx, |this, cx| this.drag_to(e, cx));
                    }
                });
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                        // `dragged` stays until the next press: a click that
                        // ends a pan must not open what is under it.
                        let _ = tracker.update(cx, |this, _| this.drag = None);
                    }
                });
                let prev = viewport.replace(Some(bounds));
                if prev.is_none_or(|p| p.size != bounds.size) {
                    // Fit once the size is known, and re-cull nodes/edges when
                    // the window or split pane changes size.
                    cx.defer(move |cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                }
                let at = |p: Point<f32>| {
                    point(
                        bounds.origin.x + pan.x + px(p.x * z),
                        bounds.origin.y + pan.y + px(p.y * z),
                    )
                };
                // Healthy edges first so problem edges draw on top, and the
                // highlighted ones over both.
                for (problem, top) in [(false, false), (true, false), (false, true), (true, true)] {
                    for Edge {
                        from,
                        to,
                        bad,
                        selected,
                        lit,
                    } in &edges
                    {
                        if *bad != problem || (*lit == Some(true)) != top {
                            continue;
                        }
                        let mid = (from.x + to.x) / 2.;
                        let width = match (lit, problem) {
                            (Some(true), _) => 2.6,
                            (_, true) => 1.8,
                            _ => 1.2,
                        };
                        let mut path = PathBuilder::stroke(px(width * z.max(0.6)));
                        path.move_to(at(*from));
                        path.cubic_bezier_to(at(*to), at(point(mid, from.y)), at(point(mid, to.y)));
                        if let Ok(path) = path.build() {
                            let color = match (problem, selected, lit) {
                                (true, ..) => DANGER,
                                (false, _, Some(true)) => LINK,
                                (false, true, _) => SELECT_EDGE,
                                (false, false, _) => EDGE,
                            };
                            let mut color = c(color);
                            if *lit == Some(false) {
                                color.a = DIMMED;
                            }
                            window.paint_path(path, color);
                        }
                    }
                }
            },
        )
        .absolute()
        .size_full();

        let problems = g.problems();
        let loading = loading(&self.state.read(cx).manager, &self.key.cluster, &g);
        let nodes: Vec<AnyElement> = g
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| visible.is_none_or(|rect| node_visible(position(n), rect)))
            .map(|(i, n)| {
                // The root keeps its short name whatever sits left of it
                // (a static pod's owner is its node).
                let parent_ns = i == g.root
                    || n.parent
                        .and_then(|p| g.nodes.get(p))
                        .is_none_or(|p| p.namespace.is_some());
                self.render_node(i, n, parent_ns, copied[i], lit_state(i), cx)
            })
            .collect();
        let zoom_btn = |id: &'static str, label: &'static str| {
            btn(id, label).h(px(28.)).px(px(10.)).text_size(px(12.5))
        };
        let toolbar = h_flex()
            .absolute()
            .top(px(6.))
            .right(px(6.))
            .p(px(4.))
            .rounded(px(8.))
            // Opaque so nodes panned underneath do not show through, and
            // blocking the mouse so a click on it does not also open the node
            // under it (or start a pan); scrolling still pans and zooms.
            .bg(c(TABLE))
            .block_mouse_except_scroll()
            .gap(px(6.))
            .items_center()
            // Objects (and problems) may still appear while kinds load: say so
            // rather than show the count as final.
            .when(problems > 0, |d| {
                d.child(tone_pill(
                    format!(
                        "{problems}{} need attention",
                        if loading { "+" } else { "" }
                    ),
                    Tone::Danger,
                ))
            })
            .when(loading, |d| {
                d.child(
                    div()
                        .px(px(6.))
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child("Loading…"),
                )
            })
            .when(!self.view.expanded.is_empty(), |d| {
                d.child(zoom_btn("graph-collapse", "Collapse").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.view.expanded.clear();
                        cx.notify();
                    },
                )))
            })
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .w(px(42.))
                    .text_right()
                    .child(format!("{:.0}%", z * 100.)),
            )
            .child(
                zoom_btn("graph-zoom-out", "−")
                    .aria_label("Zoom out")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let c = this.center();
                        this.set_zoom(this.view.zoom / 1.25, c);
                        cx.notify();
                    })),
            )
            .child(
                zoom_btn("graph-zoom-in", "+")
                    .aria_label("Zoom in")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let c = this.center();
                        this.set_zoom(this.view.zoom * 1.25, c);
                        cx.notify();
                    })),
            )
            .child(
                zoom_btn("graph-fit", "Fit")
                    .aria_label("Fit graph to view")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.view.fitted = false;
                        cx.notify();
                    })),
            );

        div()
            .id("graph")
            .relative()
            .size_full()
            .overflow_hidden()
            .rounded(px(8.))
            .border_1()
            .border_color(c(BORDER_SOFT))
            .bg(c(TABLE))
            .on_scroll(cx.listener(|this, e: &ScrollEvent, _, cx| {
                let d = e.delta.pixel_delta(px(20.));
                if e.modifiers.control || e.modifiers.platform {
                    let origin = this.viewport.get().map(|b| b.origin).unwrap_or_default();
                    // Wheel up zooms in, about 15% per notch.
                    let factor = (f32::from(d.y) * 0.0025).exp();
                    this.set_zoom(this.view.zoom * factor, e.position - origin);
                } else {
                    this.view.pan += d;
                }
                cx.notify();
            }))
            .on_pinch(cx.listener(|this, e: &PinchEvent, _, cx| {
                let origin = this.viewport.get().map(|b| b.origin).unwrap_or_default();
                this.set_zoom(this.view.zoom * (1. + e.delta), e.position - origin);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, _| {
                    this.drag = Some((e.position, this.view.pan));
                    this.dragged = false;
                }),
            )
            // Moves and the release are followed window-wide (see the edges
            // canvas), so a pan carries on over the toolbar and outside.
            .child(edges_canvas)
            .children(nodes)
            .child(toolbar)
            .child(
                // One line, cut short rather than running past the panel.
                h_flex().absolute().bottom(px(4.)).left(px(8.)).right(px(8.)).child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(c(TABLE))
                    .text_size(px(11.5))
                    .text_color(c(if caption.is_some() { TEXT_SOFT } else { FAINT }))
                    .child(if let Some(caption) = caption {
                        SharedString::from(caption)
                    } else {
                        SharedString::from(
                            if matches!(self.key.kind, Kind::Kustomization | Kind::HelmRelease) {
                                "Drag to pan · Ctrl + scroll to zoom · click a node to open it, \
                         + to open a nested one · blue lines: pods a Service selects"
                            } else {
                                "Drag to pan · Ctrl + scroll to zoom · click a node to open it · \
                         blue lines: selected, routed to or referenced, not owned"
                            },
                        )
                    }),
                ),
            )
            .into_any_element()
    }
}

/// A node's kind icon: its object's when loaded (so Helm releases, stored as
/// Secrets, get none), else the one for its group and kind.
fn node_icon(n: &Node) -> Option<&'static str> {
    match &n.key {
        Some(key) => crate::assets::object_icon(key.kind),
        None => crate::assets::kind_icon(&n.group, &n.kind),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BOTTOM_CLEAR, GraphView, PAD, TOP_CLEAR, edge_visible, node_visible, reveal,
        visible_graph_rect,
    };
    use gpui_kit::gpui::{point, px};

    const VIEW: (f32, f32) = (800., 600.);

    #[test]
    fn a_growing_graph_is_fitted_again_until_the_view_is_moved() {
        let mut v = GraphView::default();
        assert!(v.should_fit((100., 50.)), "never fitted");
        // Fitted to a graph that is still loading.
        v.fitted = true;
        v.auto = Some(((100., 50.), v.pan, v.zoom));
        assert!(!v.should_fit((100., 50.)));
        // Its owners loaded: bigger, so fitted again.
        assert!(v.should_fit((300., 50.)));
        // Panned or zoomed since: left alone.
        v.pan = point(px(80.), px(10.));
        assert!(!v.should_fit((300., 50.)));
        v.pan = v.auto.unwrap().1;
        v.zoom = 0.5;
        assert!(!v.should_fit((300., 50.)));
        // A node opened: left alone too.
        v.zoom = v.auto.unwrap().2;
        v.auto = None;
        assert!(!v.should_fit((300., 50.)));
    }

    #[test]
    fn reveal_leaves_visible_areas_alone() {
        assert_eq!(reveal(VIEW, (24., 60.), 1., (0., 0., 300., 200.)), None);
    }

    #[test]
    fn reveal_pans_the_least_to_show_an_area_that_fits() {
        // Below the bottom edge: scrolled up just enough, zoom kept.
        let ((x, y), z) = reveal(VIEW, (0., 0.), 1., (100., 500., 200., 200.)).unwrap();
        assert_eq!((x, z), (0., 1.));
        assert_eq!(500. + y + 200., VIEW.1 - BOTTOM_CLEAR);
    }

    #[test]
    fn reveal_zooms_out_only_as_far_as_needed_and_keeps_the_top_left_visible() {
        // 1500 wide does not fit at 100%: zoomed out to fit the width.
        let ((x, y), z) = reveal(VIEW, (0., 0.), 1., (200., 100., 1500., 100.)).unwrap();
        assert!((z - (VIEW.0 - 2. * PAD) / 1500.).abs() < 1e-4);
        assert!((200. * z + x - PAD).abs() < 0.01);
        assert!(100. * z + y >= TOP_CLEAR);
        // Too big even at the minimum zoom: its top-left corner is shown.
        let ((x, y), z) = reveal(VIEW, (0., 0.), 1., (200., 300., 9000., 9000.)).unwrap();
        assert_eq!(z, super::MIN_ZOOM);
        assert!((200. * z + x - PAD).abs() < 0.01 && (300. * z + y - TOP_CLEAR).abs() < 0.01);
        // Kept clear of the toolbar: an area just under it moves down.
        let ((_, y), _) = reveal(VIEW, (0., 0.), 1., (0., 10., 100., 100.)).unwrap();
        assert_eq!(10. + y, TOP_CLEAR);
        // Never zooms in, even when the area is small.
        let (_, z) = reveal(VIEW, (0., 0.), 0.5, (2000., 0., 100., 100.)).unwrap();
        assert_eq!(z, 0.5);
    }

    #[test]
    fn viewport_culling_keeps_overlapping_nodes_and_edges() {
        let rect = visible_graph_rect((800., 600.), (0., 0.), 1.0, 50.);
        assert!(node_visible((10., 10.), rect));
        assert!(
            node_visible((-250., 10.), rect),
            "partially inside left margin"
        );
        assert!(!node_visible((-400., 10.), rect), "fully left of viewport");
        assert!(!node_visible((900., 10.), rect), "fully right of viewport");
        // An edge spanning across the viewport is still visible even though both
        // endpoints lie outside it.
        assert!(edge_visible(point(-200., 100.), point(1000., 200.), rect));
        assert!(!edge_visible(
            point(-200., -200.),
            point(1000., -100.),
            rect
        ));
    }
}
