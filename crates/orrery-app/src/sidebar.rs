//! The sidebar (matches `Sidebar.dc.html`).

use std::collections::HashMap;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::{ClusterId, Kind, SessionState};

use crate::assets::ORBIT_ICON;
use crate::nav::{Page, SidebarItem};
use crate::state::AppState;
use crate::theme::*;
use crate::widgets::mono;
use crate::{GoBack, GoForward, OpenPalette};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GroupId {
    Overview,
    Cluster,
    GitOps,
    Workloads,
    Helm,
    Networking,
    Configuration,
    Storage,
    AccessControl,
    CustomResources,
    Administration,
}

struct Group {
    id: GroupId,
    title: &'static str,
    icon: IconName,
    items: Vec<SidebarItem>,
    default_open: bool,
}

fn kinds(list: &[Kind]) -> Vec<SidebarItem> {
    list.iter().map(|k| SidebarItem::Kind(*k)).collect()
}

/// Sidebar groups in the design's order. GitOps and Custom Resources only appear
/// when a selected cluster serves such kinds.
fn groups(flux: &[Kind], custom: &[(u32, Vec<Kind>)]) -> Vec<Group> {
    let group = |id, title, icon, items, default_open| Group {
        id,
        title,
        icon,
        items,
        default_open,
    };
    let mut g = vec![
        group(
            GroupId::Overview,
            "Overview",
            IconName::LayoutGrid,
            vec![SidebarItem::Health, SidebarItem::Clusters],
            true,
        ),
        group(
            GroupId::Cluster,
            "Cluster",
            IconName::Hexagon,
            kinds(&[Kind::Node, Kind::Namespace, Kind::Event, Kind::Lease]),
            true,
        ),
    ];
    if !flux.is_empty() {
        g.push(group(
            GroupId::GitOps,
            "GitOps",
            IconName::Diamond,
            std::iter::once(SidebarItem::Flux)
                .chain(kinds(flux))
                .collect(),
            false,
        ));
    }
    g.extend([
        group(
            GroupId::Workloads,
            "Workloads",
            IconName::Box,
            kinds(&Kind::WORKLOADS),
            true,
        ),
        group(
            GroupId::Helm,
            "Helm",
            IconName::Ship,
            kinds(&[Kind::HelmChartRelease]),
            false,
        ),
        group(
            GroupId::Networking,
            "Networking",
            IconName::MapPin,
            kinds(&[
                Kind::Service,
                Kind::Ingress,
                Kind::EndpointSlice,
                Kind::NetworkPolicy,
            ]),
            false,
        ),
        group(
            GroupId::Configuration,
            "Configuration",
            IconName::SlidersHorizontal,
            kinds(&[
                Kind::ConfigMap,
                Kind::Secret,
                Kind::HorizontalPodAutoscaler,
                Kind::PodDisruptionBudget,
            ]),
            false,
        ),
        group(
            GroupId::Storage,
            "Storage",
            IconName::HardDrive,
            kinds(&[
                Kind::PersistentVolumeClaim,
                Kind::PersistentVolume,
                Kind::StorageClass,
            ]),
            false,
        ),
        group(
            GroupId::AccessControl,
            "Access Control",
            IconName::ShieldCheck,
            kinds(&[Kind::ServiceAccount, Kind::Role, Kind::RoleBinding]),
            false,
        ),
    ]);
    if !custom.is_empty() {
        g.push(group(
            GroupId::CustomResources,
            "Custom Resources",
            IconName::Puzzle,
            custom
                .iter()
                .map(|(gid, _)| SidebarItem::CustomGroup(*gid))
                .collect(),
            false,
        ));
    }
    g.push(group(
        GroupId::Administration,
        "Administration",
        IconName::Settings,
        kinds(&[
            Kind::CustomResourceDefinition,
            Kind::ValidatingWebhook,
            Kind::PriorityClass,
        ]),
        false,
    ));
    g
}

fn item_label(item: SidebarItem) -> &'static str {
    match item {
        SidebarItem::Health => "Health",
        SidebarItem::Flux => "Flux overview",
        SidebarItem::Clusters => "Clusters",
        SidebarItem::Connections => "Connections",
        SidebarItem::Kind(k) => k.title(),
        SidebarItem::CustomGroup(g) => orrery_core::custom::group_name(g),
    }
}

