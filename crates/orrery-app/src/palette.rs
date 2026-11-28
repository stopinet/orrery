//! Command palette (⌘K / Ctrl+K, matches `Palette.dc.html`): fuzzy search over
//! resources in every connected cluster, plus commands. Clusters that could not be
//! searched are listed with the reason.

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::search::{SearchHit, rank, search_store};
use orrery_core::{ClusterId, Kind, SessionState};

use crate::nav::Page;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::widgets::*;

#[derive(Clone, Debug, PartialEq)]
enum Command {
    Go(Page),
    ScopeOnly(ClusterId),
    ScopeAll,
    Retry(ClusterId),
    SignIn(ClusterId),
}

#[derive(Clone)]
struct CommandItem {
    label: String,
    hint: &'static str,
    command: Command,
}

enum Entry {
    Resource(SearchHit),
    Command(CommandItem),
}

pub enum PaletteEvent {
    Close,
}

impl EventEmitter<PaletteEvent> for Palette {}

pub struct Palette {
    state: Entity<AppState>,
    input: Entity<InputState>,
    entries: Vec<Entry>,
    selected: usize,
    query: String,
    searched: usize,
    total_clusters: usize,
    unavailable: Vec<(ClusterId, String, SessionState)>,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl Palette {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Search resources or run a command"));
        input.update(cx, |i, cx| i.focus(window, cx));
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, s, ev: &InputEvent, _, cx| match ev {
                    InputEvent::Change => {
                        this.query = s.read(cx).value().to_string();
                        this.selected = 0;
                        this.refresh(cx);
                    }
                    InputEvent::PressEnter { .. } => this.confirm(cx),
                    _ => {}
                },
            ),
            cx.observe(&tick, |this: &mut Self, _: Entity<StoreTick>, cx| {
                this.refresh(cx)
            }),
        ];
        let mut this = Self {
            state,
            input,
            entries: Vec::new(),
            selected: 0,
            query: String::new(),
            searched: 0,
            total_clusters: 0,
            unavailable: Vec::new(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        };
        this.touch(cx);
        this.refresh(cx);
        this
    }

    /// Palette search covers every connected cluster, so make sure the searchable
    /// kinds are watched there (lazily, like any visible view).
    fn touch(&self, cx: &App) {
        let s = self.state.read(cx);
        let usable: Vec<ClusterId> = s
            .clusters
            .iter()
            .filter(|c| c.state.is_usable())
            .map(|c| c.id.clone())
            .collect();
        s.manager.watch(&usable, &Kind::SEARCHABLE);
    }

    fn commands(&self, cx: &App) -> Vec<CommandItem> {
        let s = self.state.read(cx);
        let mut out = vec![
            CommandItem {
                label: "Go to Health".into(),
                hint: "page",
                command: Command::Go(Page::Health),
            },
            CommandItem {
                label: "Go to Clusters".into(),
                hint: "page",
                command: Command::Go(Page::Clusters),
            },
        ];
        // Every page in the sidebar: built-in kinds (one entry per merged page),
        // Flux and custom kinds only where a selected cluster serves them.
        let mut kinds: Vec<Kind> = Kind::ALL
            .into_iter()
            .filter(|k| k.page_kind() == *k && !k.is_flux())
            .collect();
        if s.flux_available() {
            out.push(CommandItem {
                label: "Go to Flux overview".into(),
                hint: "page",
                command: Command::Go(Page::Flux),
            });
            kinds.extend(Kind::FLUX.into_iter().filter(|k| s.kind_served(*k)));
        }
        kinds.extend(s.custom_groups().into_iter().flat_map(|(_, k)| k));
        for k in kinds {
            out.push(CommandItem {
                label: match k.section() {
                    orrery_core::Section::Helm => "Go to Releases (Helm)".to_string(),
                    orrery_core::Section::CustomResources => {
                        format!("Go to {} ({})", k.title(), k.group_kind().0)
                    }
                    _ => format!("Go to {}", k.title()),
                },
                hint: "page",
                command: Command::Go(Page::Resources(k)),
            });
        }
        out.push(CommandItem {
            label: "Go to Connections".into(),
            hint: "page",
            command: Command::Go(Page::Connections),
        });
        out.push(CommandItem {
            label: "Show all clusters (combined view)".into(),
            hint: "scope",
            command: Command::ScopeAll,
        });
        for c in &s.clusters {
            out.push(CommandItem {
                label: format!("Switch cluster: {}", c.id),
                hint: "scope",
                command: Command::ScopeOnly(c.id.clone()),
            });
            match c.state {
                SessionState::AuthExpired => out.push(CommandItem {
                    label: format!("Sign in again: {}", c.id),
                    hint: "auth",
                    command: Command::SignIn(c.id.clone()),
                }),
                SessionState::Offline | SessionState::Degraded => out.push(CommandItem {
                    label: format!("Reconnect: {}", c.id),
                    hint: "retry",
                    command: Command::Retry(c.id.clone()),
                }),
                _ => {}
            }
        }
        out
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let (store, all, unavailable) = {
            let s = self.state.read(cx);
            let all: Vec<ClusterId> = s.clusters.iter().map(|c| c.id.clone()).collect();
            let unavailable: Vec<(ClusterId, String, SessionState)> = s
                .manager
                .unavailable(&all)
                .into_iter()
                .map(|(id, why)| {
                    let st = s
                        .info(&id)
                        .map(|i| i.state)
                        .unwrap_or(SessionState::Offline);
                    (id, why, st)
                })
                .collect();
            (s.store.clone(), all, unavailable)
        };
        let searchable: Vec<ClusterId> = all
            .iter()
            .filter(|c| !unavailable.iter().any(|(u, _, _)| u == *c))
            .cloned()
            .collect();
        self.searched = searchable.len();
        self.total_clusters = all.len();
        self.unavailable = unavailable;

        let mut entries = Vec::new();
        if !self.query.trim().is_empty() {
            // The watched kinds, plus whatever tables have already loaded
            // (roles, custom resources, ...); no extra watches are started.
            let mut kinds: Vec<Kind> = Kind::SEARCHABLE.to_vec();
            for k in store.kinds(&searchable) {
                if k.palette_searchable() && !kinds.contains(&k) {
                    kinds.push(k);
                }
            }
            for hit in search_store(&store, &searchable, &kinds, &self.query, 40) {
                entries.push(Entry::Resource(hit));
            }
        }
        let commands = self.commands(cx);
        let ranked = rank(&commands, &self.query, |c| c.label.clone());
        let limit = if self.query.trim().is_empty() { 8 } else { 6 };
        entries.extend(ranked.into_iter().take(limit).map(Entry::Command));
        self.entries = entries;
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
        cx.notify();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let n = self.entries.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(n)) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        self.open(self.selected, cx);
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(ix) else {
            return;
        };
        match entry {
            Entry::Resource(hit) => {
                let key = hit.object.key.clone();
                self.state.update(cx, |s, cx| {
                    if !s.selected.contains(&key.cluster) {
                        s.selected.insert(key.cluster.clone());
                    }
                    s.navigate(Page::Detail(key), cx)
                });
            }
            Entry::Command(cmd) => {
                let cmd = cmd.command.clone();
                let state = self.state.clone();
                state.update(cx, |s, cx| match cmd {
                    Command::Go(page) => s.navigate(page, cx),
                    Command::ScopeOnly(id) => s.select_only(&id, cx),
                    Command::ScopeAll => s.select_all(cx),
                    Command::Retry(id) => s.manager.retry(&id),
                    Command::SignIn(id) => s.manager.sign_in(&id),
                });
            }
        }
        cx.emit(PaletteEvent::Close);
    }

    fn render_resource(&self, ix: usize, hit: &SearchHit, cx: &mut Context<Self>) -> AnyElement {
        let o = &hit.object;
        let on = ix == self.selected;
        let where_ = match &o.key.namespace {
            Some(ns) => format!("{} / {}", o.key.cluster, ns),
            None => o.key.cluster.to_string(),
        };
        h_flex()
            .id(("res", ix))
            .gap(px(12.))
            .px(px(18.))
            .py(px(10.))
            .when(on, |d| d.bg(c(SELECTED_BG)))
            .hover(|s| s.bg(c(0x161C24)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.open(ix, cx)))
            .child(
                pill(o.key.kind.short(), c(PROVIDER_FG), c(PROVIDER_BG))
                    .min_w(px(74.))
                    .justify_center(),
            )
            .child(
                mono()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(13.))
                    .child(o.display_name().to_string()),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .child(cluster_dot(&o.key.cluster, 8.))
                    .child(mono().child(where_)),
            )
            .child(
                div()
                    .w(px(116.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .text_color(tone_fg(hit.tone))
                    .child(hit.state.clone()),
            )
            .into_any_element()
    }

    fn render_command(&self, ix: usize, item: &CommandItem, cx: &mut Context<Self>) -> AnyElement {
        let on = ix == self.selected;
        h_flex()
            .id(("cmd", ix))
            .gap(px(12.))
            .px(px(18.))
            .py(px(10.))
            .when(on, |d| d.bg(c(SELECTED_BG)))
            .hover(|s| s.bg(c(0x161C24)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.open(ix, cx)))
            .child(
                div()
                    .w(px(74.))
                    .flex()
                    .justify_center()
                    .text_color(c(LINK))
                    .child(Icon::new(IconName::ArrowRight).with_size(px(16.))),
            )
            .child(div().flex_1().text_size(px(13.5)).child(item.label.clone()))
            .child(kbd(item.hint))
            .into_any_element()
    }
}

