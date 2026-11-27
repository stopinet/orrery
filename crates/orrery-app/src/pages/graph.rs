//! The resource graph of a Flux object: source → Kustomization / HelmRelease →
//! applied objects → what they own. Drag or scroll to pan, Ctrl/⌘ + scroll or
//! pinch to zoom, click a node to open it and a "N more" node to expand it.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::graph::{self, Graph, Node, NodeState};
use orrery_core::view::{Tone, class_tone};
use orrery_core::{Kind, ObjectKey};

use crate::nav::Page;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::widgets::*;

/// Node size and gaps at zoom 1.
const NODE_W: f32 = 236.;
const NODE_H: f32 = 56.;
const GAP_X: f32 = 72.;
const GAP_Y: f32 = 14.;
const PAD: f32 = 24.;
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 2.;
/// Healthy edges.
const EDGE: u32 = 0x3A4452;

pub struct GraphPanel {
    key: ObjectKey,
    state: Entity<AppState>,
    pan: Point<Pixels>,
    zoom: f32,
    /// Mouse position and pan when a drag started.
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// The drag moved far enough to not count as a click.
    dragged: bool,
    expanded: HashSet<String>,
    /// Viewport bounds in window coordinates, recorded while painting.
    viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    fitted: bool,
    _subs: Vec<Subscription>,
}

impl GraphPanel {
    pub fn new(key: ObjectKey, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let subs = vec![cx.observe(&tick, |_, _: Entity<StoreTick>, cx| cx.notify())];
        Self {
            key,
            state,
            pan: point(px(PAD), px(PAD)),
            zoom: 1.,
            drag: None,
            dragged: false,
            expanded: HashSet::new(),
            viewport: Rc::new(Cell::new(None)),
            fitted: false,
            _subs: subs,
        }
    }

    /// Kinds this graph needs watched (called by the detail page's `touch`).
    pub fn watch_kinds(&self, cx: &App) -> Vec<Kind> {
        self.state
            .read(cx)
            .store
            .get(&self.key)
            .map(|o| graph::watch_kinds(&o))
            .unwrap_or_default()
    }

    fn set_zoom(&mut self, zoom: f32, around: Point<Pixels>) {
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let ratio = zoom / self.zoom;
        // Keep the point under the cursor in place.
        self.pan = around - (around - self.pan) * ratio;
        self.zoom = zoom;
    }

    /// Zoom and pan so the whole graph fits (never above 100%).
    fn fit(&mut self, g: &Graph) {
        let Some(view) = self.viewport.get() else {
            return;
        };
        let (w, h) = extent(g);
        let zx = (f32::from(view.size.width) - 2. * PAD) / w;
        let zy = (f32::from(view.size.height) - 2. * PAD) / h;
        self.zoom = zx.min(zy).clamp(MIN_ZOOM, 1.);
        // Centre vertically when it is shorter than the viewport.
        let top = ((f32::from(view.size.height) - h * self.zoom) / 2.).max(PAD);
        self.pan = point(px(PAD), px(top));
        self.fitted = true;
    }

    fn center(&self) -> Point<Pixels> {
        self.viewport
            .get()
            .map(|b| point(b.size.width / 2., b.size.height / 2.))
            .unwrap_or(point(px(300.), px(200.)))
    }

    fn render_node(&self, i: usize, n: &Node, cx: &mut Context<Self>) -> AnyElement {
        let z = self.zoom;
        let (x, y) = position(n);
        let tone = match (&n.state, n.class()) {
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
        let is_root = n.key.as_ref() == Some(&self.key);
        let border = if is_root {
            c(ACCENT)
        } else if n.problem {
            c(DANGER)
        } else {
            c(BORDER)
        };
        let name = match (&n.namespace, &n.state) {
            (_, NodeState::Group { .. }) => n.name.clone(),
            // Pods and ReplicaSets share their parent's namespace.
            (Some(_), NodeState::Found(o))
                if matches!(o.key.kind, Kind::Pod | Kind::ReplicaSet) =>
            {
                n.name.clone()
            }
            (Some(ns), _) => format!("{ns}/{}", n.name),
            (None, _) => n.name.clone(),
        };
        let clickable = (n.key.is_some() && !is_root) || is_group;
        let key = n.key.clone();
        let group_id = is_group.then(|| n.id.clone());
        div()
            .id(("graph-node", i))
            .absolute()
            .left(px(x * z) + self.pan.x)
            .top(px(y * z) + self.pan.y)
            .w(px(NODE_W * z))
            .h(px(NODE_H * z))
            .flex()
            .rounded(px(7. * z))
            .border_1()
            .border_color(border)
            .when(is_group, |d| d.border_dashed())
            .bg(c(if n.problem { PROBLEM_ROW_BG } else { PANEL }))
            .overflow_hidden()
            .when(clickable, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(c(SELECTED_BG)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.dragged {
                            return;
                        }
                        if let Some(id) = &group_id {
                            this.expanded.insert(id.clone());
                            cx.notify();
                        } else if let Some(key) = key.clone() {
                            this.state
                                .update(cx, |s, cx| s.navigate(Page::Detail(key), cx));
                        }
                    }))
            })
            .child(div().w(px(3. * z)).h_full().flex_none().bg(accent))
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
            .into_any_element()
    }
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

