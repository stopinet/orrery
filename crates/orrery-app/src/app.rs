//! Root view: sidebar + the page, or two side by side (+ command palette
//! overlay).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::collections::HashMap;

use crate::nav::Page;
use crate::pages::apply::ApplyPage;
use crate::pages::connections::ConnectionsPage;
use crate::pages::detail::DetailPage;
use crate::pages::flux::FluxPage;
use crate::pages::health::HealthPage;
use crate::pages::hub::HubPage;
use crate::pages::resources::ResourcesPage;
use crate::pages::settings::SettingsPage;
use crate::palette::{Palette, PaletteEvent};
use crate::sidebar::SIDEBAR_WIDTH;
use crate::sidebar::Sidebar;
use crate::state::AppState;
use crate::theme::*;
use crate::titlebar;
use crate::{FocusOtherPane, GoBack, GoForward, OpenPalette, SplitPane};

/// The divider between two panes.
const DIVIDER: f32 = 7.;

pub struct OrreryApp {
    state: Entity<AppState>,
    sidebar: Entity<Sidebar>,
    /// Each open pane's page and its view, by pane id.
    pages: HashMap<u64, (Page, AnyView)>,
    /// The window title last set.
    title: Option<String>,
    /// The divider is being dragged.
    resizing: bool,
    /// The first pane's share of the width (kept here: dragging only lays
    /// out again, the pages need not hear of it).
    ratio: f32,
    _bounds_save: Option<Task<()>>,
    _observe_bounds: Subscription,
    _observe_appearance: Subscription,
    _observe_panes: Subscription,
    focus: FocusHandle,
    palette: Option<(Entity<Palette>, Subscription)>,
    frame_stats: Option<FrameStats>,
    _observe: Subscription,
}