fn group(label: &'static str, top_border: bool) -> Div {
    div()
        .px(px(18.))
        .pt(px(12.))
        .pb(px(6.))
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(LABEL))
        .when(top_border, |d| {
            d.border_t_1().border_color(c(BORDER_SOFT)).mt(px(6.))
        })
        .child(label)
}

impl Render for Palette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = v_flex()
            .id("palette-list")
            .max_h(px(460.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll);
        let mut seen_resource = false;
        let mut seen_command = false;
        let n_resources = self
            .entries
            .iter()
            .filter(|e| matches!(e, Entry::Resource(_)))
            .count();
        if !self.query.trim().is_empty() && n_resources == 0 {
            list = list.child(group("RESOURCES", false)).child(
                div()
                    .px(px(18.))
                    .py(px(8.))
                    .text_size(px(13.))
                    .text_color(c(MUTED))
                    .child("No matching resources"),
            );
            seen_resource = true;
        }
        for ix in 0..self.entries.len() {
            let el = match &self.entries[ix] {
                Entry::Resource(hit) => {
                    if !seen_resource {
                        list = list.child(group("RESOURCES", false));
                        seen_resource = true;
                    }
                    let hit = hit.clone();
                    self.render_resource(ix, &hit, cx)
                }
                Entry::Command(item) => {
                    if !seen_command {
                        list = list.child(group("ACTIONS", seen_resource));
                        seen_command = true;
                    }
                    let item = item.clone();
                    self.render_command(ix, &item, cx)
                }
            };
            list = list.child(el);
        }

        let mut notices = v_flex();
        for (id, why, st) in &self.unavailable {
            let id2 = id.clone();
            let action = match st {
                SessionState::AuthExpired => "Sign in",
                SessionState::Connecting => "",
                _ => "Retry",
            };
            notices = notices.child(
                h_flex()
                    .gap(px(8.))
                    .px(px(18.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(c(BORDER_SOFT))
                    .bg(c(WARNING_BG))
                    .text_size(px(12.5))
                    .text_color(c(WARNING))
                    .child(Icon::new(IconName::TriangleAlert).with_size(px(14.)))
                    .child(format!("{id} was not searched: {why}."))
                    .child(div().flex_1())
                    .when(!action.is_empty(), |d| {
                        let st = *st;
                        d.child(
                            div()
                                .id(SharedString::from(format!("notice-{id}")))
                                .text_color(c(0xD6BD80))
                                .underline()
                                .cursor_pointer()
                                .child(action)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let m = this.state.read(cx).manager.clone();
                                    if st == SessionState::AuthExpired {
                                        m.sign_in(&id2)
                                    } else {
                                        m.retry(&id2)
                                    }
                                })),
                        )
                    }),
            );
        }

        let searched = format!(
            "{} of {} clusters searched",
            self.searched, self.total_clusters
        );
        div()
            .id("palette-backdrop")
            .absolute()
            .inset_0()
            .bg(hsla(216. / 360., 0.33, 0.03, 0.6))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Close)))
            .child(
                v_flex()
                    .id("palette")
                    .absolute()
                    .top(px(96.))
                    .left_0()
                    .right_0()
                    .mx_auto()
                    .w(px(720.))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .rounded(px(14.))
                    .bg(c(PANEL))
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                        match ev.keystroke.key.as_str() {
                            "up" => this.move_selection(-1, cx),
                            "down" => this.move_selection(1, cx),
                            "escape" => cx.emit(PaletteEvent::Close),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .px(px(18.))
                            .py(px(14.))
                            .border_b_1()
                            .border_color(c(BORDER_SOFT))
                            .child(
                                Icon::new(IconName::Search)
                                    .with_size(px(18.))
                                    .text_color(c(MUTED)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .font_family(MONO_FONT)
                                    .text_size(px(16.))
                                    .child(Input::new(&self.input).appearance(false).large()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c(LABEL))
                                    .child(searched),
                            ),
                    )
                    .child(list)
                    .child(notices)
                    .child(
                        h_flex()
                            .gap(px(18.))
                            .px(px(18.))
                            .py(px(10.))
                            .border_t_1()
                            .border_color(c(BORDER_SOFT))
                            .text_size(px(12.))
                            .text_color(c(LABEL))
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .child(kbd("↑"))
                                    .child(kbd("↓"))
                                    .child("move"),
                            )
                            .child(h_flex().gap(px(4.)).child(kbd("↵")).child("open"))
                            .child(div().flex_1())
                            .child(h_flex().gap(px(4.)).child(kbd("esc")).child("close")),
                    ),
            )
    }
}
