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
    styled_btn(id, label, CONTROL_BG, 0x1C222B, CONTROL_BORDER, TEXT)
}

pub fn primary_btn(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    styled_btn(id, label, ACCENT, 0x5182C2, ACCENT, 0xFFFFFF)
}

fn styled_btn(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    bg: u32,
    hover: u32,
    border: u32,
    fg: u32,
) -> Stateful<Div> {
    h_flex()
        .id(id)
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
        .child(label.into())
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
                    88.,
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
