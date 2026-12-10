//! Command palette (⌘K / Ctrl+K, matches `Palette.dc.html`): fuzzy search over
//! resources in every connected cluster, plus commands. Clusters that could not be
//! searched are listed with the reason.
//!
//! The open object's actions are commands too, and a query that starts with an
//! action ("restart web", "reconcile apps") lists the objects it can be made on.
//! Each still asks in the same dialog as its button.

use gpui_kit::assets::IconName;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::actions::{self, Action};
use orrery_core::search::{SearchHit, commands_first, rank_scored, search_store};
use orrery_core::{ClusterId, Kind, Object, ObjectKey, SessionState};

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
    Act(ObjectKey, Action),
    AllowChanges(ClusterId),
    Lock(ClusterId),
    /// The page again beside it.
    Split,
    ClosePane,
    OtherPane,
}

impl Command {
    /// The cluster an action applies to.
    fn cluster(&self) -> Option<&ClusterId> {
        match self {
            Command::Act(key, _) => Some(&key.cluster),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct CommandItem {
    label: String,
    hint: &'static str,
    command: Command,
    /// Where an action applies (cluster / namespace).
    place: Option<String>,
    /// Why an action cannot be made right now; opening it says so.
    why_not: Option<SharedString>,
}

impl CommandItem {
    fn new(label: impl Into<String>, hint: &'static str, command: Command) -> Self {
        Self {
            label: label.into(),
            hint,
            command,
            place: None,
            why_not: None,
        }
    }

    /// `action` on `obj`: "Restart Deployment web", "Delete pod web-1".
    fn action(state: &Entity<AppState>, obj: &Object, action: Action, cx: &App) -> Self {
        let place = match &obj.key.namespace {
            Some(ns) => format!("{} / {ns}", obj.key.cluster),
            None => obj.key.cluster.to_string(),
        };
        Self {
            label: action.title(obj, None).trim_end_matches('?').to_string(),
            hint: "action",
            command: Command::Act(obj.key.clone(), action),
            place: Some(place),
            why_not: crate::actions::why_not(state, obj, action, cx),
        }
    }
}

enum Entry {
    Resource(SearchHit),
    Command(CommandItem),
}

/// What an entry opens, to find the highlighted one again after a refresh.
#[derive(PartialEq)]
enum Opens {
    Object(ObjectKey),
    Command(Command),
}

impl Entry {
    fn opens(&self) -> Opens {
        match self {
            Entry::Resource(hit) => Opens::Object(hit.object.key.clone()),
            Entry::Command(item) => Opens::Command(item.command.clone()),
        }
    }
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
                |this: &mut Self, s, ev: &InputEvent, window, cx| match ev {
                    InputEvent::Change => {
                        // A new query starts at its best match.
                        this.query = s.read(cx).value().to_string();
                        this.entries.clear();
                        this.selected = 0;
                        this.refresh(cx);
                    }
                    // Ctrl+Enter (⌘↵): beside, in the other pane.
                    InputEvent::PressEnter { secondary, .. } => {
                        this.confirm(*secondary, window, cx)
                    }
                    _ => {}
                },
            ),
            cx.observe(&tick, |this: &mut Self, _: Entity<StoreTick>, cx| {
                this.refresh(cx)
            }),
            // Cluster changes, and the cluster's answers on what the user may
            // change (an action listed before the answer came is updated).
            cx.observe(&state, |this: &mut Self, _, cx| this.refresh(cx)),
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
        let mut out = Vec::new();
        // The open object's actions first.
        if let Page::Detail(key) = s.page()
            && let Some(obj) = s.store.get(key)
        {
            for action in actions::available(&obj) {
                out.push(CommandItem::action(&self.state, &obj, action, cx));
            }
        }
        out.push(CommandItem::new(
            "Go to Health",
            "page",
            Command::Go(Page::Health),
        ));
        out.push(CommandItem::new(
            "Go to Clusters",
            "page",
            Command::Go(Page::Clusters),
        ));
        // Every page in the sidebar: built-in kinds (one entry per merged page),
        // Flux and custom kinds only where a selected cluster serves them.
        let mut kinds: Vec<Kind> = Kind::ALL
            .into_iter()
            .filter(|k| k.page_kind() == *k && !k.is_flux())
            .collect();
        if s.flux_available() {
            out.push(CommandItem::new(
                "Go to Flux overview",
                "page",
                Command::Go(Page::Flux),
            ));
            kinds.extend(Kind::FLUX.into_iter().filter(|k| s.kind_served(*k)));
        }
        kinds.extend(s.custom_groups().into_iter().flat_map(|(_, k)| k));
        for k in kinds {
            let label = match k.section() {
                orrery_core::Section::Helm => "Go to Releases (Helm)".to_string(),
                orrery_core::Section::CustomResources => {
                    format!("Go to {} ({})", k.title(), k.group_kind().0)
                }
                _ => format!("Go to {}", k.title()),
            };
            out.push(CommandItem::new(
                label,
                "page",
                Command::Go(Page::Resources(k)),
            ));
        }
        out.push(CommandItem::new(
            "Go to Connections",
            "page",
            Command::Go(Page::Connections),
        ));
        out.push(CommandItem::new(
            "Apply YAML…",
            "page",
            Command::Go(Page::Apply),
        ));
        out.push(CommandItem::new(
            "Go to Settings",
            "page",
            Command::Go(Page::Settings),
        ));
        if s.panes.is_split() {
            out.push(CommandItem::new(
                "Close this pane",
                "pane",
                Command::ClosePane,
            ));
            out.push(CommandItem::new(
                "Switch to the other pane",
                "pane",
                Command::OtherPane,
            ));
        } else {
            out.push(CommandItem::new(
                "Split view: this page side by side",
                "pane",
                Command::Split,
            ));
        }
        out.push(CommandItem::new(
            "Show all clusters (combined view)",
            "scope",
            Command::ScopeAll,
        ));
        for c in &s.clusters {
            out.push(CommandItem::new(
                format!("Switch cluster: {}", c.id),
                "scope",
                Command::ScopeOnly(c.id.clone()),
            ));
            match c.state {
                SessionState::AuthExpired => out.push(CommandItem::new(
                    format!("Sign in again: {}", c.id),
                    "auth",
                    Command::SignIn(c.id.clone()),
                )),
                SessionState::Offline | SessionState::Degraded => out.push(CommandItem::new(
                    format!("Reconnect: {}", c.id),
                    "retry",
                    Command::Retry(c.id.clone()),
                )),
                _ => {}
            }
            if actions::needs_unlock(&c.id) {
                out.push(if s.manager.changes_allowed(&c.id) {
                    CommandItem::new(
                        format!("Lock production: {}", c.id),
                        "prod",
                        Command::Lock(c.id.clone()),
                    )
                } else {
                    CommandItem::new(
                        format!("Allow changes to production: {}", c.id),
                        "prod",
                        Command::AllowChanges(c.id.clone()),
                    )
                });
            }
        }
        out
    }

    /// "restart web": the objects of the searchable clusters `action` can be
    /// made on, best match first. Their kinds are watched where served (the
    /// Flux kinds are not among the palette's usual ones).
    fn action_targets(
        &self,
        action: Action,
        rest: &str,
        searchable: &[ClusterId],
        cx: &App,
    ) -> Vec<CommandItem> {
        let s = self.state.read(cx);
        for id in searchable {
            let kinds: Vec<Kind> = action
                .kinds()
                .iter()
                .copied()
                .filter(|k| s.info(id).and_then(|i| i.serves(*k)) == Some(true))
                .collect();
            s.manager.watch(std::slice::from_ref(id), &kinds);
        }
        if rest.is_empty() {
            return Vec::new();
        }
        let mut items: Vec<CommandItem> =
            search_store(&s.store, searchable, action.kinds(), rest, 40)
                .into_iter()
                .filter(|hit| actions::available(&hit.object).contains(&action))
                .map(|hit| CommandItem::action(&self.state, &hit.object, action, cx))
                .collect();
        // Those that can be made now first, each group best match first.
        items.sort_by_key(|item| item.why_not.is_some());
        items.truncate(8);
        items
    }

    /// Rebuilds the entries (on each keystroke, store tick and cluster
    /// change). The highlighted entry stays highlighted where it still is,
    /// even when the groups swap places, so Enter opens what is shown.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let highlighted = self.entries.get(self.selected).map(Entry::opens);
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

        let mut resources = Vec::new();
        let mut targets = Vec::new();
        if let Some((action, rest)) = actions::parse_command(&self.query) {
            targets = self.action_targets(action, rest, &searchable, cx);
        }
        if searches_resources(&self.query) {
            // The watched kinds, plus whatever tables have already loaded
            // (roles, custom resources, ...); no extra watches are started.
            let mut kinds: Vec<Kind> = Kind::SEARCHABLE.to_vec();
            for k in store.kinds(&searchable) {
                if k.palette_searchable() && !kinds.contains(&k) {
                    kinds.push(k);
                }
            }
            resources = search_store(&store, &searchable, &kinds, &self.query, 40);
        }
        let commands = self.commands(cx);
        let limit = if self.query.trim().is_empty() { 8 } else { 6 };
        // An action's matches first; the open object may be among them too.
        let ranked: Vec<(u32, CommandItem)> =
            rank_scored(&commands, &self.query, |c| c.label.clone())
                .into_iter()
                .filter(|(_, c)| !targets.iter().any(|t| t.command == c.command))
                .take(limit)
                .collect();
        // The group with the better best match goes first, so Enter opens it.
        let first = commands_first(
            resources.iter().map(|h| h.match_score).max(),
            ranked.first().map(|(s, _)| *s),
        );
        let commands = targets
            .into_iter()
            .chain(ranked.into_iter().map(|(_, c)| c))
            .map(Entry::Command);
        let resources = resources.into_iter().map(Entry::Resource);
        self.entries = if first {
            commands.chain(resources).collect()
        } else {
            resources.chain(commands).collect()
        };
        if let Some(ix) = highlighted.and_then(|h| self.entries.iter().position(|e| e.opens() == h))
        {
            if ix != self.selected {
                self.selected = ix;
                self.scroll.scroll_to_item(ix);
            }
        } else if self.selected >= self.entries.len() {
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

    /// Whether entry `ix` opens a page (and so can open beside).
    fn opens_page(&self, ix: usize) -> bool {
        match self.entries.get(ix) {
            Some(Entry::Resource(_)) => true,
            Some(Entry::Command(cmd)) => matches!(cmd.command, Command::Go(_)),
            None => false,
        }
    }

    fn confirm(&mut self, beside: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open(self.selected, beside, window, cx);
    }

    /// Opens entry `ix`; a page `beside` the active one, in the other pane.
    fn open(&mut self, ix: usize, beside: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(ix) else {
            return;
        };
        match entry {
            Entry::Resource(hit) => {
                let key = hit.object.key.clone();
                self.state.update(cx, |s, cx| {
                    let cluster = key.cluster.clone();
                    s.open(Page::Detail(key), beside, cx);
                    // The object's cluster joins the selection of the pane it
                    // opened in (the active one now).
                    s.include_cluster(&cluster, cx);
                });
            }
            Entry::Command(cmd) => {
                let cmd = cmd.command.clone();
                let state = self.state.clone();
                match cmd {
                    // Dialogs open once the palette has closed and the page
                    // has the focus back: the close event is handled before
                    // the deferred call. A dialog returns the focus to where
                    // it was when it opened, and takes Escape and Enter.
                    Command::Act(key, action) => {
                        cx.emit(PaletteEvent::Close);
                        window.defer(cx, move |window, cx| act(&state, &key, action, window, cx));
                        return;
                    }
                    Command::AllowChanges(id) => {
                        cx.emit(PaletteEvent::Close);
                        window.defer(cx, move |window, cx| {
                            crate::actions::open_unlock(state, id, window, cx)
                        });
                        return;
                    }
                    cmd => state.update(cx, |s, cx| match cmd {
                        Command::Go(page) if beside => s.navigate_beside(page, cx),
                        Command::Go(page) => s.navigate(page, cx),
                        Command::Split => {
                            s.split(cx);
                        }
                        Command::ClosePane => s.close_pane(s.panes.active(), cx),
                        Command::OtherPane => {
                            if let Some(other) = s.panes.other() {
                                s.activate_pane(other, cx);
                            }
                        }
                        Command::ScopeOnly(id) => s.select_only(&id, cx),
                        Command::ScopeAll => s.select_all(cx),
                        Command::Retry(id) => s.manager.retry(&id),
                        Command::SignIn(id) => s.manager.sign_in(&id),
                        Command::Lock(id) => s.lock(&id, cx),
                        Command::Act(..) | Command::AllowChanges(_) => {}
                    }),
                }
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
            .hover(|s| s.bg(c(ROW_HOVER_BG)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.open(ix, false, window, cx)))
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
            .hover(|s| s.bg(c(ROW_HOVER_BG)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.open(ix, false, window, cx)))
            .child(
                div()
                    .w(px(74.))
                    .flex()
                    .justify_center()
                    .text_color(c(LINK))
                    .child(Icon::new(IconName::ArrowRight).with_size(px(16.))),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().text_size(px(13.5)).child(item.label.clone()))
                    // An action's place, and why it cannot be made now.
                    .when_some(item.place.clone(), |d, place| {
                        d.child(
                            h_flex()
                                .min_w_0()
                                .gap(px(6.))
                                .text_size(px(12.))
                                .text_color(c(MUTED))
                                .when_some(item.command.cluster(), |d, id| {
                                    d.child(cluster_dot(id, 8.))
                                })
                                .child(mono().flex_none().child(place))
                                .when_some(item.why_not.clone(), |d, why| {
                                    d.child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .text_color(c(WARNING))
                                            .child(format!("· {why}")),
                                    )
                                }),
                        )
                    }),
            )
            .child(kbd(item.hint))
            .into_any_element()
    }
}

/// Asks to confirm `action` on the object as the store has it now, or says
/// why it cannot be made.
fn act(
    state: &Entity<AppState>,
    key: &ObjectKey,
    action: Action,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(obj) = state.read(cx).store.get(key) else {
        let note = Notification::warning(format!("{} {} is gone", key.kind.meta().kind, key.name));
        window.push_notification(note, cx);
        return;
    };
    match crate::actions::why_not(state, &obj, action, cx) {
        Some(why) => {
            let note = Notification::warning(why)
                .title(format!("Cannot {}", action.label().to_lowercase()));
            window.push_notification(note, cx);
        }
        None => crate::actions::open_confirm(state.clone(), obj, action, None, window, cx),
    }
}

/// Whether `query` searches resources: anything but an action with a target
/// ("restart web"). A bare verb ("run", "pause") still does, as it may be the
/// start of a name ("runner").
fn searches_resources(query: &str) -> bool {
    !query.trim().is_empty()
        && actions::parse_command(query).is_none_or(|(_, rest)| rest.is_empty())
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
        for ix in 0..self.entries.len() {
            let el = match &self.entries[ix] {
                Entry::Resource(hit) => {
                    if !seen_resource {
                        list = list.child(group("RESOURCES", seen_command));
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
        // No resource matched (commands, if any, then come first). An action
        // query ("restart web") lists objects as actions instead.
        if n_resources == 0 && searches_resources(&self.query) {
            list = list.child(group("RESOURCES", seen_command)).child(
                div()
                    .px(px(18.))
                    .py(px(8.))
                    .text_size(px(13.))
                    .text_color(c(MUTED))
                    .child("No matching resources"),
            );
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
                                .text_color(c(MATCH_TEXT))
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
                            // Only for what opens a page.
                            .when(self.opens_page(self.selected), |d| {
                                d.child(
                                    h_flex()
                                        .gap(px(4.))
                                        .child(kbd(if cfg!(target_os = "macos") {
                                            "⌘↵"
                                        } else {
                                            "Ctrl+↵"
                                        }))
                                        .child("open beside"),
                                )
                            })
                            .child(div().flex_1())
                            .child(h_flex().gap(px(4.)).child(kbd("esc")).child("close")),
                    ),
            )
    }
}
