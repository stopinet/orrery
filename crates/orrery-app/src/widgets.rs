//! Small presentational building blocks matching the design's CSS classes
//! (`.btn`, `.pill`, `.mono`, cluster chips, usage bars).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;
use orrery_core::ClusterId;
use orrery_core::gauge::{Gauge, GaugeLevel};
use orrery_core::view::{GaugeKind, Tone};

use crate::theme::*;

pub fn mono() -> Div {
    div().font_family(MONO_FONT)
}

/// The cluster colour square (`border-radius: 2–3px`).
pub fn cluster_dot(cluster: &ClusterId, size: f32) -> Div {
    div()
        .flex_none()
        .size(px(size))
        .rounded(px(if size >= 10. { 3. } else { 2. }))
        .bg(c(cluster.color()))
}

/// Cluster colour chip + monospace name.
pub fn cluster_chip(cluster: &ClusterId) -> Div {
    h_flex()
        .gap(px(8.))
        .min_w_0()
        .child(cluster_dot(cluster, 8.))
        .child(
            mono()
                .text_size(px(12.))
                .text_color(c(TEXT_SOFT))
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(cluster.to_string()),
        )
}

/// `.pill`: 22px rounded label.
pub fn pill(text: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> Div {
    h_flex()
        .flex_none()
        .gap(px(6.))
        .h(px(22.))
        .px(px(8.))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .child(text.into())
}

pub fn tone_pill(text: impl Into<SharedString>, tone: Tone) -> Div {
    pill(text, tone_fg(tone), tone_bg(tone))
}

/// Pill with a leading status dot (cluster state).
pub fn dot_pill(text: impl Into<SharedString>, fg: Hsla, bg: Hsla) -> Div {
    pill("", fg, bg)
        .child(div().size(px(6.)).rounded_full().bg(fg))
        .child(text.into())
}

/// `.btn`: bordered dark button. Give it an id and click handler at the call site.
pub fn btn(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    styled_btn(
        id,
        label,
        CONTROL_BG,
        CONTROL_HOVER_BG,
        CONTROL_BORDER,
        TEXT,
    )
}

pub fn primary_btn(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    styled_btn(id, label, ACCENT, ACCENT_HOVER, ACCENT, 0xFFFFFF)
}

/// A red button for a change that takes something away.
pub fn danger_btn(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    styled_btn(id, label, 0x8E3B36, 0xA4463F, 0x8E3B36, 0xFFFFFF)
}

/// `.btn` that does nothing: dimmed, no pointer.
pub fn disabled_btn(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    styled_btn(id, label, CONTROL_BG, CONTROL_BG, BORDER_SOFT, DISABLED).cursor_default()
}

fn styled_btn(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    bg: u32,
    hover: u32,
    border: u32,
    fg: u32,
) -> Stateful<Div> {
    let label = label.into();
    h_flex()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .flex_none()
        .gap(px(8.))
        .h(px(32.))
        .px(px(12.))
        .rounded(px(8.))
        .border_1()
        .border_color(c(border))
        .bg(c(bg))
        .text_color(c(fg))
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(c(hover)))
        .child(label)
}

/// Small grey caption (`.k` in the design).
pub fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(11.5))
        .text_color(c(LABEL))
        .child(text.into())
}

/// Keyboard hint.
pub fn kbd(text: impl Into<SharedString>) -> Div {
    h_flex()
        .justify_center()
        .min_w(px(20.))
        .h(px(20.))
        .px(px(5.))
        .rounded(px(5.))
        .border_1()
        .border_color(c(CONTROL_BORDER))
        .bg(c(CONTROL_BG))
        .font_family(MONO_FONT)
        .text_size(px(11.))
        .text_color(c(MUTED))
        .child(text.into())
}

pub fn gauge_color(level: GaugeLevel) -> Hsla {
    c(match level {
        GaugeLevel::Normal => INFO,
        GaugeLevel::Warning => WARNING,
        GaugeLevel::Danger => DANGER,
    })
}

pub fn gauge_text_color(level: GaugeLevel) -> Hsla {
    c(match level {
        GaugeLevel::Normal => TEXT,
        GaugeLevel::Warning => WARNING,
        GaugeLevel::Danger => DANGER_TEXT,
    })
}

/// A 6px usage track with optional request (light) and limit (red) ticks.
pub fn usage_bar(
    width: f32,
    fill: f32,
    color: Hsla,
    request: Option<f32>,
    limit: Option<f32>,
) -> Div {
    let tick = |pos: f32, col: u32| {
        div()
            .absolute()
            .top(px(-3.))
            .left(px((pos * width - 1.).clamp(0., width - 2.)))
            .w(px(2.))
            .h(px(12.))
            .rounded(px(1.))
            .bg(c(col))
    };
    let mut bar = div()
        .relative()
        .flex_none()
        .w(px(width))
        .h(px(6.))
        .rounded(px(3.))
        .bg(c(TRACK))
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px((fill * width).max(if fill > 0. { 2. } else { 0. })))
                .rounded(px(3.))
                .bg(color),
        );
    if let Some(r) = request {
        bar = bar.child(tick(r, REQUEST_TICK));
    }
    if let Some(l) = limit {
        bar = bar.child(tick(l, LIMIT_TICK));
    }
    bar
}

