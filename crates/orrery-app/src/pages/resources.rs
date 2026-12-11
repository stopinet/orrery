//! Live, virtualized resource tables across all selected clusters
//! (matches `Workloads.dc.html`).

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::table::{
    Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableState,
};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::object::StatusClass;
use orrery_core::store::Usage;
use orrery_core::view::{
    Cell, CellContext, ColumnId, MAX_PINNED_ROWS, StatusTab, TableQuery, TableView, cell,
    column_title, column_width, columns, list_page, run_query,
};
use orrery_core::{ClusterId, Kind, Object, ObjectKey, Store};

use crate::nav::Page;
use crate::state::{AppState, StoreTick, TableMemory};
use crate::theme::*;
use crate::widgets::*;

enum PinAction {
    Toggle(ObjectKey),
    ClearAll,
}

fn column_key(col: ColumnId) -> SharedString {
    SharedString::from(format!("{col:?}"))
}

/// Aligns a restored multi-column sort with `TableState::multi_sort(true)`,
/// which initializes sort priorities left-to-right from `TableDelegate::column`,
/// and drops any columns no longer present (e.g. changed CRD printer columns).
fn normalize_initial_sort(
    columns: &[ColumnId],
    sort: &[(ColumnId, bool)],
) -> Vec<(ColumnId, bool)> {
    columns
        .iter()
        .filter_map(|col| {
            sort.iter()
                .find(|(s, _)| s == col)
                .map(|&(_, desc)| (*col, desc))
        })
        .collect()
}

fn parse_multi_sort(
    columns: &[ColumnId],
    sort_cols: &[(SharedString, ColumnSort)],
) -> Vec<(ColumnId, bool)> {
    sort_cols
        .iter()
        .filter_map(|(key, sort)| {
            let desc = match sort {
                ColumnSort::Ascending => false,
                ColumnSort::Descending => true,
                ColumnSort::Default => return None,
            };
            let col = columns.iter().copied().find(|c| column_key(*c) == *key)?;
            Some((col, desc))
        })
        .collect()
}

fn header_bg_token(priority: Option<usize>) -> Option<u32> {
    match priority {
        Some(0) => Some(SELECTED_BG),
        Some(_) => Some(SORT_SECONDARY_BG),
        None => None,
    }
}

pub struct ResourceTable {
    kind: Kind,
    /// Set when no selected cluster serves this kind.
    unserved: bool,
    columns: Vec<ColumnId>,
    view: TableView,
    usage: HashMap<(ClusterId, Arc<str>, Arc<str>), Usage>,
    node_usage: HashMap<(ClusterId, Arc<str>), Usage>,
    now: i64,
    sort: Vec<(ColumnId, bool)>,
    /// Set when the user changes the sort; the page re-runs the query.
    sort_changed: bool,
    /// Explicitly pinned rows, mirrored from [`ResourcesPage`] for row styling
    /// and context menu labels.
    pinned: Vec<ObjectKey>,
    /// Set by the row context menu; consumed by [`ResourcesPage`].
    pin_action: Option<PinAction>,
}

impl ResourceTable {
    fn new(kind: Kind, sort: Vec<(ColumnId, bool)>, pinned: Vec<ObjectKey>) -> Self {
        let cols = columns(kind);
        let sort = normalize_initial_sort(&cols, &sort);
        Self {
            kind,
            unserved: false,
            columns: cols,
            view: TableView::default(),
            usage: HashMap::new(),
            node_usage: HashMap::new(),
            now: orrery_core::time::now_unix(),
            sort,
            sort_changed: false,
            pinned,
            pin_action: None,
        }
    }

    fn sort_priority(&self, col_ix: usize) -> Option<usize> {
        let col = *self.columns.get(col_ix)?;
        self.sort.iter().position(|(c, _)| *c == col)
    }

    fn ctx(&self) -> CellContext<'_> {
        CellContext {
            now: self.now,
            usage: &self.usage,
            node_usage: &self.node_usage,
        }
    }

    pub fn row(&self, ix: usize) -> Option<&Arc<Object>> {
        self.view.rows.get(ix)
    }

    pub fn to_csv(&self, cx: &App) -> (String, usize) {
        let headers: Vec<&str> = self
            .columns
            .iter()
            .map(|c| column_title(self.kind, *c))
            .collect();
        let row_count = self.view.rows.len();
        let col_count = self.columns.len();
        let mut rows = Vec::with_capacity(row_count);
        for row_ix in 0..row_count {
            let mut row = Vec::with_capacity(col_count);
            for col_ix in 0..col_count {
                row.push(
                    self.cell_label(row_ix, col_ix, cx)
                        .map(|s| s.to_string())
                        .unwrap_or_default(),
                );
            }
            rows.push(row);
        }
        (orrery_core::export::to_csv(&headers, &rows), row_count)
    }
}

fn render_cell(id: ElementId, value: Cell) -> AnyElement {
    match value {
        Cell::Cluster(c) => cluster_chip(&c).into_any_element(),
        Cell::Name(s) => mono()
            .text_size(px(12.5))
            .text_color(c(TEXT))
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(s)
            .into_any_element(),
        Cell::Text(s, tone) => div()
            .text_size(px(13.))
            .text_color(tone_fg(tone))
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(s)
            .into_any_element(),
        Cell::Pill(s, tone) => h_flex().child(tone_pill(s, tone)).into_any_element(),
        Cell::Gauge(g, kind) => gauge_cell(id, g, kind),
    }
}

