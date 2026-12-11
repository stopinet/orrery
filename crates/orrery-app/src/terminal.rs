//! A terminal view for a pod's shell, on `alacritty_terminal`.
//!
//! `alacritty_terminal` keeps the screen: it parses what the shell writes and
//! holds the grid, the scrollback and the modes the shell turned on. This view
//! draws that grid, turns keys into the bytes a terminal sends, and keeps the
//! shell's idea of the size in step with the view.
//!
//! Programs that ask for the mouse (vim, htop, tmux) get clicks, drags and
//! the wheel; with Shift held the mouse selects text as usual. Copy and paste: ctrl-shift-c / ctrl-shift-v
//! (cmd-c / cmd-v on macOS); shift-insert pastes too. Ctrl+Shift+F (⌘F)
//! finds text in the scrollback.
//!
//! Typed characters come through the platform's text input (gpui's input
//! handler), not as keys: that is where dead keys (´ then e is é), compose
//! sequences and input methods deliver what they make. What is still being
//! composed is drawn at the cursor until it is done. Keys that are not text
//! (Enter, arrows, Ctrl and Meta combinations) are turned into bytes here.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::search::RegexSearch;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{Sizable as _, h_flex, tooltip::Tooltip};
use gpui_kit::*;
use orrery_kube::{ShellEvent, ShellEvents, ShellSession};

use crate::theme::{CONTROL_BG, CONTROL_BORDER, MUTED, c};
use crate::widgets::btn;

use self::input::{Os, key_bytes, mouse_report, paste_bytes, platform_types};
use self::render::{ShapeKey, size_of_cell};
use self::search::{
    Anchor, Search, anchor, follow, literal, most_scrolled, next_match, place_of, place_text,
};
use self::snapshot::indexed_rgb;

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 18.;
/// Space between the view's edge and the grid.
const PADDING: f32 = 8.;
const SCROLLBACK: usize = 10_000;

/// Whether Option (Alt) is Meta: Alt+letter sends Escape and the letter
/// (readline's word moves, Emacs) rather than the character the keyboard
/// layout makes with it. Linux and Windows treat Alt as Meta; on macOS Option
/// types characters (`[`, `@` and `{` on German and other layouts), so it is
/// Meta only when asked: the Shell tab's switch, or `ORRERY_OPTION_AS_META=1`.
/// AltGr always types its character.
pub struct OptionAsMeta(pub bool);

impl Global for OptionAsMeta {}

/// The current choice: the switch if it was used, else the default.
pub fn option_as_meta(cx: &App) -> bool {
    cx.try_global::<OptionAsMeta>().map_or_else(
        || {
            default_option_as_meta(
                std::env::var("ORRERY_OPTION_AS_META").ok().as_deref(),
                cfg!(target_os = "macos"),
            )
        },
        |o| o.0,
    )
}

fn default_option_as_meta(env: Option<&str>, macos: bool) -> bool {
    match env.map(str::trim) {
        Some("1" | "true" | "yes") => true,
        Some("0" | "false" | "no") => false,
        _ => !macos,
    }
}

/// Opens the shell once the view knows its size in cells.
type Opener = Box<dyn FnOnce(u16, u16) -> (ShellSession, ShellEvents)>;

/// Collects what the terminal asks of its host while parsing.
#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<Event>>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct TerminalView {
    term: Term<Listener>,
    parser: ansi::Processor,
    events: Listener,
    size: GridSize,
    open: Option<Opener>,
    session: Option<ShellSession>,
    /// Set when the shell ended: why, when it was not a plain exit.
    ended: Option<Option<String>>,
    /// Whether the shell ever wrote anything.
    had_output: bool,
    focus: FocusHandle,
    /// Where the grid was last drawn, and one cell's size, for the mouse.
    origin: Point<Pixels>,
    cell: Size<Pixels>,
    selecting: bool,
    /// The button a program was told is down, while it asks for the mouse.
    mouse_button: Option<u8>,
    /// The last cell reported to it (motion is reported once per cell).
    mouse_cell: Option<(usize, usize)>,
    /// Finding text in the scrollback, while the find bar is open.
    search: Option<Search>,
    /// What a dead key or input method is still composing, drawn at the
    /// cursor; sent once composed.
    marked: Option<String>,
    /// Wheel movement not yet a whole line.
    scroll_rest: Pixels,
    /// Per-frame cache of shaped terminal lines so unchanged rows skip text
    /// shaping; invalidated whenever cell metrics or display scale change.
    shaped_cache: HashMap<ShapeKey, Arc<ShapedLine>>,
    shaped_metrics: (Size<Pixels>, u32),
    _reader: Option<Task<()>>,
}

