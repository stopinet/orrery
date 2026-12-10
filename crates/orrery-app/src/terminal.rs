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

use std::ops::Range;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{self, CursorShape};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, h_flex, tooltip::Tooltip};
use gpui_kit::*;
use orrery_kube::{ShellEvent, ShellEvents, ShellSession};

use crate::theme::{CONTROL_BG, CONTROL_BORDER, MONO_FONT, MUTED, TABLE, TEXT, c};
use crate::widgets::btn;

use self::input::{Os, key_bytes, mouse_report, paste_bytes, platform_types};
use self::search::{
    Anchor, MAX_COUNTED, RECOUNT_EVERY, Search, anchor, follow, literal, most_scrolled, next_match,
    place_of, place_text,
};
use self::snapshot::{CURSOR, indexed_rgb, snapshot, unicode_width};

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
                    div()
                        .min_w(px(64.))
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child(place),
                )
                .child(
                    small(btn("find-up", "↑"))
                        .tooltip(|w, cx| Tooltip::new("Older (Enter)").build(w, cx))
                        .on_click(cx.listener(|t, _, _, cx| t.step(true, cx))),
                )
                .child(
                    small(btn("find-down", "↓"))
                        .tooltip(|w, cx| Tooltip::new("Newer (Shift+Enter)").build(w, cx))
                        .on_click(cx.listener(|t, _, _, cx| t.step(false, cx))),
                )
                .child(
                    small(btn("find-close", "✕"))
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

    /// Lays out what is on screen: shaped text and backgrounds in pixels.
    fn frame(&mut self, window: &mut Window, focused: bool) -> Frame {
        // The count, redone after output at most a few times a second.
        if let Some(search) = self.search.as_mut()
            && search.stale
            && search.counted.elapsed() >= RECOUNT_EVERY
        {
            search.stale = false;
            search.counted = std::time::Instant::now();
            // A query typed before its text came, or a match that went.
            if search.current.is_none()
                && let Some(regex) = search.regex.as_mut()
            {
                search.current = next_match(&self.term, regex, None, true);
            }
            search.place = match (search.regex.as_mut(), &search.current) {
                (Some(regex), Some(current)) => Some(place_of(&self.term, regex, current)),
                _ => None,
            };
        }
        // Matches on screen, to highlight.
        let (found, current) = match self.search.as_mut() {
            Some(Search {
                regex: Some(regex),
                current,
                ..
            }) => {
                let offset = self.term.grid().display_offset() as i32;
                let top = GridPoint::new(Line(-offset), Column(0));
                let bottom = GridPoint::new(
                    Line(self.size.rows as i32 - 1 - offset),
                    self.term.last_column(),
                );
                let found: Vec<Match> =
                    RegexIter::new(top, bottom, Direction::Right, &self.term, regex)
                        .take(MAX_COUNTED)
                        .collect();
                (found, current.clone())
            }
            _ => (Vec::new(), None),
        };
        let shot = snapshot(&self.term, focused, &found, current.as_ref());
        let cell = self.cell;
        let at = |row: usize, col: usize| {
            self.origin + point(cell.width * col as f32, cell.height * row as f32)
        };
        let rects = shot
            .rects
            .iter()
            .map(|r| {
                let bounds = Bounds::new(
                    at(r.row, r.col),
                    size(cell.width * r.cols as f32, cell.height),
                );
                (bounds, r.color)
            })
            .collect();
        let base = mono_font();
        let texts = shot
            .texts
            .into_iter()
            .map(|t| {
                let runs: Vec<TextRun> = t
                    .runs
                    .iter()
                    .map(|(len, style)| TextRun {
                        len: *len,
                        font: Font {
                            weight: if style.bold {
                                FontWeight::BOLD
                            } else {
                                FontWeight::NORMAL
                            },
                            style: if style.italic {
                                FontStyle::Italic
                            } else {
                                FontStyle::Normal
                            },
                            ..base.clone()
                        },
                        color: style.fg,
                        background_color: None,
                        underline: style.underline.then(|| UnderlineStyle {
                            thickness: px(1.),
                            color: Some(style.fg),
                            wavy: false,
                        }),
                        strikethrough: style.strike.then(|| StrikethroughStyle {
                            thickness: px(1.),
                            color: Some(style.fg),
                        }),
                    })
                    .collect();
                let width = cell.width * if t.wide { 2. } else { 1. };
                let line = window.text_system().shape_line(
                    t.text.into(),
                    px(FONT_SIZE),
                    &runs,
                    Some(width),
                );
                (at(t.row, t.col), line)
            })
            .collect();
        let cursor = shot.cursor.map(|cur| {
            let origin = at(cur.row, cur.col);
            let w = cell.width * if cur.wide { 2. } else { 1. };
            let bar = px(2.);
            let parts = match cur.shape {
                CursorShape::Beam => vec![Bounds::new(origin, size(bar, cell.height))],
                CursorShape::Underline => {
                    vec![Bounds::new(
                        origin + point(px(0.), cell.height - bar),
                        size(w, bar),
                    )]
                }
                // The block itself is drawn as the cell's background.
                CursorShape::Block | CursorShape::Hidden => Vec::new(),
                CursorShape::HollowBlock => {
                    let t = px(1.);
                    vec![
                        Bounds::new(origin, size(w, t)),
                        Bounds::new(origin + point(px(0.), cell.height - t), size(w, t)),
                        Bounds::new(origin, size(t, cell.height)),
                        Bounds::new(origin + point(w - t, px(0.)), size(t, cell.height)),
                    ]
                }
            };
            (parts, c(CURSOR))
        });
        // Text being composed, underlined over the cursor (only while
        // focused: typing goes elsewhere otherwise).
        let marked = self.marked.as_ref().filter(|_| focused).map(|text| {
            let fg = c(TEXT);
            let run = TextRun {
                len: text.len(),
                font: mono_font(),
                color: fg,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(fg),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let cells = text.chars().map(unicode_width).sum::<usize>();
            let bounds = self.cursor_bounds(0..cells);
            let line =
                window
                    .text_system()
                    .shape_line(text.clone().into(), px(FONT_SIZE), &[run], None);
            (bounds, line)
        });
        Frame {
            rects,
            texts,
            cursor,
            marked,
        }
    }
}

/// The terminal's font, without ligatures: `->` must stay two cells.
fn mono_font() -> Font {
    Font {
        features: FontFeatures::disable_ligatures(),
        ..font(MONO_FONT)
    }
}

fn size_of_cell(width: Pixels) -> Size<Pixels> {
    size(width, px(LINE_HEIGHT))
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

struct Frame {
    rects: Vec<(Bounds<Pixels>, Hsla)>,
    texts: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<(Vec<Bounds<Pixels>>, Hsla)>,
    marked: Option<(Bounds<Pixels>, ShapedLine)>,
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The platform's text input: typed characters, and what dead keys and input
/// methods compose. The terminal has no editable text of its own, so the only
/// text offered is what is being composed, at the cursor.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let (text, range) = utf16_slice(self.marked.as_deref()?, range);
        *adjusted = Some(range);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.as_deref().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_deref().map(|m| 0..utf16_len(m))
    }

    /// Composing ends with the text as it stands (a click while composing,
    /// on Linux and macOS): it is sent.
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.marked.take() {
            self.type_bytes(text.into_bytes());
            cx.notify();
        }
    }

    /// Typed or composed text, sent to the shell; an empty text only ends
    /// composing.
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        if !text.is_empty() {
            self.type_bytes(text.as_bytes().to_vec());
        }
        cx.notify();
    }

    /// What is being composed so far.
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = Some(text.to_string()).filter(|t| !t.is_empty());
        // Composing happens at the cursor, so it is shown.
        if self.marked.is_some() {
            self.term.scroll_display(Scroll::Bottom);
        }
        cx.notify();
    }

    /// Where the input method puts its window: at the cursor.
    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Roughly one column per UTF-16 unit of the composed text.
        let len = self.marked.as_deref().map_or(0, utf16_len);
        let before = range.start.min(len);
        Some(self.cursor_bounds(before..before + range.len()))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// The part of `s` in a UTF-16 range, clamped to `s` (a backwards range is