impl TableDelegate for ResourceTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.view.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let col = self.columns[col_ix];
        let mut c = Column::new(column_key(col), column_title(self.kind, col))
            .width(px(column_width(self.kind, col)))
            .sortable();
        if let Some(&(_, desc)) = self.sort.iter().find(|(sorted, _)| *sorted == col) {
            c = c.sort(if desc {
                ColumnSort::Descending
            } else {
                ColumnSort::Ascending
            });
        }
        c
    }

    fn perform_multi_sort(
        &mut self,
        columns: &[(SharedString, ColumnSort)],
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        self.sort = parse_multi_sort(&self.columns, columns);
        self.sort_changed = true;
        cx.notify();
    }

    fn th_bg(&self, col_ix: usize, _: &App) -> Option<Background> {
        header_bg_token(self.sort_priority(col_ix)).map(|hex| c(hex).into())
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let color = match self.sort_priority(col_ix) {
            Some(0) => TEXT,
            Some(_) => TEXT_SOFT,
            None => LABEL,
        };
        div()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(c(color))
            .child(column_title(self.kind, self.columns[col_ix]))
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let obj = self.view.rows.get(row_ix);
        let is_frozen = row_ix < self.view.pinned_count;
        let is_last_frozen = self.view.pinned_count > 0 && row_ix + 1 == self.view.pinned_count;
        let is_manual = obj.is_some_and(|o| self.pinned.contains(&o.key));
        let is_problem = obj.is_some_and(|o| o.status_class() == StatusClass::Problem);
        let problem_bg = obj.is_some_and(|o| (o.key.kind == Kind::Pod || is_frozen) && is_problem);
        let pin_bar = if is_manual {
            Some(ACCENT)
        } else if is_frozen {
            Some(DANGER)
        } else {
            None
        };
        div()
            .id(("row", row_ix))
            .relative()
            .when(problem_bg, |d| d.bg(c(PROBLEM_ROW_BG)))
            .when(is_last_frozen, |d| {
                d.border_b_1().border_color(c(CONTROL_BORDER))
            })
            .when_some(pin_bar, |d, color| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(c(color)),
                )
            })
            .cursor_pointer()
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        mut menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(obj) = self.view.rows.get(row_ix) else {
            return menu;
        };
        let key = obj.key.clone();
        let is_pinned = self.pinned.contains(&key);
        let at_limit = !is_pinned && self.pinned.len() >= MAX_PINNED_ROWS;
        let label = if is_pinned {
            "Unpin row".to_string()
        } else if at_limit {
            format!("Pin row to top (max {MAX_PINNED_ROWS})")
        } else {
            "Pin row to top".to_string()
        };
        let table = cx.entity();
        menu = menu.item(
            PopupMenuItem::new(label)
                .disabled(at_limit)
                .on_click(move |_, _, cx| {
                    let key = key.clone();
                    table.update(cx, |t, cx| {
                        t.delegate_mut().pin_action = Some(PinAction::Toggle(key));
                        cx.notify();
                    });
                }),
        );
        if !self.pinned.is_empty() {
            let table = cx.entity();
            menu = menu.item(
                PopupMenuItem::new("Unpin all rows").on_click(move |_, _, cx| {
                    table.update(cx, |t, cx| {
                        t.delegate_mut().pin_action = Some(PinAction::ClearAll);
                        cx.notify();
                    });
                }),
            );
        }
        menu
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(o) = self.view.rows.get(row_ix) else {
            return div().into_any_element();
        };
        let col = self.columns[col_ix];
        let value = cell(o, col, &self.ctx());
        render_cell(
            ElementId::from((SharedString::from(format!("{col:?}")), row_ix)),
            value,
        )
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let o = self.view.rows.get(row_ix)?;
        Some(match cell(o, self.columns[col_ix], &self.ctx()) {
            Cell::Cluster(c) => c.to_string().into(),
            Cell::Name(s) | Cell::Text(s, _) | Cell::Pill(s, _) => s.into(),
            Cell::Gauge(Some(g), k) => k.format(g.usage).into(),
            Cell::Gauge(None, _) => "no metrics".into(),
        })
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.unserved {
            empty_state(
                format!("{} are not available", self.kind.title()),
                format!(
                    "None of the selected clusters serves {} ({}).",
                    self.kind.kind_name(),
                    match self.kind.group_kind().0 {
                        "" => "core",
                        g => g,
                    }
                ),
            )
        } else {
            empty_state(
                "Nothing to show",
                "No objects match the current scope and filters.",
            )
        }
    }
}

/// Inputs of the last query; the table is rebuilt only when they change.
type QueryKey = (
    Vec<ClusterId>,
    Option<String>,
    String,
    StatusTab,
    Vec<(ColumnId, bool)>,
    bool,
    Vec<ObjectKey>,
);

pub struct ResourcesPage {
    kind: Kind,
    /// The pane it is in (by id): its clusters are that pane's.
    pane: u64,
    state: Entity<AppState>,
    store: Arc<Store>,
    table: Entity<TableState<ResourceTable>>,
    filter: Entity<InputState>,
    namespace: Option<String>,
    tab: StatusTab,
    pin_problems: bool,
    pinned: Vec<ObjectKey>,
    ns_open: bool,
    add_open: bool,
    fingerprint: u64,
    query_key: Option<QueryKey>,
    last_change_ms: u64,
    /// Large tables rebuild at most every 100 ms; a deferred rebuild is pending.
    last_rebuild: std::time::Instant,
    deferred: Option<Task<()>>,
    /// Custom kind registry revision the columns were built for.
    custom_revision: u64,
    rewatch: crate::rewatch::Rewatch,
    /// Whether the last mouse press on the table held Ctrl/⌘ (a row it
    /// selects opens beside); cleared by a key, so keyboard moves do not.
    press_beside: bool,
    _subs: Vec<Subscription>,
}