impl TerminalView {
    /// A terminal whose shell `open` starts on the first layout, sized to it.
    pub fn new(
        open: impl FnOnce(u16, u16) -> (ShellSession, ShellEvents) + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        let size = GridSize { cols: 80, rows: 24 };
        let events = Listener::default();
        let config = Config {
            scrolling_history: SCROLLBACK,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &size, events.clone()),
            parser: ansi::Processor::new(),
            events,
            size,
            open: Some(Box::new(open)),
            session: None,
            ended: None,
            had_output: false,
            focus: cx.focus_handle(),
            origin: Point::default(),
            cell: size_of_cell(px(8.)),
            selecting: false,
            mouse_button: None,
            mouse_cell: None,
            marked: None,
            search: None,
            scroll_rest: px(0.),
            shaped_cache: HashMap::new(),
            shaped_metrics: (size_of_cell(px(8.)), 1.0_f32.to_bits()),
            _reader: None,
        }
    }

    /// `Some` once the shell ended, holding why when it was not a plain exit.
    pub fn ended(&self) -> Option<Option<&str>> {
        self.ended.as_ref().map(|e| e.as_deref())
    }

    /// Whether the shell ever wrote anything (a shell that could not start
    /// never does).
    pub fn had_output(&self) -> bool {
        self.had_output
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Fits the grid to `bounds`, opening the shell on the first call.
    fn fit(&mut self, bounds: Bounds<Pixels>, cell: Size<Pixels>, cx: &mut Context<Self>) {
        self.origin = bounds.origin + point(px(PADDING), px(PADDING));
        self.cell = cell;
        let inner = bounds.size - size(px(2. * PADDING), px(2. * PADDING));
        let size = GridSize {
            cols: ((inner.width / cell.width).floor() as usize).clamp(2, u16::MAX as usize),
            rows: ((inner.height / cell.height).floor() as usize).clamp(1, u16::MAX as usize),
        };
        if size != self.size {
            self.size = size;
            let before = self.search_anchor();
            self.term.resize(size);
            // Lines rewrap: the match is looked for near where it was.
            self.recheck_search(before.map(Anchor::lost), 0);
            if let Some(session) = &self.session {
                session.resize(size.cols as u16, size.rows as u16);
            }
        }
        if let Some(open) = self.open.take() {
            let (session, events) = open(size.cols as u16, size.rows as u16);
            self.session = Some(session);
            self._reader = Some(cx.spawn(async move |this, cx| read(this, events, cx).await));
        }
    }

    /// Feeds what the shell wrote to the terminal and answers its requests.
    fn output(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.had_output |= !bytes.is_empty();
        let before = self.search_anchor();
        self.parser.advance(&mut self.term, bytes);
        self.recheck_search(before, most_scrolled(bytes, self.size.cols));
        let events = std::mem::take(&mut *self.events.0.lock().unwrap());
        for event in events {
            match event {
                Event::PtyWrite(text) => self.send(text.into_bytes()),
                Event::ColorRequest(index, reply) => {
                    let rgb = indexed_rgb(self.term.colors(), index);
                    self.send(reply(rgb).into_bytes());
                }
                Event::TextAreaSizeRequest(reply) => {
                    let size = WindowSize {
                        num_lines: self.size.rows as u16,
                        num_cols: self.size.cols as u16,
                        cell_width: f32::from(self.cell.width) as u16,
                        cell_height: f32::from(self.cell.height) as u16,
                    };
                    self.send(reply(size).into_bytes());
                }
                // OSC 52 copy (vim, tmux). Reading the clipboard is never
                // offered to the container, and oversized payloads are dropped.
                Event::ClipboardStore(_, text) => {
                    const MAX_OSC52_BYTES: usize = 64 * 1024;
                    if text.len() <= MAX_OSC52_BYTES {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    } else {
                        tracing::warn!(
                            target: "orrery::shell",
                            bytes = text.len(),
                            "ignoring oversized OSC 52 clipboard write"
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn send(&self, bytes: Vec<u8>) {
        if let Some(session) = &self.session
            && self.ended.is_none()
        {
            session.write(bytes);
        }
    }

    /// Sends typed bytes, back at the bottom of the scrollback.
    fn type_bytes(&mut self, bytes: Vec<u8>) {
        self.term.scroll_display(Scroll::Bottom);
        self.term.selection = None;
        self.send(bytes);
    }

    fn copy(&self, cx: &mut Context<Self>) {
        if let Some(text) = self.term.selection_to_string().filter(|t| !t.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
            let bytes = paste_bytes(&text, *self.term.mode());
            self.type_bytes(bytes);
        }
    }

    fn key_down(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &e.keystroke;
        let m = ks.modifiers;
        let find = if cfg!(target_os = "macos") {
            m.platform && !m.control && ks.key == "f"
        } else {
            m.control && m.shift && ks.key == "f"
        };
        if find {
            self.open_search(window, cx);
            cx.stop_propagation();
            return;
        }
        #[cfg(target_os = "macos")]
        let (copy, paste) = (
            m.platform && !m.control && ks.key == "c",
            m.platform && !m.control && ks.key == "v",
        );
        #[cfg(not(target_os = "macos"))]
        let (copy, paste) = (
            m.control && m.shift && ks.key == "c",
            (m.control && m.shift && ks.key == "v") || (m.shift && ks.key == "insert"),
        );
        let meta = option_as_meta(cx);
        if copy {
            self.copy(cx);
        } else if paste {
            self.paste(cx);
        } else if platform_types(ks, meta, Os::CURRENT) {
            // The text comes through the input handler (once: Windows sends
            // it as a character message whatever is done with the key).
            return;
        } else if let Some(bytes) = key_bytes(ks, *self.term.mode(), meta) {
            self.type_bytes(bytes);
        } else {
            // Not for the shell: app shortcuts (cmd-… on macOS) still work.
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Opens the find bar (or focuses it).
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in scrollback"));
            let sub = cx.subscribe_in(&input, window, |t, _, ev: &InputEvent, _, cx| match ev {
                InputEvent::Change => t.find(cx),
                // Enter goes back (up), as the search starts at the bottom.
                InputEvent::PressEnter { shift, .. } => t.step(!shift, cx),
                _ => {}
            });
            self.search = Some(Search {
                input,
                regex: None,
                current: None,
                place: None,
                stale: false,
                counted: std::time::Instant::now(),
                _sub: sub,
            });
        }
        if let Some(search) = &self.search {
            search.input.update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Finds the query anew, from the bottom up.
    fn find(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let query = search.input.read(cx).value();
        search.regex = (!query.is_empty())
            .then(|| RegexSearch::new(&literal(&query)).ok())
            .flatten();
        search.current = search
            .regex
            .as_mut()
            .and_then(|r| next_match(&self.term, r, None, true));
        self.reveal();
        cx.notify();
    }

    /// The next match up (older) or down.
    fn step(&mut self, up: bool, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let Some(regex) = search.regex.as_mut() else {
            return;
        };
        // Without a match shown (none yet when the query was typed), from
        // the bottom.
        search.current = next_match(&self.term, regex, search.current.as_ref(), up);
        self.reveal();
        cx.notify();
    }

    /// What finds the match shown again after the grid changes.
    fn search_anchor(&self) -> Option<Anchor> {
        let current = self.search.as_ref()?.current.as_ref()?;
        Some(anchor(&self.term, current))
    }

    /// After output or a resize: the text moved under the match shown, so it
    /// is followed to where it went (or the nearest match taken), and the
    /// count is redone soon.
    fn recheck_search(&mut self, before: Option<Anchor>, most_scrolled: usize) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        search.stale = true;
        let (Some(regex), Some(current), Some(before)) =
            (search.regex.as_mut(), search.current.clone(), before)
        else {
            return;
        };
        search.current = follow(
            &self.term,
            regex,
            &current,
            &before,
            most_scrolled,
            SCROLLBACK,
        );
    }

    /// Scrolls the match shown into view and counts the matches.
    fn reveal(&mut self) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        search.place = None;
        let (Some(regex), Some(current)) = (search.regex.as_mut(), search.current.clone()) else {
            return;
        };
        self.term.scroll_to_point(*current.start());
        search.place = Some(place_of(&self.term, regex, &current));
        search.stale = false;
        search.counted = std::time::Instant::now();
    }

    /// The find bar: the query, where the match shown is among all, and
    /// up, down and close.
    fn search_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let search = self.search.as_ref()?;
        let has_query = !search.input.read(cx).value().is_empty();
        let place = place_text(search.place, has_query);
        let small = |b: Stateful<Div>| b.h(px(24.)).px(px(8.)).text_size(px(12.));
        Some(
            h_flex()
                .absolute()
                .top(px(6.))
                .right(px(14.))
                // In a narrow pane the query box gives way first, and what
                // still does not fit is cut (Esc closes the bar).
                .max_w(relative(0.9))
                .overflow_hidden()
                .gap(px(6.))
                .p(px(6.))
                .rounded(px(6.))
                .border_1()
                .border_color(c(CONTROL_BORDER))
                .bg(c(CONTROL_BG))
                // Clicks on the bar are not the terminal's (or its program's).
                .occlude()
                .on_key_down(cx.listener(|t, e: &KeyDownEvent, w, cx| {
                    if e.keystroke.key == "escape" {
                        t.close_search(w, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(60.))
                        .w(px(220.))
                        .child(Input::new(&search.input).small()),
                )
                .child(
                    LiveRegion::new(("term-find-status", cx.entity_id()), place)
                        .min_w(px(64.))
                        .text_size(px(12.))
                        .text_color(c(MUTED)),
                )
                .child(
                    small(btn("find-up", "↑"))
                        .aria_label("Older match")
                        .aria_keyshortcuts("Enter")
                        .tooltip(|w, cx| Tooltip::new("Older (Enter)").build(w, cx))
                        .on_click(cx.listener(|t, _, _, cx| t.step(true, cx))),
                )
                .child(
                    small(btn("find-down", "↓"))
                        .aria_label("Newer match")
                        .aria_keyshortcuts("Shift+Enter")
                        .tooltip(|w, cx| Tooltip::new("Newer (Shift+Enter)").build(w, cx))
                        .on_click(cx.listener(|t, _, _, cx| t.step(false, cx))),
                )
                .child(
                    small(btn("find-close", "✕"))
                        .aria_label("Close search")
                        .aria_keyshortcuts("Escape")
                        .tooltip(|w, cx| Tooltip::new("Close (Esc)").build(w, cx))
                        .on_click(cx.listener(|t, _, w, cx| t.close_search(w, cx))),
                )
                .into_any_element(),
        )
    }

    /// The cursor's cell on screen (row, column), following the scrollback.
    fn cursor_cell(&self) -> (usize, usize) {
        let point = self.term.grid().cursor.point;
        let offset = self.term.grid().display_offset() as i32;
        let row = (point.line.0 + offset).clamp(0, self.size.rows as i32 - 1) as usize;
        (row, point.column.0)
    }

    /// The window bounds of `cells` cells from the cursor on.
    fn cursor_bounds(&self, cells: Range<usize>) -> Bounds<Pixels> {
        let (row, col) = self.cursor_cell();
        let origin = self.origin
            + point(
                self.cell.width * (col + cells.start) as f32,
                self.cell.height * row as f32,
            );
        let width = self.cell.width * cells.len().max(1) as f32;
        Bounds::new(origin, size(width, self.cell.height))
    }

    /// The grid cell under a window position, clamped to the grid.
    fn grid_point(&self, at: Point<Pixels>) -> (GridPoint, Side) {
        let x = (at.x - self.origin.x) / self.cell.width;
        let y = (at.y - self.origin.y) / self.cell.height;
        let col = (x.max(0.) as usize).min(self.size.cols - 1);
        let row = (y.max(0.) as usize).min(self.size.rows - 1);
        let side = if x.fract() > 0.5 {
            Side::Right
        } else {
            Side::Left
        };
        let offset = self.term.grid().display_offset() as i32;
        (GridPoint::new(Line(row as i32 - offset), Column(col)), side)
    }

    /// The cell under a window position on screen (column, row), clamped.
    fn screen_cell(&self, at: Point<Pixels>) -> (usize, usize) {
        let x = (at.x - self.origin.x) / self.cell.width;
        let y = (at.y - self.origin.y) / self.cell.height;
        (
            (x.max(0.) as usize).min(self.size.cols - 1),
            (y.max(0.) as usize).min(self.size.rows - 1),
        )
    }

    /// Whether mouse events go to the program: it asked, and Shift is not
    /// held (Shift selects text anyway).
    fn reports_mouse(&self, modifiers: Modifiers) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE) && !modifiers.shift
    }

    fn report(&self, code: u8, cell: (usize, usize), pressed: bool, modifiers: Modifiers) {
        if let Some(bytes) = mouse_report(*self.term.mode(), code, cell, pressed, modifiers) {
            self.send(bytes);
        }
    }

    fn mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.reports_mouse(e.modifiers) {
            let code = match e.button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                _ => return,
            };
            let cell = self.screen_cell(e.position);
            self.report(code, cell, true, e.modifiers);
            self.mouse_button = Some(code);
            self.mouse_cell = Some(cell);
            return;
        }
        if e.button != MouseButton::Left {
            return;
        }
        let (at, side) = self.grid_point(e.position);
        let ty = match e.click_count {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.selection = Some(Selection::new(ty, at, side));
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        // A button released outside the terminal: its release is sent now.
        if e.pressed_button.is_none()
            && let Some(code) = self.mouse_button.take()
        {
            let cell = self.screen_cell(e.position);
            self.report(code, cell, false, e.modifiers);
        }
        if self.reports_mouse(e.modifiers) {
            let mode = *self.term.mode();
            let cell = self.screen_cell(e.position);
            // Drags when the program asked for them, any motion when it
            // asked for that; once per cell.
            let button = self.mouse_button;
            let wanted = mode.contains(TermMode::MOUSE_MOTION)
                || (mode.contains(TermMode::MOUSE_DRAG) && button.is_some());
            if wanted && self.mouse_cell != Some(cell) {
                // Motion is the button (3: none) plus 32.
                self.report(button.unwrap_or(3) + 32, cell, true, e.modifiers);
                self.mouse_cell = Some(cell);
            }
            return;
        }
        if !self.selecting || e.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let (at, side) = self.grid_point(e.position);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(at, side);
            cx.notify();
        }
    }

    fn mouse_up(&mut self, e: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(code) = self.mouse_button.take() {
            let cell = self.screen_cell(e.position);
            self.report(code, cell, false, e.modifiers);
            return;
        }
        self.selecting = false;
        // A click without a drag selects nothing.
        if self.term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            self.term.selection = None;
            cx.notify();
        }
    }

    fn scroll(&mut self, e: &ScrollEvent, cx: &mut Context<Self>) {
        self.scroll_rest += e.delta.pixel_delta(self.cell.height).y;
        let lines = (self.scroll_rest / self.cell.height).trunc() as i32;
        if lines == 0 {
            return;
        }
        self.scroll_rest -= self.cell.height * lines as f32;
        let mode = *self.term.mode();
        if self.reports_mouse(e.modifiers) {
            // Wheel up is button 64, down 65; a press for each line.
            let code = if lines > 0 { 64 } else { 65 };
            let cell = self.screen_cell(e.position);
            for _ in 0..lines.unsigned_abs() {
                self.report(code, cell, true, e.modifiers);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Full-screen programs (less, vim) scroll by arrow keys.
            let key = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1b[A",
                (false, true) => "\x1bOB",
                (false, false) => "\x1b[B",
            };
            self.send(key.repeat(lines.unsigned_abs() as usize).into_bytes());
        } else {
            self.term.scroll_display(Scroll::Delta(lines));
        }
        cx.notify();
    }
}

/// Pulls the shell's output into the view, a batch per wake-up.
async fn read(this: WeakEntity<TerminalView>, mut events: ShellEvents, cx: &mut AsyncApp) {
    while let Some(first) = events.recv().await {
        let mut batch = vec![first];
        while let Ok(more) = events.try_recv() {
            batch.push(more);
        }
        let alive = this.update(cx, |t, cx| {
            for event in batch {
                match event {
                    ShellEvent::Output(bytes) => t.output(&bytes, cx),
                    ShellEvent::Ended(why) => t.ended = Some(why),
                }
            }
            cx.notify();
        });
        if alive.is_err() {
            break;
        }
    }
}

mod input;
mod render;
mod search;
mod snapshot;
#[cfg(test)]
mod tests;