/// empty), and the range used.
fn utf16_slice(s: &str, range: Range<usize>) -> (String, Range<usize>) {
    let utf16: Vec<u16> = s.encode_utf16().collect();
    let end = range.end.min(utf16.len());
    let range = range.start.min(end)..end;
    (String::from_utf16_lossy(&utf16[range.clone()]), range)
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let input = this.clone();
        let focus = self.focus.clone();
        let focused = self.focus.is_focused(window);
        let bar = self.search_bar(cx);
        let screen = div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus)
            .size_full()
            .bg(c(TABLE))
            .cursor(CursorStyle::IBeam)
            .on_key_down(cx.listener(|t, e, w, cx| t.key_down(e, w, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|t, e, w, cx| t.mouse_down(e, w, cx)),
            )
            .on_mouse_move(cx.listener(|t, e, _, cx| t.mouse_move(e, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|t, e, w, cx| t.mouse_down(e, w, cx)),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|t, e, w, cx| t.mouse_down(e, w, cx)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|t, e, _, cx| t.mouse_up(e, cx)),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|t, e, _, cx| t.mouse_up(e, cx)),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|t, e, _, cx| t.mouse_up(e, cx)),
            )
            .on_scroll(cx.listener(|t, e, _, cx| t.scroll(e, cx)))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let text = window.text_system();
                        let id = text.resolve_font(&mono_font());
                        let width = text
                            .advance(id, px(FONT_SIZE), 'm')
                            .map(|a| a.width)
                            .unwrap_or(px(FONT_SIZE * 0.6));
                        this.update(cx, |t, cx| {
                            t.fit(bounds, size_of_cell(width), cx);
                            t.frame(window, focused)
                        })
                    },
                    move |bounds, frame: Frame, window, cx| {
                        // Typed text, dead keys and input methods.
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, input.clone()),
                            cx,
                        );
                        for (bounds, color) in frame.rects {
                            window.paint_quad(fill(bounds, color));
                        }
                        let line_height = px(LINE_HEIGHT);
                        for (origin, line) in frame.texts {
                            let _ =
                                line.paint(origin, line_height, TextAlign::Left, None, window, cx);
                        }
                        if let Some((parts, color)) = frame.cursor {
                            for bounds in parts {
                                window.paint_quad(fill(bounds, color));
                            }
                        }
                        if let Some((bounds, line)) = frame.marked {
                            window.paint_quad(fill(bounds, c(TABLE)));
                            let _ = line.paint(
                                bounds.origin,
                                px(LINE_HEIGHT),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }
                    },
                )
                .size_full(),
            );
        div().relative().size_full().child(screen).children(bar)
    }
}

mod input;
mod search;
mod snapshot;
#[cfg(test)]
mod tests;