fn item_page(item: SidebarItem, custom: &[(u32, Vec<Kind>)]) -> Option<Page> {
    Some(match item {
        SidebarItem::Health => Page::Health,
        SidebarItem::Flux => Page::Flux,
        SidebarItem::Clusters => Page::Clusters,
        SidebarItem::Connections => Page::Connections,
        SidebarItem::Kind(k) => Page::Resources(k),
        SidebarItem::CustomGroup(g) => {
            let (_, kinds) = custom.iter().find(|(id, _)| *id == g)?;
            Page::Resources(*kinds.first()?)
        }
    })
}

pub fn state_color(state: SessionState) -> (u32, u32) {
    match state {
        SessionState::Live => (OK, OK_BG),
        SessionState::Degraded => (WARNING, WARNING_BG),
        SessionState::AuthExpired => (DANGER_TEXT, DANGER_BG),
        SessionState::Offline => (NEUTRAL, NEUTRAL_BG),
        SessionState::Connecting => (INFO, PROVIDER_BG),
    }
}

pub struct Sidebar {
    state: Entity<AppState>,
    /// User-toggled open state per group (overrides the default).
    open: HashMap<GroupId, bool>,
    switcher_open: bool,
    _observe: Subscription,
}

impl Sidebar {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self {
            state,
            open: HashMap::new(),
            switcher_open: false,
            _observe,
        }
    }

    fn render_header(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let can_back = state.history.can_back();
        let can_forward = state.history.can_forward();
        let scope = state.scope();
        let nav_btn = |id: &'static str, icon: IconName, enabled: bool| {
            div()
                .id(id)
                .w(px(24.))
                .h(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .text_color(c(if enabled { TEXT_SOFT } else { DISABLED }))
                .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(c(0x161B22))))
                .child(Icon::new(icon).with_size(px(14.)))
        };

        v_flex()
            .px(px(8.))
            .pt(px(12.))
            .pb(px(10.))
            .gap(px(8.))
            .child(
                h_flex()
                    .gap(px(4.))
                    .px(px(2.))
                    .child(logo(22.))
                    .child(
                        div()
                            .flex_1()
                            .ml(px(6.))
                            .font_weight(FontWeight::BOLD)
                            .text_size(px(14.))
                            .child("Orrery"),
                    )
                    .child(
                        nav_btn("nav-back", IconName::ArrowLeft, can_back)
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(GoBack), cx)),
                    )
                    .child(
                        nav_btn("nav-forward", IconName::ArrowRight, can_forward).on_click(
                            |_, window, cx| window.dispatch_action(Box::new(GoForward), cx),
                        ),
                    ),
            )
            .child(self.render_switcher(scope, window, cx))
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .id("sidebar-search")
                            .flex_1()
                            .gap(px(8.))
                            .h(px(28.))
                            .px(px(8.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(c(CONTROL_BORDER))
                            .text_color(c(TEXT_SOFT))
                            .text_size(px(12.5))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(0x12171E)))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(OpenPalette), cx)
                            })
                            .child(Icon::new(IconName::Search).with_size(px(13.)))
                            .child(div().flex_1().child("Search"))
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.))
                                    .text_color(c(LABEL))
                                    .bg(c(0x1A2028))
                                    .px(px(4.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .child(if cfg!(target_os = "macos") {
                                        "⌘K"
                                    } else {
                                        "Ctrl K"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("sidebar-add")
                            .size(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(7.))
                            .border_1()
                            .border_color(c(CONTROL_BORDER))
                            .text_color(c(TEXT_SOFT))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(0x12171E)))
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(
                                    "Add a cluster: add a context to your kubeconfig (KUBECONFIG)",
                                )
                                .build(window, cx)
                            })
                            .child(Icon::new(IconName::Plus).with_size(px(14.))),
                    ),
            )
    }

    fn render_switcher(
        &mut self,
        scope: Vec<ClusterId>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label: SharedString = match scope.len() {
            0 => "No cluster".into(),
            1 => scope[0].to_string().into(),
            n => format!("{n} clusters").into(),
        };
        let mut dots = h_flex().flex_none();
        for (i, id) in scope.iter().take(4).enumerate() {
            dots = dots.child(
                div()
                    .size(px(16.))
                    .rounded_full()
                    .bg(c(id.color()))
                    .border_2()
                    .border_color(c(PANEL))
                    .when(i > 0, |d| d.ml(px(-8.))),
            );
        }
        if scope.is_empty() {
            dots = dots.child(
                div()
                    .size(px(16.))
                    .rounded_full()
                    .border_1()
                    .border_color(c(CONTROL_BORDER)),
            );
        }

        let trigger = Button::new("cluster-switcher")
            .ghost()
            .w_full()
            .h(px(38.))
            .px(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(c(CONTROL_BORDER))
            .bg(c(PANEL))
            .child(
                h_flex()
                    .w_full()
                    .gap(px(10.))
                    .child(dots)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(TEXT))
                            .child(label),
                    )
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .with_size(px(14.))
                            .text_color(c(MUTED)),
                    ),
            );

        let state = self.state.clone();
        Popover::new("cluster-switcher-popover")
            .trigger(trigger)
            .trigger_style(StyleRefinement::default().w_full())
            .open(self.switcher_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.switcher_open = *open;
                cx.notify();
            }))
            .p(px(6.))
            .w(px(280.))
            .bg(c(PANEL))
            .border_color(c(CONTROL_BORDER))
            .content(move |_, _, cx| render_switcher_list(&state, cx))
    }

    fn render_groups(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let active = state.page().sidebar_item();
        // Only Flux kinds a selected cluster actually serves.
        let flux: Vec<Kind> = if state.flux_available() {
            Kind::FLUX
                .into_iter()
                .filter(|k| state.kind_served(*k))
                .collect()
        } else {
            Vec::new()
        };
        let flux_failing = state_flux_failing(state);
        let custom = state.custom_groups();
        let mut nav = v_flex()
            .id("sidebar-nav")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(8.))
            .pt(px(2.))
            .pb(px(12.))
            .gap(px(6.));

        for group in groups(&flux, &custom) {
            let has_active = group.items.contains(&active);
            let is_open = self
                .open
                .get(&group.id)
                .copied()
                .unwrap_or(group.default_open || has_active);
            let alert =
                group.id == GroupId::GitOps && !is_open && flux_failing.values().any(|n| *n > 0);
            let gid = group.id;
            let header = h_flex()
                .id(SharedString::from(format!("group-{}", group.title)))
                .gap(px(8.))
                .h(px(24.))
                .px(px(6.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c(if has_active { TEXT } else { MUTED }))
                .hover(|s| s.bg(c(0x12171E)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open.insert(gid, !is_open);
                    cx.notify();
                }))
                .child(Icon::new(group.icon).with_size(px(14.)))
                .child(div().flex_1().child(group.title))
                .when(alert, |d| {
                    d.child(div().size(px(6.)).rounded_full().bg(c(DANGER)))
                });

            let mut col = v_flex().child(header);
            if is_open {
                let mut items = v_flex()
                    .mt(px(2.))
                    .mb(px(4.))
                    .ml(px(13.))
                    .border_l_1()
                    .border_color(c(CONTROL_BORDER))
                    .gap(px(1.));
                for item in group.items {
                    let on = item == active;
                    let Some(page) = item_page(item, &custom) else {
                        continue;
                    };
                    let failing = match item {
                        SidebarItem::Kind(k) => flux_failing.get(&k).copied().unwrap_or(0),
                        _ => 0,
                    };
                    items = items.child(
                        h_flex()
                            .id(SharedString::from(format!("item-{}", item_label(item))))
                            .gap(px(8.))
                            .h(px(24.))
                            .ml(px(-1.))
                            .pl(px(11.))
                            .pr(px(8.))
                            .border_l_2()
                            .border_color(if on { c(ACCENT) } else { transparent_black() })
                            .rounded_r(px(6.))
                            .text_size(px(12.5))
                            .cursor_pointer()
                            .bg(if on {
                                c(ACTIVE_ITEM_BG)
                            } else {
                                transparent_black()
                            })
                            .text_color(if on { gpui_kit::white() } else { c(TEXT_SOFT) })
                            .when(!on, |d| d.hover(|s| s.bg(c(0x12171E))))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let page = page.clone();
                                this.state.update(cx, |s, cx| s.navigate(page, cx));
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .when(matches!(item, SidebarItem::CustomGroup(_)), |d| {
                                        d.font_family(MONO_FONT).text_size(px(12.))
                                    })
                                    .child(item_label(item)),
                            )
                            .when(failing > 0, |d| {
                                d.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(c(DANGER_TEXT))
                                        .child(format!("{failing} failing")),
                                )
                            }),
                    );
                }
                col = col.child(items);
            }
            nav = nav.child(col);
        }
        nav
    }

    fn render_footer(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.state.read(cx).page().sidebar_item() == SidebarItem::Connections;
        v_flex()
            .p(px(8.))
            .border_t_1()
            .border_color(c(ROW_BORDER))
            .gap(px(1.))
            .child(
                h_flex()
                    .id("item-connections")
                    .gap(px(8.))
                    .h(px(26.))
                    .px(px(6.))
                    .rounded(px(6.))
                    .text_size(px(12.5))
                    .cursor_pointer()
                    .bg(if on {
                        c(ACTIVE_ITEM_BG)
                    } else {
                        transparent_black()
                    })
                    .text_color(if on { gpui_kit::white() } else { c(MUTED) })
                    .when(!on, |d| d.hover(|s| s.bg(c(0x12171E))))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.navigate(Page::Connections, cx));
                    }))
                    .child(Icon::new(IconName::Share2).with_size(px(14.)))
                    .child(div().flex_1().child("Connections")),
            )
    }
}