/// The namespace a drill-down asked pane `pane`'s list of `kind` to show.
fn take_namespace(s: &mut AppState, pane: u64, kind: Kind) -> Option<String> {
    match &s.pending_namespace {
        Some((p, k, _)) if *p == pane && *k == kind => {
            s.pending_namespace.take().map(|(_, _, ns)| ns)
        }
        _ => None,
    }
}

impl ResourcesPage {
    pub fn new(
        kind: Kind,
        pane: u64,
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = state.read(cx).store.clone();
        let remembered = state.read(cx).table_memory(pane, kind);
        let namespace = state
            .update(cx, |s, _| take_namespace(s, pane, kind))
            .or(remembered.namespace);
        let mut pinned = remembered.pinned;
        pinned.truncate(MAX_PINNED_ROWS);
        let table = cx.new(|cx| {
            TableState::new(
                ResourceTable::new(kind, remembered.sort, pinned.clone()),
                window,
                cx,
            )
            .col_movable(false)
            .row_selectable(true)
            .multi_sort(true)
        });
        let initial_filter = remembered.filter;
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("name, label or status!=Running")
                .default_value(initial_filter)
        });
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&state, |this: &mut Self, state, cx| {
                // A drill-down into this list while it is already showing.
                let (pane, kind) = (this.pane, this.kind);
                if let Some(ns) = state.update(cx, |s, _| take_namespace(s, pane, kind)) {
                    this.namespace = Some(ns);
                    this.refresh(true, cx);
                }
                this.touch(cx);
                this.refresh(false, cx);
            }),
            cx.observe(&tick, |this: &mut Self, tick: Entity<StoreTick>, cx| {
                if this.rewatch.due(tick.read(cx).ticks, 0) {
                    this.touch(cx);
                }
                this.refresh(false, cx);
            }),
            cx.subscribe(&filter, |this: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.refresh(true, cx);
                }
            }),
            cx.subscribe_in(
                &table,
                window,
                |this: &mut Self, table, ev: &TableEvent, _, cx| match ev {
                    TableEvent::DoubleClickedRow(ix) => {
                        let beside = std::mem::take(&mut this.press_beside);
                        this.open_row(table, *ix, beside, cx);
                    }
                    TableEvent::SelectRow(_) | TableEvent::ClearSelection => {
                        cx.notify();
                    }
                    _ => {}
                },
            ),
            cx.observe(&table, |this: &mut Self, table, cx| {
                let sort_changed = table.read(cx).delegate().sort_changed;
                let has_pin_action = table.read(cx).delegate().pin_action.is_some();
                if sort_changed || has_pin_action {
                    let pin_action = table.update(cx, |t, _| {
                        let d = t.delegate_mut();
                        d.sort_changed = false;
                        d.pin_action.take()
                    });
                    if let Some(action) = pin_action {
                        match action {
                            PinAction::Toggle(key) => this.apply_toggle_pin(key),
                            PinAction::ClearAll => this.pinned.clear(),
                        }
                    }
                    this.refresh(true, cx);
                }
            }),
        ];
        let mut this = Self {
            kind,
            pane,
            state,
            store,
            table,
            filter,
            namespace,
            tab: remembered.tab,
            pin_problems: remembered.pin_problems,
            pinned,
            ns_open: false,
            add_open: false,
            fingerprint: 0,
            query_key: None,
            last_change_ms: 0,
            last_rebuild: std::time::Instant::now(),
            deferred: None,
            custom_revision: orrery_core::custom::revision(),
            rewatch: Default::default(),
            press_beside: false,
            _subs: subs,
        };
        // Through `rewatch`, so the first tick does not declare them again.
        let ticks = this.state.read(cx).tick.read(cx).ticks;
        if this.rewatch.due(ticks, 0) {
            this.touch(cx);
        }
        this.refresh(true, cx);
        this
    }

    fn open_row(
        &self,
        table: &Entity<TableState<ResourceTable>>,
        ix: usize,
        beside: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = table.read(cx).delegate().row(ix).map(|o| o.key.clone()) {
            self.state
                .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
        }
    }

    fn touch(&self, cx: &App) {
        // Metrics are polled while pods or nodes are visible (the watch on
        // them is what keeps the poller awake).
        self.state
            .read(cx)
            .watch_in(self.pane, self.kind.page_kinds());
    }

    /// Fingerprint over every kind the page shows.
    fn fingerprint(&self, scope: &[ClusterId]) -> u64 {
        let with_metrics = matches!(self.kind, Kind::Pod | Kind::Node);
        self.kind.page_kinds().iter().fold(0u64, |acc, k| {
            acc.rotate_left(7) ^ self.store.fingerprint(scope, *k, with_metrics)
        })
    }

    /// Custom kinds get their printer columns after the CRD has been read.
    fn sync_columns(&mut self, cx: &mut Context<Self>) {
        let rev = orrery_core::custom::revision();
        if rev == self.custom_revision {
            return;
        }
        self.custom_revision = rev;
        let cols = columns(self.kind);
        self.table.update(cx, |t, cx| {
            if t.delegate().columns != cols {
                let d = t.delegate_mut();
                d.columns = cols;
                d.sort.retain(|(c, _)| d.columns.contains(c));
                t.refresh(cx);
            }
        });
    }

    fn apply_toggle_pin(&mut self, key: ObjectKey) {
        if let Some(pos) = self.pinned.iter().position(|k| *k == key) {
            self.pinned.remove(pos);
        } else if self.pinned.len() < MAX_PINNED_ROWS {
            self.pinned.push(key);
        }
    }

    fn toggle_pin(&mut self, key: ObjectKey, cx: &mut Context<Self>) {
        self.apply_toggle_pin(key);
        self.refresh(true, cx);
    }

    fn clear_pins(&mut self, cx: &mut Context<Self>) {
        if !self.pinned.is_empty() {
            self.pinned.clear();
            self.refresh(true, cx);
        }
    }

    fn toggle_pin_problems(&mut self, cx: &mut Context<Self>) {
        self.pin_problems = !self.pin_problems;
        self.refresh(true, cx);
    }

    /// Re-runs the query when the store, scope or filters changed.
    fn refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        self.sync_columns(cx);
        let scope = self.state.read(cx).scope_in(self.pane);
        let fp = self.fingerprint(&scope);
        let text = self.filter.read(cx).value().to_string();
        let sort = self.table.read(cx).delegate().sort.clone();
        self.state.read(cx).remember_table(
            self.pane,
            self.kind,
            TableMemory {
                namespace: self.namespace.clone(),
                filter: text.clone(),
                tab: self.tab,
                sort: sort.clone(),
                pin_problems: self.pin_problems,
                pinned: self.pinned.clone(),
            },
        );
        let key = (
            scope.clone(),
            self.namespace.clone(),
            text.clone(),
            self.tab,
            sort.clone(),
            self.pin_problems,
            self.pinned.clone(),
        );
        if !force && fp == self.fingerprint && self.query_key.as_ref() == Some(&key) {
            // Only ages may have changed.
            self.table.update(cx, |t, cx| {
                t.delegate_mut().now = orrery_core::time::now_unix();
                cx.notify();
            });
            return;
        }
        // Store churn on large tables: rebuild at most 10 times per second so
        // watch bursts in a 10k-pod scope cannot take every frame.
        let large = self.table.read(cx).delegate().view.total > 2000;
        if !force && large && self.query_key.as_ref() == Some(&key) {
            const MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
            let since = self.last_rebuild.elapsed();
            if since < MIN_INTERVAL {
                if self.deferred.is_none() {
                    let wait = MIN_INTERVAL - since;
                    self.deferred = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(wait).await;
                        let _ = this.update(cx, |p, cx| {
                            p.deferred = None;
                            p.refresh(false, cx);
                        });
                    }));
                }
                return;
            }
        }
        self.last_rebuild = std::time::Instant::now();
        if fp != self.fingerprint {
            self.last_change_ms = self.store.last_write_ms();
        }
        self.fingerprint = fp;
        self.query_key = Some(key);

        let selected_key = {
            let t = self.table.read(cx);
            t.selected_row()
                .and_then(|ix| t.delegate().row(ix).map(|o| o.key.clone()))
        };

        let query = TableQuery {
            kind: self.kind,
            clusters: scope.clone(),
            namespace: self.namespace.clone(),
            text,
            tab: self.tab,
            sort,
            pin_problems: self.pin_problems,
            pinned: self.pinned.clone(),
        };
        let usage = if self.kind == Kind::Pod {
            self.store.pod_usage_map(&scope)
        } else {
            HashMap::new()
        };
        let node_usage = if self.kind == Kind::Node {
            self.store.node_usage_map(&scope)
        } else {
            HashMap::new()
        };
        let now = orrery_core::time::now_unix();
        let objects = list_page(&self.store, &scope, self.kind);
        let unserved = !self.state.read(cx).kind_served_in(self.pane, self.kind);
        let view = run_query(
            objects,
            &query,
            &CellContext {
                now,
                usage: &usage,
                node_usage: &node_usage,
            },
        );
        let pinned_count = view.pinned_count;
        let pinned = self.pinned.clone();
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.view = view;
            d.pinned = pinned;
            d.unserved = unserved;
            d.usage = usage;
            d.node_usage = node_usage;
            d.now = now;
            t.set_frozen_rows(pinned_count, cx);
            if let Some(ref sel) = selected_key {
                match t.delegate().view.rows.iter().position(|o| &o.key == sel) {
                    Some(new_ix) if t.selected_row() != Some(new_ix) => {
                        t.set_selected_row(new_ix, cx);
                    }
                    None => t.clear_selection(cx),
                    _ => {}
                }
            }
            cx.notify();
        });
        cx.notify();
    }

    fn export_csv(&self, cx: &App) -> (String, usize) {
        self.table.read(cx).delegate().to_csv(cx)
    }

    fn set_tab(&mut self, tab: StatusTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.refresh(true, cx);
    }

    fn render_scope(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (scope, all) = {
            let s = self.state.read(cx);
            (
                s.scope_in(self.pane),
                s.clusters
                    .iter()
                    .map(|c| (c.id.clone(), c.state))
                    .collect::<Vec<_>>(),
            )
        };
        let mut row = h_flex().flex_wrap().gap(px(8.)).child(
            div()
                .mr(px(4.))
                .text_size(px(12.5))
                .text_color(c(LABEL))
                .child("Scope"),
        );
        for id in &scope {
            let remove = id.clone();
            let info_state = all.iter().find(|(c, _)| c == id).map(|(_, s)| *s);
            let unusable = info_state.is_some_and(|s| !s.is_usable());
            row = row.child(
                h_flex()
                    .gap(px(6.))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded_full()
                    .bg(c(CONTROL_BG))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .child(cluster_dot(id, 8.))
                    .child(mono().text_size(px(12.)).child(id.to_string()))
                    .when(unusable, |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(c(WARNING))
                                .child(info_state.map(|s| s.label()).unwrap_or_default()),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("scope-x-{id}")))
                            .role(Role::Button)
                            .aria_label(format!("Remove cluster {id} from scope"))
                            .text_color(c(FAINT))
                            .cursor_pointer()
                            .hover(|s| s.text_color(c(TEXT)))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let pane = this.pane;
                                this.state
                                    .update(cx, |s, cx| s.toggle_cluster_in(pane, &remove, cx));
                            })),
                    ),
            );
        }
        let unselected: Vec<ClusterId> = all
            .iter()
            .filter(|(c, _)| !scope.contains(c))
            .map(|(c, _)| c.clone())
            .collect();
        if !unselected.is_empty() {
            let state = self.state.clone();
            let pane = self.pane;
            row = row.child(
                Popover::new("scope-add")
                    .trigger(
                        Button::new("scope-add-btn")
                            .ghost()
                            .accessibility_label("Add cluster to scope")
                            .aria_expanded(self.add_open)
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .border_1()
                            .border_dashed()
                            .border_color(c(CONTROL_BORDER))
                            .text_color(c(MUTED))
                            .text_size(px(13.))
                            .label("+ Add cluster"),
                    )
                    .open(self.add_open)
                    .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                        this.add_open = *open;
                        cx.notify();
                    }))
                    .p(px(6.))
                    .w(px(240.))
                    .content(move |_, _, cx| {
                        let s = state.read(cx);
                        let mut list = v_flex().gap(px(2.));
                        for id in s
                            .clusters
                            .iter()
                            .map(|c| c.id.clone())
                            .filter(|c| !s.selected_in(pane).contains(c))
                        {
                            let st = state.clone();
                            let add = id.clone();
                            list = list.child(
                                h_flex()
                                    .id(SharedString::from(format!("add-{id}")))
                                    .role(Role::Button)
                                    .aria_label(format!("Add cluster {id} to scope"))
                                    .gap(px(8.))
                                    .h(px(28.))
                                    .px(px(8.))
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c(SELECTED_BG)))
                                    .child(cluster_dot(&id, 8.))
                                    .child(mono().text_size(px(12.5)).child(id.to_string()))
                                    .on_click(move |_, _, cx| {
                                        st.update(cx, |s, cx| s.toggle_cluster_in(pane, &add, cx))
                                    }),
                            );
                        }
                        list
                    }),
            );
        }
        row = row.child(div().flex_1());
        if self.kind.namespaced() {
            row = row.child(self.render_namespace_picker(cx));
        }
        row.child(
            h_flex()
                .gap(px(8.))
                .h(px(32.))
                .w(px(300.))
                .px(px(12.))
                .rounded(px(8.))
                .border_1()
                .border_color(c(CONTROL_BORDER))
                .bg(c(SIDEBAR))
                .child(
                    Icon::new(IconName::Funnel)
                        .with_size(px(14.))
                        .text_color(c(LABEL)),
                )
                .child(
                    div()
                        .flex_1()
                        .font_family(MONO_FONT)
                        .text_size(px(12.5))
                        .child(
                            Input::new(&self.filter)
                                .appearance(false)
                                .small()
                                .cleanable(true),
                        ),
                ),
        )
    }

    fn render_namespace_picker(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = match &self.namespace {
            None => "All namespaces".to_string(),
            Some(ns) => ns.clone(),
        };
        let namespaces = self.table.read(cx).delegate().view.namespaces.clone();
        let current_ns = self.namespace.clone();
        let this = cx.entity();
        Popover::new("ns-picker")
            .trigger(
                Button::new("ns-picker-btn")
                    .ghost()
                    .accessibility_label(format!("Namespace filter: {label}"))
                    .aria_expanded(self.ns_open)
                    .h(px(32.))
                    .px(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .bg(c(CONTROL_BG))
                    .text_size(px(13.))
                    .label(format!("{label} ▾")),
            )
            .open(self.ns_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.ns_open = *open;
                cx.notify();
            }))
            .p(px(6.))
            .w(px(240.))
            .max_h(px(420.))
            .content(move |_, _, _| {
                let mut list = v_flex()
                    .id("ns-list")
                    .max_h(px(400.))
                    .overflow_y_scroll()
                    .gap(px(1.));
                let mut items: Vec<Option<String>> = vec![None];
                items.extend(namespaces.iter().cloned().map(Some));
                for ns in items {
                    let page = this.clone();
                    let label = ns.clone().unwrap_or_else(|| "All namespaces".into());
                    let selected = current_ns == ns;
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("ns-{label}")))
                            .role(Role::Button)
                            .aria_label(label.clone())
                            .aria_selected(selected)
                            .h(px(26.))
                            .px(px(8.))
                            .flex()
                            .items_center()
                            .rounded(px(6.))
                            .text_size(px(12.5))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(SELECTED_BG)))
                            .when(ns.is_some(), |d| d.font_family(MONO_FONT))
                            .child(label)
                            .on_click(move |_, _, cx| {
                                page.update(cx, |p, cx| {
                                    p.namespace = ns.clone();
                                    p.ns_open = false;
                                    p.refresh(true, cx);
                                })
                            }),
                    );
                }
                list
            })
    }

    fn render_tabs(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (counts, selected_key) = {
            let t = self.table.read(cx);
            let counts = t.delegate().view.tab_counts;
            let selected = t
                .selected_row()
                .and_then(|ix| t.delegate().row(ix).map(|o| o.key.clone()));
            (counts, selected)
        };
        debug_assert_eq!(StatusTab::ALL[1], StatusTab::Problems);
        let problem_count = counts[1];
        let mut row = h_flex()
            .id(("status-tabs", self.pane))
            .role(Role::TabList)
            .aria_label("Status filter")
            .items_center()
            .gap(px(22.))
            .border_b_1()
            .border_color(c(BORDER_SOFT));
        for (i, tab) in StatusTab::ALL.iter().enumerate() {
            let on = *tab == self.tab;
            let n = counts[i];
            let count_color = if *tab == StatusTab::Problems && n > 0 {
                DANGER_TEXT
            } else {
                LABEL
            };
            let t = *tab;
            let count_text = crate::pages::hub::fmt_count(n);
            row = row.child(
                h_flex()
                    .id(SharedString::from(format!("tab-{}", tab.label())))
                    .role(Role::Tab)
                    .aria_label(format!("{}, {count_text}", tab.label()))
                    .aria_selected(on)
                    .gap(px(6.))
                    .py(px(10.))
                    .px(px(2.))
                    .mb(px(-1.))
                    .border_b_2()
                    .border_color(if on { c(ACCENT) } else { transparent_black() })
                    .text_size(px(13.))
                    .text_color(c(if on { TEXT } else { MUTED }))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(TEXT)))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_tab(t, cx)))
                    .child(tab.label())
                    .child(div().text_color(c(count_color)).child(count_text)),
            );
        }

        let show_pin_problems =
            self.tab == StatusTab::All && (problem_count > 0 || self.pin_problems);
        if selected_key.is_some() || !self.pinned.is_empty() || show_pin_problems {
            let mut controls = h_flex().items_center().gap(px(8.)).pb(px(4.));
            if let Some(key) = selected_key {
                let is_pinned = self.pinned.contains(&key);
                let at_limit = !is_pinned && self.pinned.len() >= MAX_PINNED_ROWS;
                let tip = if is_pinned {
                    "Unpin selected row from the top of the table".to_string()
                } else if at_limit {
                    format!("At most {MAX_PINNED_ROWS} rows can be pinned at once")
                } else {
                    "Keep the selected row frozen at the top while scrolling".to_string()
                };
                controls = controls.child(
                    h_flex()
                        .id("pin-selected-row")
                        .role(Role::Button)
                        .aria_label(if is_pinned {
                            "Unpin selected row"
                        } else {
                            "Pin selected row"
                        })
                        .aria_description(tip.clone())
                        .gap(px(6.))
                        .h(px(24.))
                        .px(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(c(if is_pinned {
                            ACCENT
                        } else if at_limit {
                            BORDER_SOFT
                        } else {
                            CONTROL_BORDER
                        }))
                        .bg(c(if is_pinned { SELECTED_BG } else { CONTROL_BG }))
                        .text_size(px(12.))
                        .text_color(c(if is_pinned {
                            TEXT
                        } else if at_limit {
                            DISABLED
                        } else {
                            MUTED
                        }))
                        .when(!at_limit, |d| {
                            d.cursor_pointer()
                                .hover(|s| s.text_color(c(TEXT)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_pin(key.clone(), cx);
                                }))
                        })
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(if is_pinned { "Unpin row" } else { "Pin row" }),
                );
            }
            if !self.pinned.is_empty() {
                let n = self.pinned.len();
                controls = controls.child(
                    h_flex()
                        .id("clear-pinned-rows")
                        .role(Role::Button)
                        .aria_label(format!(
                            "Clear {n} pinned {}",
                            if n == 1 { "row" } else { "rows" }
                        ))
                        .gap(px(6.))
                        .h(px(24.))
                        .px(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(c(ACCENT))
                        .bg(c(SELECTED_BG))
                        .text_size(px(12.))
                        .text_color(c(TEXT))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(ACTIVE_ITEM_BG)))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_pins(cx)))
                        .tooltip(|window, cx| {
                            Tooltip::new("Unpin all manually pinned rows").build(window, cx)
                        })
                        .child(format!("{n} pinned"))
                        .child(div().text_color(c(MUTED)).child("×")),
                );
            }
            if show_pin_problems {
                let on = self.pin_problems;
                let label = if problem_count > 0 {
                    format!(
                        "Pin problems ({})",
                        crate::pages::hub::fmt_count(problem_count)
                    )
                } else {
                    "Pin problems".to_string()
                };
                let tip = format!(
                    "Group problem rows at the top and keep up to {MAX_PINNED_ROWS} pinned rows frozen while scrolling"
                );
                controls = controls.child(
                    h_flex()
                        .id("toggle-pin-problems")
                        .role(Role::Button)
                        .aria_label(label.clone())
                        .aria_toggled(if on {
                            accesskit::Toggled::True
                        } else {
                            accesskit::Toggled::False
                        })
                        .gap(px(6.))
                        .h(px(24.))
                        .px(px(9.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(c(if on { ACCENT } else { CONTROL_BORDER }))
                        .bg(c(if on { SELECTED_BG } else { CONTROL_BG }))
                        .text_size(px(12.))
                        .text_color(c(if on { TEXT } else { MUTED }))
                        .cursor_pointer()
                        .hover(|s| s.text_color(c(TEXT)))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_pin_problems(cx)))
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(
                            div()
                                .size(px(6.))
                                .rounded_full()
                                .bg(c(if problem_count > 0 { DANGER } else { LABEL })),
                        )
                        .child(label),
                );
            }
            row = row.child(div().flex_1()).child(controls);
        }
        row
    }

    /// For custom resources: one segment per kind of the same API group.
    fn render_kind_tabs(&mut self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let group = orrery_core::custom::group_of(self.kind)?;
        let kinds = self
            .state
            .read(cx)
            .custom_groups()
            .into_iter()
            .find(|(g, _)| *g == group)
            .map(|(_, k)| k)
            .unwrap_or_else(|| vec![self.kind]);
        let mut row = h_flex()
            .id(("kind-tabs", self.pane))
            .role(Role::TabList)
            .aria_label("Resource kinds")
            .flex_wrap()
            .gap(px(4.))
            .p(px(3.))
            .rounded(px(8.))
            .bg(c(CONTROL_BG))
            .border_1()
            .border_color(c(CONTROL_BORDER))
            .self_start();
        for k in kinds {
            let on = k == self.kind;
            row = row.child(
                div()
                    .id(SharedString::from(format!("kind-tab-{}", k.slug())))
                    .role(Role::Tab)
                    .aria_label(k.title())
                    .aria_selected(on)
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .text_size(px(12.5))
                    .cursor_pointer()
                    .bg(if on {
                        c(ACTIVE_ITEM_BG)
                    } else {
                        transparent_black()
                    })
                    .text_color(c(if on { TEXT } else { MUTED }))
                    .when(!on, |d| d.hover(|s| s.text_color(c(TEXT))))
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        let beside = e.modifiers().secondary(cx);
                        this.state
                            .update(cx, |s, cx| s.open(Page::Resources(k), beside, cx));
                    }))
                    .child(k.title()),
            );
        }
        Some(row)
    }

    fn render_footer(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (scope, unavailable, not_serving, usable) = {
            let s = self.state.read(cx);
            let scope = s.scope_in(self.pane);
            let unavailable = s.manager.unavailable(&scope);
            (
                scope,
                unavailable,
                s.not_serving_in(self.pane, self.kind),
                s.usable_scope_in(self.pane),
            )
        };
        let view = &self.table.read(cx).delegate().view;
        let shown = view.rows.len();
        let total = view.total;
        let kinds = self.kind.page_kinds();
        // Only connected clusters that serve this kind can still be loading.
        let syncing = usable
            .iter()
            .filter(|c| !not_serving.contains(c))
            .filter(|c| {
                kinds
                    .iter()
                    .any(|k| !self.store.status(c, *k).is_some_and(|b| b.synced))
            })
            .count();
        let errors: Vec<(String, String)> = scope
            .iter()
            .flat_map(|c| kinds.iter().map(move |k| (c, k)))
            .filter_map(|(c, k)| {
                self.store
                    .status(c, *k)
                    .and_then(|b| b.error)
                    .map(|e| (format!("{c}-{}", k.slug()), format!("{c}: {e}")))
            })
            .collect();
        let since = self.store.elapsed_ms().saturating_sub(self.last_change_ms) as f64 / 1000.0;
        let live = scope.len() - unavailable.len();
        let gauges = matches!(self.kind, Kind::Pod | Kind::Node);
        let legend = |w: f32, h: f32, col: u32, label: &'static str| {
            h_flex()
                .gap(px(6.))
                .child(div().w(px(w)).h(px(h)).rounded(px(h / 2.)).bg(c(col)))
                .child(label)
        };
        h_flex()
            .flex_wrap()
            .gap(px(18.))
            .text_size(px(12.))
            .text_color(c(LABEL))
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(div().size(px(6.)).rounded_full().bg(c(if live > 0 {
                        OK
                    } else {
                        NEUTRAL
                    })))
                    .child(format!(
                        "Watching live · {live} {}",
                        if live == 1 { "cluster" } else { "clusters" }
                    )),
            )
            .child(LiveRegion::new(
                ("resources-count", self.pane),
                format!(
                    "Showing {} of {}",
                    crate::pages::hub::fmt_count(shown),
                    crate::pages::hub::fmt_count(total)
                ),
            ))
            .when(self.last_change_ms > 0, |d| {
                d.child(format!("Last event {since:.1} s ago"))
            })
            .when(syncing > 0 && live > 0, |d| {
                d.child(
                    LiveRegion::new(
                        ("resources-syncing", self.pane),
                        format!("Loading {syncing}…"),
                    )
                    .text_color(c(INFO)),
                )
            })
            .when(!not_serving.is_empty(), |d| {
                let names = not_serving
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                d.child(
                    div()
                        .text_color(c(MUTED))
                        .child(format!("Not served by {names}")),
                )
            })
            .children(unavailable.iter().map(|(id, why)| {
                div()
                    .text_color(c(WARNING))
                    .child(format!("{id} not shown: {why}"))
            }))
            .children(errors.into_iter().map(|(key, e)| {
                LiveRegion::new(
                    SharedString::from(format!("resources-error-{}-{key}", self.pane)),
                    e,
                )
                .assertive()
                .text_color(c(DANGER_TEXT))
            }))
            .child(div().flex_1())
            .when(gauges, |d| {
                d.child(legend(18., 6., INFO, "usage"))
                    .child(legend(2., 12., REQUEST_TICK, "request"))
                    .child(legend(2., 12., LIMIT_TICK, "limit"))
                    .child(legend(18., 6., WARNING, "over request"))
                    .child(legend(18., 6., DANGER, "near limit"))
            })
    }
}