/// Table cell content for CPU/memory: bar + value, tooltip with exact numbers.
pub fn gauge_cell(id: impl Into<ElementId>, gauge: Option<Gauge>, kind: GaugeKind) -> AnyElement {
    match gauge {
        None => div().text_color(c(FAINT)).child("–").into_any_element(),
        Some(g) => {
            let tip = format!(
                "{} {} used · request {} · limit {}",
                kind.label(),
                kind.format(g.usage),
                g.request
                    .map(|r| kind.format(r))
                    .unwrap_or_else(|| "none".into()),
                g.limit
                    .map(|l| kind.format(l))
                    .unwrap_or_else(|| "none".into()),
            );
            h_flex()
                .id(id)
                .gap(px(10.))
                .child(usage_bar(
                    64.,
                    g.fill,
                    gauge_color(g.level),
                    g.request_pos,
                    g.limit_pos,
                ))
                .child(
                    mono()
                        .min_w(px(46.))
                        .text_size(px(12.))
                        .text_color(gauge_text_color(g.level))
                        .whitespace_nowrap()
                        .child(kind.format(g.usage)),
                )
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .into_any_element()
        }
    }
}

/// Stacked horizontal bar of segments (value, colour); zero segments are skipped.
pub fn stacked_bar(height: f32, segments: &[(usize, u32)]) -> Div {
    let total: usize = segments.iter().map(|s| s.0).sum();
    let mut bar = h_flex()
        .w_full()
        .h(px(height))
        .rounded(px(height / 2.))
        .overflow_hidden()
        .bg(c(TRACK));
    if total == 0 {
        return bar;
    }
    for (v, col) in segments {
        if *v > 0 {
            bar = bar.child(
                div()
                    .h_full()
                    .w(relative(*v as f32 / total as f32))
                    .bg(c(*col)),
            );
        }
    }
    bar
}

/// Section card (`.card`).
pub fn card() -> Div {
    v_flex()
        .border_1()
        .border_color(c(BORDER))
        .bg(c(PANEL))
        .rounded(px(10.))
        .p(px(16.))
        .gap(px(12.))
}

/// A muted empty-state block.
pub fn empty_state(title: impl Into<SharedString>, body: impl Into<SharedString>) -> Div {
    v_flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .py(px(48.))
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(TEXT))
                .child(title.into()),
        )
        .child(
            div()
                .text_size(px(13.))
                .text_color(c(MUTED))
                .child(body.into()),
        )
}

/// A usage sparkline: the readings as a line over a faint fill, with the
/// request and limit as thin horizontal lines and a faint vertical line every
/// five minutes. Fills its parent's width.
pub fn sparkline(line: orrery_core::history::Line, height: f32, color: Hsla) -> impl IntoElement {
    canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let w = bounds.size.width;
            let h = bounds.size.height;
            let at =
                |(x, y): (f32, f32)| point(bounds.origin.x + w * x, bounds.origin.y + h * (1. - y));
            let level = |window: &mut Window, y: f32, col: u32| {
                let mut p = PathBuilder::stroke(px(1.));
                p.move_to(at((0., y)));
                p.line_to(at((1., y)));
                if let Ok(p) = p.build() {
                    window.paint_path(p, c(col).opacity(0.7));
                }
            };
            // The baseline, and a faint line every five minutes.
            level(window, 0., TRACK);
            let minutes = orrery_core::history::WINDOW_SECS as f32 / 60.;
            let mut m = 5.;
            while m < minutes {
                let x = 1. - m / minutes;
                let mut p = PathBuilder::stroke(px(1.));
                p.move_to(at((x, 0.)));
                p.line_to(at((x, 1.)));
                if let Ok(p) = p.build() {
                    window.paint_path(p, c(TRACK).opacity(0.6));
                }
                m += 5.;
            }
            for run in &line.runs {
                let (Some(&first), Some(&last)) = (run.first(), run.last()) else {
                    continue;
                };
                if run.len() == 1 {
                    // A lone reading: a short tick, so it is visible.
                    let mut p = PathBuilder::stroke(px(2.));
                    p.move_to(at(first) - point(px(1.5), px(0.)));
                    p.line_to(at(first) + point(px(1.5), px(0.)));
                    if let Ok(p) = p.build() {
                        window.paint_path(p, color);
                    }
                    continue;
                }
                let mut fill = PathBuilder::fill();
                fill.move_to(at((first.0, 0.)));
                for &pt in run {
                    fill.line_to(at(pt));
                }
                fill.line_to(at((last.0, 0.)));
                fill.close();
                if let Ok(p) = fill.build() {
                    window.paint_path(p, color.opacity(0.18));
                }
                let mut stroke = PathBuilder::stroke(px(1.5));
                stroke.move_to(at(first));
                for &pt in &run[1..] {
                    stroke.line_to(at(pt));
                }
                if let Ok(p) = stroke.build() {
                    window.paint_path(p, color);
                }
            }
            if let Some(r) = line.request {
                level(window, r, REQUEST_TICK);
            }
            if let Some(l) = line.limit {
                level(window, l, LIMIT_TICK);
            }
        },
    )
    .w_full()
    .h(px(height))
}

/// Measures the width of the element it is put in (absolutely, over it),
/// into `width`; view `view` draws again when it changed, so it can lay
/// itself out for the room it has (a pane after a split, say). Measured while
/// drawing, so the view is notified for the next frame (a refresh asked for
/// during a frame is dropped).
pub fn width_probe(width: std::rc::Rc<std::cell::Cell<f32>>, view: EntityId) -> impl IntoElement {
    canvas(
        move |bounds, _, cx| {
            let w = f32::from(bounds.size.width);
            if (w - width.get()).abs() >= 1. {
                width.set(w);
                cx.notify(view);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}
