//! Root view: sidebar + current page (+ command palette overlay).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;

use crate::nav::Page;
use crate::pages::connections::ConnectionsPage;
use crate::pages::detail::DetailPage;
use crate::pages::flux::FluxPage;
use crate::pages::health::HealthPage;
use crate::pages::hub::HubPage;
use crate::pages::resources::ResourcesPage;
use crate::palette::{Palette, PaletteEvent};
use crate::sidebar::Sidebar;
use crate::state::AppState;
use crate::theme::*;
use crate::titlebar;
use crate::{GoBack, GoForward, OpenPalette};

pub struct OrreryApp {
    state: Entity<AppState>,
    sidebar: Entity<Sidebar>,
    page: Option<(Page, AnyView)>,
    focus: FocusHandle,
    palette: Option<(Entity<Palette>, Subscription)>,
    frame_stats: Option<FrameStats>,
    _observe: Subscription,
}

impl OrreryApp {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sidebar = cx.new(|cx| Sidebar::new(state.clone(), cx));
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            state,
            sidebar,
            page: None,
            focus,
            palette: None,
            frame_stats: std::env::var_os("ORRERY_FRAME_STATS").map(|_| FrameStats::default()),
            _observe,
        }
    }

    fn ensure_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        let page = self.state.read(cx).page().clone();
        if let Some((p, view)) = &self.page
            && *p == page
        {
            return view.clone();
        }
        window.set_window_title(&format!("{} · Orrery", page.title()));
        let state = self.state.clone();
        let view: AnyView = match &page {
            Page::Clusters => cx.new(|cx| HubPage::new(state, cx)).into(),
            Page::Health => cx.new(|cx| HealthPage::new(state, cx)).into(),
            Page::Flux => cx.new(|cx| FluxPage::new(state, cx)).into(),
            Page::Connections => cx.new(|cx| ConnectionsPage::new(state, cx)).into(),
            Page::Resources(kind) => {
                let kind = *kind;
                cx.new(|cx| ResourcesPage::new(kind, state, window, cx))
                    .into()
            }
            Page::Detail(key) => {
                let key = key.clone();
                cx.new(|cx| DetailPage::new(key, state, window, cx)).into()
            }
        };
        self.page = Some((page, view.clone()));
        view
    }
}

impl OrreryApp {
    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_some() {
            window.focus(&self.focus, cx);
        } else {
            let state = self.state.clone();
            let palette = cx.new(|cx| Palette::new(state, window, cx));
            let sub = cx.subscribe_in(
                &palette,
                window,
                |this, _, ev: &PaletteEvent, window, cx| match ev {
                    PaletteEvent::Close => {
                        this.palette = None;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    }
                },
            );
            self.palette = Some((palette, sub));
        }
        cx.notify();
    }
}

/// Frame-interval statistics (`ORRERY_FRAME_STATS=1`): keeps the window
/// rendering continuously and logs p50/p95/p99/max every 240 frames.
#[derive(Default)]
struct FrameStats {
    last: Option<std::time::Instant>,
    samples: Vec<f32>,
}

impl FrameStats {
    fn tick(&mut self) {
        let now = std::time::Instant::now();
        if let Some(last) = self.last.replace(now) {
            self.samples.push((now - last).as_secs_f32() * 1000.0);
        }
        if self.samples.len() >= 240 {
            let mut v = std::mem::take(&mut self.samples);
            v.sort_by(f32::total_cmp);
            let p = |q: f32| v[((v.len() as f32 - 1.0) * q) as usize];
            tracing::info!(
                target: "orrery::perf",
                "frame interval ms: p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}",
                p(0.5),
                p(0.95),
                p(0.99),
                v[v.len() - 1]
            );
        }
    }
}

impl Render for OrreryApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(stats) = &mut self.frame_stats {
            stats.tick();
            window.request_animation_frame();
        }
        let page = self.ensure_page(window, cx);
        self.state.update(cx, |s, _| s.note_first_frame());
        v_flex()
            .id("orrery-root")
            .key_context("Orrery")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &GoBack, _, cx| this.state.update(cx, |s, cx| s.back(cx))),
            )
            .on_action(cx.listener(|this, _: &GoForward, _, cx| {
                this.state.update(cx, |s, cx| s.forward(cx))
            }))
            .on_action(
                cx.listener(|this, _: &OpenPalette, window, cx| this.toggle_palette(window, cx)),
            )
            .size_full()
            .bg(c(WINDOW))
            .text_color(c(TEXT))
            .font_family(UI_FONT)
            .text_size(px(13.))
            .relative()
            .child(titlebar::title_bar(&self.state, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(self.sidebar.clone())
                    .child(div().flex_1().min_w_0().h_full().child(page)),
            )
            .children(self.palette.as_ref().map(|(p, _)| p.clone()))
    }
}