impl Render for GraphPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let store = state.store.clone();
        let info = state.clusters.iter().find(|c| c.id == self.key.cluster);
        let served = |k: Kind| info.and_then(|c| c.serves(k)) != Some(false);
        let built = graph::build(&store, &self.key, &self.expanded, &served);
        let Some(g) = built else {
            return div()
                .size_full()
                .child(empty_state(
                    "Not loaded",
                    "The object is not in the store yet.",
                ))
                .into_any_element();
        };
        if !self.fitted && self.viewport.get().is_some() {
            self.fit(&g);
        }
        let z = self.zoom;
        let pan = self.pan;

        // Edges: parent's right edge to child's left edge, problem paths in red.
        let edges: Vec<(Point<f32>, Point<f32>, bool)> = g
            .nodes
            .iter()
            .filter_map(|n| {
                let p = &g.nodes[n.parent?];
                let (px_, py) = position(p);
                let (cx_, cy) = position(n);
                Some((
                    point(px_ + NODE_W, py + NODE_H / 2.),
                    point(cx_, cy + NODE_H / 2.),
                    n.problem_below,
                ))
            })
            .collect();
        let viewport = self.viewport.clone();
        let edges_canvas = canvas(
            move |bounds, _, _| bounds,
            move |bounds, _, window, _| {
                let first = viewport.get().is_none();
                viewport.set(Some(bounds));
                if first {
                    // Fit once the size is known.
                    window.refresh();
                }
                let at = |p: Point<f32>| {
                    point(
                        bounds.origin.x + pan.x + px(p.x * z),
                        bounds.origin.y + pan.y + px(p.y * z),
                    )
                };
                // Healthy edges first so problem edges draw on top.
                for problem in [false, true] {
                    for (from, to, bad) in &edges {
                        if *bad != problem {
                            continue;
                        }
                        let mid = (from.x + to.x) / 2.;
                        let mut path =
                            PathBuilder::stroke(px((if problem { 1.8 } else { 1.2 }) * z.max(0.6)));
                        path.move_to(at(*from));
                        path.cubic_bezier_to(at(*to), at(point(mid, from.y)), at(point(mid, to.y)));
                        if let Ok(path) = path.build() {
                            window.paint_path(path, c(if problem { DANGER } else { EDGE }));
                        }
                    }
                }
            },
        )
        .absolute()
        .size_full();

        let problems = g.problems();
        let nodes: Vec<AnyElement> = g
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| self.render_node(i, n, cx))
            .collect();
        let zoom_btn = |id: &'static str, label: &'static str| {
            btn(id, label).h(px(28.)).px(px(10.)).text_size(px(12.5))
        };
        let toolbar = h_flex()
            .absolute()
            .top(px(10.))
            .right(px(10.))
            .gap(px(6.))
            .items_center()
            .when(problems > 0, |d| {
                d.child(tone_pill(
                    format!("{problems} need attention"),
                    Tone::Danger,
                ))
            })
            .when(!self.expanded.is_empty(), |d| {
                d.child(zoom_btn("graph-collapse", "Collapse").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.expanded.clear();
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
                zoom_btn("graph-zoom-out", "−").on_click(cx.listener(|this, _, _, cx| {
                    let c = this.center();
                    this.set_zoom(this.zoom / 1.25, c);
                    cx.notify();
                })),
            )
            .child(
                zoom_btn("graph-zoom-in", "+").on_click(cx.listener(|this, _, _, cx| {
                    let c = this.center();
                    this.set_zoom(this.zoom * 1.25, c);
                    cx.notify();
                })),
            )
            .child(
                zoom_btn("graph-fit", "Fit").on_click(cx.listener(move |this, _, _, cx| {
                    this.fitted = false;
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
                    this.set_zoom(this.zoom * factor, e.position - origin);
                } else {
                    this.pan += d;
                }
                cx.notify();
            }))
            .on_pinch(cx.listener(|this, e: &PinchEvent, _, cx| {
                let origin = this.viewport.get().map(|b| b.origin).unwrap_or_default();
                this.set_zoom(this.zoom * (1. + e.delta), e.position - origin);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, _| {
                    this.drag = Some((e.position, this.pan));
                    this.dragged = false;
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if let Some((start, pan)) = this.drag {
                    if e.pressed_button != Some(MouseButton::Left) {
                        this.drag = None;
                        return;
                    }
                    let d = e.position - start;
                    if f32::from(d.x).abs() + f32::from(d.y).abs() > 3. {
                        this.dragged = true;
                    }
                    if this.dragged {
                        this.pan = pan + d;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.drag = None;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.drag = None;
                    this.dragged = false;
                }),
            )
            .child(edges_canvas)
            .children(nodes)
            .child(toolbar)
            .child(
                div()
                    .absolute()
                    .bottom(px(8.))
                    .left(px(12.))
                    .text_size(px(11.5))
                    .text_color(c(FAINT))
                    .child("Drag to pan · Ctrl + scroll to zoom · click a node to open it"),
            )
            .into_any_element()
    }
}
