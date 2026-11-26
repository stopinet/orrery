//! Root view: sidebar + current page (+ command palette overlay).

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;

use crate::nav::Page;
use crate::pages::detail::DetailPage;
use crate::pages::health::HealthPage;
use crate::pages::hub::HubPage;
use crate::pages::resources::ResourcesPage;
use crate::sidebar::Sidebar;
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::empty_state;
use crate::{GoBack, GoForward, OpenPalette};

pub struct OrreryApp {
    state: Entity<AppState>,
    sidebar: Entity<Sidebar>,
    page: Option<(Page, AnyView)>,
    focus: FocusHandle,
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
            _observe,
        }
    }

    fn ensure_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        let page = self.state.read(cx).page().clone();
        if let Some((p, view)) = &self.page {
            if *p == page {
                return view.clone();
            }
        }
        let state = self.state.clone();
        let view: AnyView = match &page {
            Page::Clusters => cx.new(|cx| HubPage::new(state, cx)).into(),
            Page::Health => cx.new(|cx| HealthPage::new(state, cx)).into(),
            Page::Resources(kind) => {
                let kind = *kind;
                cx.new(|cx| ResourcesPage::new(kind, state, window, cx))
                    .into()
            }
            Page::Detail(key) => {
                let key = key.clone();
                cx.new(|cx| DetailPage::new(key, state, window, cx)).into()
            }
            _ => cx
                .new(|_| Placeholder {
                    title: page.title(),
                })
                .into(),
        };
        self.page = Some((page, view.clone()));
        view
    }
}

struct Placeholder {
    title: String,
}

impl Render for Placeholder {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .px(px(36.))
            .py(px(28.))
            .gap(px(16.))
            .child(
                div()
                    .text_size(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .child(empty_state(
                "Nothing here yet",
                "This page is not implemented yet.",
            ))
    }
}

impl Render for OrreryApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.ensure_page(window, cx);
        h_flex()
            .id("orrery-root")
            .key_context("Orrery")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &GoBack, _, cx| this.state.update(cx, |s, cx| s.back(cx))),
            )
            .on_action(cx.listener(|this, _: &GoForward, _, cx| {
                this.state.update(cx, |s, cx| s.forward(cx))
            }))
            .on_action(cx.listener(|_, _: &OpenPalette, _, _| {}))
            .size_full()
            .items_stretch()
            .bg(c(WINDOW))
            .text_color(c(TEXT))
            .font_family(UI_FONT)
            .text_size(px(13.))
            .child(self.sidebar.clone())
            .child(div().flex_1().min_w_0().h_full().child(page))
    }
}