impl OrreryApp {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Resolve system appearance once the window exists.
        crate::theme::apply(crate::settings::theme_mode(cx), window.appearance(), cx);
        let sidebar = cx.new(|cx| Sidebar::new(state.clone(), cx));
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        let panes = state.read(cx).pane_tick.clone();
        let _observe_panes = cx.observe(&panes, |_, _, cx| cx.notify());
        let _observe_bounds = cx.observe_window_bounds(window, |this, window, cx| {
            let saved = crate::layout::SavedWindow::from_window_bounds(window.window_bounds());
            this._bounds_save = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(300))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.state
                        .update(cx, |s, cx| s.set_window_bounds(saved, cx));
                });
            }));
        });
        let _observe_appearance = cx.observe_window_appearance(window, |_, window, cx| {
            let mode = crate::settings::theme_mode(cx);
            if mode == crate::settings::ThemeMode::System {
                crate::theme::apply(mode, window.appearance(), cx);
                cx.refresh_windows();
            }
        });
        let ratio = state.read(cx).split_ratio;
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            state,
            sidebar,
            pages: HashMap::new(),
            title: None,
            resizing: false,
            ratio,
            _bounds_save: None,
            _observe_bounds,
            _observe_appearance,
            _observe_panes,
            focus,
            palette: None,
            frame_stats: std::env::var_os("ORRERY_FRAME_STATS").map(|_| FrameStats::default()),
            _observe,
        }
    }

    /// Pane `i`'s view, made anew when its page changed.
    fn ensure_page(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        let (id, page) = {
            let panes = &self.state.read(cx).panes;
            (
                panes.id(i).unwrap_or_default(),
                panes.page(i).cloned().unwrap_or(Page::Clusters),
            )
        };
        if let Some((p, view)) = self.pages.get(&id)
            && *p == page
        {
            return view.clone();
        }
        let state = self.state.clone();
        let view: AnyView = match &page {
            Page::Clusters => cx.new(|cx| HubPage::new(state, cx)).into(),
            Page::Health => cx.new(|cx| HealthPage::new(id, state, cx)).into(),
            Page::Flux => cx.new(|cx| FluxPage::new(id, state, cx)).into(),
            Page::Connections => cx.new(|cx| ConnectionsPage::new(state, cx)).into(),
            Page::Apply => cx.new(|cx| ApplyPage::new(id, state, window, cx)).into(),
            Page::Settings => cx.new(|cx| SettingsPage::new(state, cx)).into(),
            Page::Resources(kind) => {
                let kind = *kind;
                cx.new(|cx| ResourcesPage::new(kind, id, state, window, cx))
                    .into()
            }
            Page::Detail(key) => {
                let key = key.clone();
                cx.new(|cx| DetailPage::new(key, id, state, window, cx))
                    .into()
            }
        };
        self.pages.insert(id, (page, view.clone()));
        view
    }

    /// The views, one per pane; views of closed panes are dropped (a shell
    /// in one ends).
    fn ensure_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyView> {
        let ids: Vec<u64> = {
            let panes = &self.state.read(cx).panes;
            (0..panes.len()).filter_map(|i| panes.id(i)).collect()
        };
        self.pages.retain(|id, _| ids.contains(id));
        // A new split starts even.
        if ids.len() < 2 {
            self.ratio = 0.5;
        }
        let views = (0..ids.len())
            .map(|i| self.ensure_page(i, window, cx))
            .collect();
        let title = format!("{} · Orrery", self.state.read(cx).page().title());
        if self.title.as_deref() != Some(title.as_str()) {
            window.set_window_title(&title);
            self.title = Some(title);
        }
        views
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

impl OrreryApp {
    /// While the divider is dragged: the first pane's share follows the
    /// pointer until the button is let go. Listened to on the window, so
    /// what is under the pointer (a bar that takes presses, a popover) does
    /// not stop it.
    fn drag_listener(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let up = this.clone();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let this = this.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let left = px(SIDEBAR_WIDTH);
                    let width = window.viewport_size().width - left;
                    let _ = this.update(cx, |this, cx| {
                        if e.pressed_button != Some(MouseButton::Left) {
                            this.resizing = false;
                            let ratio = this.ratio;
                            this.state.update(cx, |s, cx| s.set_split_ratio(ratio, cx));
                        } else if width > px(0.) {
                            // The divider's middle under the pointer.
                            let share = (e.position.x - px(DIVIDER / 2.) - left) / width;
                            this.ratio = crate::nav::pane_share(share, this.ratio);
                        }
                        cx.notify();
                    });
                });
                let up = up.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                        let _ = up.update(cx, |this, cx| {
                            this.resizing = false;
                            let ratio = this.ratio;
                            this.state.update(cx, |s, cx| s.set_split_ratio(ratio, cx));
                            cx.notify();
                        });
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    /// The page, or the panes side by side with headers and a divider.
    fn render_panes(&mut self, views: Vec<AnyView>, cx: &mut Context<Self>) -> AnyElement {
        let active = self.state.read(cx).panes.active();
        let ratio = self.ratio;
        let mut views = views.into_iter();
        if views.len() == 1 {
            let view = views.next().unwrap();
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(view)
                .into_any_element();
        }
        let mut row = h_flex().flex_1().min_w_0().h_full().items_stretch();
        for (i, view) in views.enumerate() {
            if i > 0 {
                row = row.child(
                    div()
                        .id("pane-divider")
                        .role(Role::Splitter)
                        .aria_label("Resize split panes")
                        .aria_orientation(accesskit::Orientation::Vertical)
                        .w(px(DIVIDER))
                        .h_full()
                        .flex_none()
                        .cursor(CursorStyle::ResizeLeftRight)
                        .flex()
                        .justify_center()
                        .child(div().w(px(1.)).h_full().bg(c(if self.resizing {
                            ACCENT
                        } else {
                            BORDER
                        })))
                        .hover(|d| d.bg(c(CONTROL_BG)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.resizing = true;
                                cx.notify();
                            }),
                        ),
                );
            }
            let pane = self.render_pane(i, i == active, view, cx);
            row = row.child(if i == 0 {
                pane.w(relative(ratio)).flex_none()
            } else {
                pane.flex_1()
            });
        }
        row.into_any_element()
    }

    /// One of two panes: a header naming its page, with close.
    fn render_pane(
        &self,
        i: usize,
        active: bool,
        view: AnyView,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (pane_id, title) = {
            let panes = &self.state.read(cx).panes;
            (
                panes.id(i).unwrap_or(i as u64),
                panes.page(i).map(|p| p.title()).unwrap_or_default(),
            )
        };
        let close_label: SharedString = if title.is_empty() {
            "Close this pane".into()
        } else {
            format!("Close {title} pane").into()
        };
        let header = h_flex()
            .h(px(26.))
            .flex_none()
            .px(px(12.))
            .gap(px(8.))
            .border_b_1()
            .border_color(c(if active { ACCENT } else { BORDER_SOFT }))
            .text_size(px(12.))
            .text_color(c(if active { TEXT } else { MUTED }))
            .child(
                div()
                    .size(px(6.))
                    .flex_none()
                    .rounded_full()
                    .bg(c(if active { ACCENT } else { BORDER })),
            )
            .child(div().flex_1().min_w_0().truncate().child(title))
            .child(
                div()
                    .id(("pane-close", i))
                    .role(Role::Button)
                    .aria_label(close_label)
                    .w(px(20.))
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_color(c(MUTED))
                    .hover(|d| d.bg(c(CONTROL_BG)).text_color(c(TEXT)))
                    .child("✕")
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new("Close this pane")
                            .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.state.update(cx, |s, cx| s.close_pane(i, cx));
                        window.focus(&this.focus, cx);
                    })),
            );
        v_flex()
            .id(("pane", pane_id))
            .min_w_0()
            .h_full()
            // What does not fit stays in the pane.
            .overflow_hidden()
            // A press anywhere in a pane makes it the active one first, so
            // what the press does (a link, the sidebar after) acts on it.
            .capture_any_mouse_down(cx.listener(move |this, _, _, cx| {
                this.state.update(cx, |s, cx| s.activate_pane(i, cx));
            }))
            .child(header)
            .child(div().flex_1().min_h_0().child(view))
    }
}

impl Render for OrreryApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(stats) = &mut self.frame_stats {
            stats.tick();
            window.request_animation_frame();
        }
        let views = self.ensure_pages(window, cx);
        self.state.update(cx, |s, _| s.note_first_frame());
        let content = self.render_panes(views, cx);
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
            // Focus moves only when something changed: a key that does
            // nothing leaves it where it was (in a filter box, say).
            .on_action(cx.listener(|this, _: &SplitPane, window, cx| {
                if this.state.update(cx, |s, cx| s.split(cx)) {
                    window.focus(&this.focus, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusOtherPane, window, cx| {
                let moved = this.state.update(cx, |s, cx| {
                    let other = s.panes.other();
                    if let Some(other) = other {
                        s.activate_pane(other, cx);
                    }
                    other.is_some()
                });
                // Out of the pane left: its focused field keeps the keys
                // otherwise.
                if moved {
                    window.focus(&this.focus, cx);
                }
            }))
            .when(self.resizing, |d| {
                d.cursor(CursorStyle::ResizeLeftRight)
                    .child(self.drag_listener(cx))
            })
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
                    .child(content),
            )
            .children(self.palette.as_ref().map(|(p, _)| p.clone()))
    }
}