impl Render for ResourcesPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let n = self.state.read(cx).scope_in(self.pane).len();
        let title = format!(
            "{} across {} {}",
            self.kind.title(),
            n,
            if n == 1 { "cluster" } else { "clusters" }
        );
        v_flex()
            .size_full()
            .px(px(32.))
            .pt(px(24.))
            .pb(px(20.))
            .gap(px(16.))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_end()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(4.))
                            .child(div().text_size(px(12.5)).text_color(c(LABEL)).child(
                                match orrery_core::custom::group_of(self.kind) {
                                    Some(g) => format!(
                                        "{} / {}",
                                        self.kind.section().title(),
                                        orrery_core::custom::group_name(g)
                                    ),
                                    None => {
                                        format!(
                                            "{} / {}",
                                            self.kind.section().title(),
                                            self.kind.title()
                                        )
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(22.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(btn("table-copy-csv", "Copy CSV").h(px(30.)).on_click(
                                cx.listener(|this, _, window, cx| {
                                    let (csv, count) = this.export_csv(cx);
                                    let label = format!(
                                        "{} {} as CSV",
                                        crate::pages::hub::fmt_count(count),
                                        if count == 1 { "row" } else { "rows" }
                                    );
                                    crate::export::copy_text(csv, label, window, cx);
                                }),
                            ))
                            .child(btn("table-export-csv", "Export CSV").h(px(30.)).on_click(
                                cx.listener(|this, _, window, cx| {
                                    let (csv, count) = this.export_csv(cx);
                                    let name = format!(
                                        "{}.csv",
                                        orrery_core::export::sanitize_filename(this.kind.slug())
                                    );
                                    let label = format!(
                                        "{} {}",
                                        crate::pages::hub::fmt_count(count),
                                        if count == 1 { "row" } else { "rows" }
                                    );
                                    crate::export::save_text(name, label, csv, window, cx);
                                }),
                            )),
                    ),
            )
            .when_some(self.render_kind_tabs(cx), |d, tabs| d.child(tabs))
            .child(self.render_scope(cx))
            .child(self.render_tabs(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .border_1()
                    .border_color(c(BORDER))
                    .rounded(px(10.))
                    .overflow_hidden()
                    .bg(c(TABLE))
                    .capture_any_mouse_down(cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        this.press_beside = e.modifiers.secondary(cx);
                    }))
                    .capture_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        this.press_beside = false;
                        if e.keystroke.key == "enter"
                            && !e.keystroke.modifiers.alt
                            && !e.keystroke.modifiers.shift
                            && let Some(ix) = this.table.read(cx).selected_row()
                        {
                            let table = this.table.clone();
                            let beside = e.keystroke.modifiers.secondary(cx);
                            this.open_row(&table, ix, beside, cx);
                        }
                    }))
                    .child(DataTable::new(&self.table).bordered(false).stripe(false)),
            )
            .child(self.render_footer(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ResourceTable, column_key, header_bg_token, normalize_initial_sort, parse_multi_sort,
    };
    use crate::theme::{SELECTED_BG, SORT_SECONDARY_BG};
    use gpui_kit::SharedString;
    use gpui_kit::component::table::ColumnSort;
    use orrery_core::Kind;
    use orrery_core::view::ColumnId;

    #[test]
    fn normalize_initial_sort_follows_column_order_and_drops_unknowns() {
        let cols = [
            ColumnId::Cluster,
            ColumnId::Namespace,
            ColumnId::Name,
            ColumnId::Status,
        ];
        let restored = [
            (ColumnId::Status, true),
            (ColumnId::Restarts, false),
            (ColumnId::Cluster, false),
            (ColumnId::Status, false),
        ];
        assert_eq!(
            normalize_initial_sort(&cols, &restored),
            vec![(ColumnId::Cluster, false), (ColumnId::Status, true)]
        );
    }

    #[test]
    fn parse_multi_sort_preserves_priority_and_ignores_default_or_unknown() {
        let cols = [
            ColumnId::Cluster,
            ColumnId::Namespace,
            ColumnId::Status,
            ColumnId::Restarts,
        ];
        let input = [
            (column_key(ColumnId::Status), ColumnSort::Ascending),
            (column_key(ColumnId::Cluster), ColumnSort::Default),
            (SharedString::from("Unknown"), ColumnSort::Descending),
            (column_key(ColumnId::Restarts), ColumnSort::Descending),
            (column_key(ColumnId::Namespace), ColumnSort::Ascending),
        ];
        assert_eq!(
            parse_multi_sort(&cols, &input),
            vec![
                (ColumnId::Status, false),
                (ColumnId::Restarts, true),
                (ColumnId::Namespace, false),
            ]
        );
    }

    #[test]
    fn sorted_header_tint_distinguishes_primary_secondary_and_unsorted() {
        let mut table = ResourceTable::new(Kind::Pod, Vec::new(), Vec::new());
        table.sort = vec![(ColumnId::Status, false), (ColumnId::Restarts, true)];
        let status_ix = table
            .columns
            .iter()
            .position(|c| *c == ColumnId::Status)
            .unwrap();
        let restarts_ix = table
            .columns
            .iter()
            .position(|c| *c == ColumnId::Restarts)
            .unwrap();
        let name_ix = table
            .columns
            .iter()
            .position(|c| *c == ColumnId::Name)
            .unwrap();

        assert_eq!(
            header_bg_token(table.sort_priority(status_ix)),
            Some(SELECTED_BG)
        );
        assert_eq!(
            header_bg_token(table.sort_priority(restarts_ix)),
            Some(SORT_SECONDARY_BG)
        );
        assert_eq!(header_bg_token(table.sort_priority(name_ix)), None);
        assert_eq!(header_bg_token(table.sort_priority(999)), None);
    }
}