fn state_flux_failing(state: &AppState) -> HashMap<Kind, usize> {
    state.flux_failing.clone()
}

fn render_switcher_list(state: &Entity<AppState>, cx: &mut App) -> AnyElement {
    let s = state.read(cx);
    let mut list = v_flex().gap(px(2.)).child(
        h_flex()
            .px(px(8.))
            .py(px(4.))
            .text_size(px(11.5))
            .text_color(c(LABEL))
            .child(div().flex_1().child("Clusters in scope"))
            .child({
                let state = state.clone();
                div()
                    .id("select-all")
                    .text_color(c(LINK))
                    .cursor_pointer()
                    .child("Select all")
                    .on_click(move |_, _, cx| state.update(cx, |s, cx| s.select_all(cx)))
            }),
    );
    if s.clusters.is_empty() {
        list = list.child(
            div()
                .p(px(8.))
                .text_size(px(12.5))
                .text_color(c(MUTED))
                .child("No contexts found in kubeconfig"),
        );
    }
    for info in &s.clusters {
        let id = info.id.clone();
        let checked = s.selected.contains(&id);
        let (fg, _) = state_color(info.state);
        let toggle_state = state.clone();
        let only_state = state.clone();
        let toggle_id = id.clone();
        let only_id = id.clone();
        list = list.child(
            h_flex()
                .id(SharedString::from(format!("switch-{}", id)))
                .gap(px(8.))
                .h(px(30.))
                .px(px(8.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(c(SELECTED_BG)))
                .on_click(move |_, _, cx| {
                    toggle_state.update(cx, |s, cx| s.toggle_cluster(&toggle_id, cx))
                })
                .child(
                    div()
                        .size(px(14.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(c(if checked { ACCENT } else { CONTROL_BORDER }))
                        .bg(if checked {
                            c(ACCENT)
                        } else {
                            transparent_black()
                        })
                        .when(checked, |d| {
                            d.child(
                                Icon::new(IconName::Check)
                                    .with_size(px(11.))
                                    .text_color(gpui_kit::white()),
                            )
                        }),
                )
                .child(div().size(px(8.)).rounded(px(2.)).bg(c(id.color())))
                .child(
                    mono()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .child(id.to_string()),
                )
                .child(div().size(px(6.)).rounded_full().bg(c(fg)))
                .child(
                    div()
                        .id(SharedString::from(format!("only-{}", id)))
                        .text_size(px(11.))
                        .text_color(c(LINK))
                        .px(px(4.))
                        .child("only")
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            only_state.update(cx, |s, cx| s.select_only(&only_id, cx))
                        }),
                ),
        );
    }
    list.into_any_element()
}

/// The Orrery mark: accent rounded square with the white orbit glyph.
pub fn logo(size: f32) -> Div {
    div()
        .flex_none()
        .size(px(size))
        .rounded(px(size * 7. / 26.))
        .bg(c(ACCENT))
        .child(
            svg()
                .path(ORBIT_ICON)
                .size(px(size))
                .text_color(gpui_kit::white()),
        )
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(220.))
            .h_full()
            .flex_none()
            .bg(c(SIDEBAR))
            .border_r_1()
            .border_color(c(BORDER_SOFT))
            .text_color(c(TEXT))
            .child(self.render_header(window, cx))
            .child(self.render_groups(cx))
            .child(self.render_footer(cx))
    }
}
