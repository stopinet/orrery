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
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{self, Color, CursorShape, NamedColor, Rgb};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Sizable as _, h_flex, tooltip::Tooltip};
use gpui_kit::*;
use orrery_kube::{ShellEvent, ShellEvents, ShellSession};

use crate::theme::{CONTROL_BG, CONTROL_BORDER, MONO_FONT, MUTED, TABLE, TEXT, c};
use crate::widgets::btn;

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 18.;
/// Space between the view's edge and the grid.
const PADDING: f32 = 8.;
const SCROLLBACK: usize = 10_000;

/// The 16 ANSI colours, muted to sit on the app's dark background.
const ANSI: [u32; 16] = [
    0x2A313B, 0xC2645D, 0x7FB37F, 0xC4A35A, 0x5B8FD0, 0xA88BC9, 0x5FB3B3, 0xC9D1D9, // normal
    0x6E7681, 0xDB9A94, 0x9CD19C, 0xD6BD80, 0x8DAFD8, 0xC3A9E0, 0x7FCFCF, 0xF0F3F6, // bright
];
const CURSOR: u32 = 0xC9D1D9;
const SELECTION: u32 = 0x2D4A70;
/// Found text, and the match shown.
const FOUND: u32 = 0x5A4A1E;
const FOUND_CURRENT: u32 = 0xD29922;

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

/// Matches counted at most (and highlighted on screen at most).
const MAX_COUNTED: usize = 1000;
/// How often the count is redone while output arrives.
const RECOUNT_EVERY: std::time::Duration = std::time::Duration::from_millis(300);

struct Search {
    input: Entity<InputState>,
    /// The query as a search; `None` while empty.
    regex: Option<RegexSearch>,
    /// The match shown.
    current: Option<Match>,
    /// Its place among all matches (1-based; 0 past [`MAX_COUNTED`]), and
    /// how many there are.
    place: Option<(usize, usize)>,
    /// Output arrived since `place` was counted, at `counted`.
    stale: bool,
    counted: std::time::Instant,
    _sub: Subscription,
}

/// The match after `current` going up (older) or down, wrapping around; the
/// last one in the scrollback without a current one.
fn next_match<T>(
    term: &Term<T>,
    regex: &mut RegexSearch,
    current: Option<&Match>,
    up: bool,
) -> Option<Match> {
    match (current, up) {
        (None, _) => {
            let bottom = GridPoint::new(term.bottommost_line(), term.last_column());
            term.search_next(regex, bottom, Direction::Left, Side::Right, None)
        }
        (Some(m), true) => {
            let origin = m.start().sub(term, Boundary::None, 1);
            term.search_next(regex, origin, Direction::Left, Side::Right, None)
        }
        (Some(m), false) => {
            let origin = m.end().add(term, Boundary::None, 1);
            term.search_next(regex, origin, Direction::Right, Side::Left, None)
        }
    }
}

/// What the find bar says of the match shown.
fn place_text(place: Option<(usize, usize)>, has_query: bool) -> String {
    match (place, has_query) {
        (_, false) => String::new(),
        (None, true) => "No matches".into(),
        // Past the first matches counted: only how many there are.
        (Some((0, n)), true) if n >= MAX_COUNTED => format!("{n}+ matches"),
        // Not among them (moved by output, until it is followed again).
        (Some((0, n)), true) => format!("{n} matches"),
        (Some((i, n)), true) if n >= MAX_COUNTED => format!("{i} of {n}+"),
        (Some((i, n)), true) => format!("{i} of {n}"),
    }
}

/// How many lines `bytes` can scroll at most: a line feed each, or a line
/// filled and wrapped.
fn most_scrolled(bytes: &[u8], cols: usize) -> usize {
    let feeds = bytes
        .iter()
        .filter(|b| matches!(b, b'\n' | 0x0b | 0x0c))
        .count();
    feeds + bytes.len() / cols.max(1) + 1
}

/// What the grid looked like around the match shown, before it changed.
#[derive(Clone, Debug)]
struct Anchor {
    /// Lines of scrollback then.
    history: usize,
    /// The text of the match's first line; `None` once it cannot be told
    /// (the lines rewrapped).
    line: Option<String>,
}

impl Anchor {
    fn lost(self) -> Self {
        Self { line: None, ..self }
    }
}

fn anchor<T>(term: &Term<T>, current: &Match) -> Anchor {
    Anchor {
        history: term.grid().history_size(),
        line: line_text(term, current.start().line),
    }
}

/// A line's characters, or `None` when it is not in the grid.
fn line_text<T>(term: &Term<T>, line: Line) -> Option<String> {
    if line < term.topmost_line() || line > term.bottommost_line() {
        return None;
    }
    let row = &term.grid()[line];
    Some((0..term.columns()).map(|c| row[Column(c)].c).collect())
}

/// Where match `current` went after the grid changed from `before`: moved up
/// by the lines that scrolled into the scrollback (at most `most_scrolled`
/// once the scrollback holds its `limit`, as it then stops counting them),
/// while its line and text are still there; else the nearest match above
/// where it was.
fn follow<T>(
    term: &Term<T>,
    regex: &mut RegexSearch,
    current: &Match,
    before: &Anchor,
    most_scrolled: usize,
    limit: usize,
) -> Option<Match> {
    let history = term.grid().history_size();
    let at_least = history.saturating_sub(before.history);
    // Below the limit, the scrollback grew by exactly the lines scrolled.
    let at_most = if history < limit {
        at_least
    } else {
        at_least.max(most_scrolled)
    };
    let shifted = |by: usize| {
        let by = by as i32;
        let (s, e) = (*current.start(), *current.end());
        GridPoint::new(s.line - by, s.column)..=GridPoint::new(e.line - by, e.column)
    };
    if let Some(text) = &before.line {
        for by in at_least..=at_most {
            let m = shifted(by);
            if m.start().line < term.topmost_line() {
                break;
            }
            if line_text(term, m.start().line).as_ref() != Some(text) {
                continue;
            }
            if term
                .regex_search_right(regex, *m.start(), *m.end())
                .as_ref()
                == Some(&m)
            {
                return Some(m);
            }
        }
    }
    // Lost: the nearest match above where it was, kept inside the grid.
    let start = shifted(at_least).start().to_owned();
    let line = start
        .line
        .clamp(term.topmost_line(), term.bottommost_line());
    let column = start.column.min(term.last_column());
    let from = GridPoint::new(line, column);
    term.search_next(regex, from, Direction::Left, Side::Right, None)
}

/// Where `current` is among all matches, top first (1-based; 0 when it is
/// not among the first [`MAX_COUNTED`]), and how many there are (at most
/// that many).
fn place_of<T>(term: &Term<T>, regex: &mut RegexSearch, current: &Match) -> (usize, usize) {
    let top = GridPoint::new(term.topmost_line(), Column(0));
    let bottom = GridPoint::new(term.bottommost_line(), term.last_column());
    let mut total = 0;
    let mut index = 0;
    for m in RegexIter::new(top, bottom, Direction::Right, term, regex).take(MAX_COUNTED) {
        total += 1;
        if &m == current {
            index = total;
        }
    }
    (index, total)
}

/// `text` as a regular expression that matches it literally.
fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\.+*?()|[]{}^$".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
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

// --- What is on screen, independent of pixels (tested) ---

#[derive(Clone, Copy, Debug, PartialEq)]
struct Style {
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

/// A background differing from the terminal's, `cols` cells wide.
#[derive(Debug, PartialEq)]
struct Rect {
    row: usize,
    col: usize,
    cols: usize,
    color: Hsla,
}

/// Text from `col` on, one cell per character (two when `wide`).
#[derive(Debug, PartialEq)]
struct Text {
    row: usize,
    col: usize,
    wide: bool,
    text: String,
    /// Byte lengths and styles, covering `text`.
    runs: Vec<(usize, Style)>,
}

#[derive(Debug, PartialEq)]
struct Cursor {
    row: usize,
    col: usize,
    wide: bool,
    shape: CursorShape,
}

#[derive(Debug, Default)]
struct Snapshot {
    rects: Vec<Rect>,
    texts: Vec<Text>,
    cursor: Option<Cursor>,
}

/// The visible screen as backgrounds, text runs and a cursor, in cells.
fn snapshot<T: EventListener>(
    term: &Term<T>,
    focused: bool,
    found: &[Match],
    current: Option<&Match>,
) -> Snapshot {
    let content = term.renderable_content();
    let colors = content.colors;
    let offset = content.display_offset as i32;
    let default_bg = resolve(colors, Color::Named(NamedColor::Background));
    let cursor_point = content.cursor.point;
    let cursor_shape = match content.cursor.shape {
        CursorShape::Hidden => None,
        _ if !focused => Some(CursorShape::HollowBlock),
        shape => Some(shape),
    };
    let mut shot = Snapshot::default();
    // Matches come in screen order, as cells do: the first not yet passed.
    let mut next_found = 0;
    for item in content.display_iter {
        let cell = item.cell;
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let row = (item.point.line.0 + offset) as usize;
        let col = item.point.column.0;
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let flags = cell.flags;

        let mut fg = cell.fg;
        if flags.contains(Flags::BOLD)
            && let Color::Named(n) = fg
            && (n as usize) < 8
        {
            fg = Color::Named(n.to_bright());
        }
        let mut fg = resolve(colors, fg);
        let mut bg = resolve(colors, cell.bg);
        if flags.contains(Flags::DIM) {
            fg = dim(fg);
        }
        if flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        let selected = content
            .selection
            .is_some_and(|s| s.contains_cell(&item, cursor_point, content.cursor.shape));
        while found.get(next_found).is_some_and(|m| *m.end() < item.point) {
            next_found += 1;
        }
        if selected {
            bg = c(SELECTION);
        } else if current.is_some_and(|m| m.contains(&item.point)) {
            fg = default_bg;
            bg = c(FOUND_CURRENT);
        } else if found
            .get(next_found)
            .is_some_and(|m| m.contains(&item.point))
        {
            bg = c(FOUND);
        }
        let is_cursor = item.point == cursor_point;
        if is_cursor && cursor_shape == Some(CursorShape::Block) {
            let cursor = colors[NamedColor::Cursor].map_or(c(CURSOR), hsla_of);
            fg = default_bg;
            bg = cursor;
        }
        if is_cursor && let Some(shape) = cursor_shape {
            shot.cursor = Some(Cursor {
                row,
                col,
                wide,
                shape,
            });
        }
        if flags.contains(Flags::HIDDEN) {
            fg = bg;
        }

        let cols = if wide { 2 } else { 1 };
        if bg != default_bg {
            match shot.rects.last_mut() {
                Some(r) if r.row == row && r.col + r.cols == col && r.color == bg => r.cols += cols,
                _ => shot.rects.push(Rect {
                    row,
                    col,
                    cols,
                    color: bg,
                }),
            }
        }

        let style = Style {
            fg,
            bold: flags.contains(Flags::BOLD),
            italic: flags.contains(Flags::ITALIC),
            underline: flags.intersects(Flags::ALL_UNDERLINES),
            strike: flags.contains(Flags::STRIKEOUT),
        };
        let ch = cell.c;
        if (ch == ' ' || ch == '\0') && !style.underline && !style.strike {
            continue;
        }
        let mut text = String::new();
        text.push(if ch == '\0' { ' ' } else { ch });
        if let Some(extra) = cell.zerowidth() {
            text.extend(extra);
        }
        match shot.texts.last_mut() {
            Some(t) if !wide && !t.wide && t.row == row && t.col + t.cells() == col => {
                t.text.push_str(&text);
                match t.runs.last_mut() {
                    Some((len, s)) if *s == style => *len += text.len(),
                    _ => t.runs.push((text.len(), style)),
                }
            }
            _ => shot.texts.push(Text {
                row,
                col,
                wide,
                runs: vec![(text.len(), style)],
                text,
            }),
        }
    }
    shot
}

impl Text {
    /// Cells covered (zero-width marks share their base's cell).
    fn cells(&self) -> usize {
        let base = self.text.chars().filter(|c| unicode_width(*c) > 0).count();
        if self.wide { 2 * base } else { base }
    }
}

/// Whether a character takes a cell of its own (combining marks do not).
fn unicode_width(c: char) -> usize {
    // Zero-width characters are stored apart (`zerowidth()`) and only ever
    // follow their base here, so only these need excluding.
    match c {
        '\u{0300}'..='\u{036F}' | '\u{200B}'..='\u{200F}' | '\u{FE00}'..='\u{FE0F}' => 0,
        _ => 1,
    }
}

fn hsla_of(rgb: Rgb) -> Hsla {
    c(((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32)
}

fn dim(color: Hsla) -> Hsla {
    Hsla {
        l: color.l * 0.66,
        ..color
    }
}

/// A colour as drawn: the shell's overrides (OSC 4/10/11) first, else ours.
fn resolve(colors: &Colors, color: Color) -> Hsla {
    match color {
        Color::Spec(rgb) => hsla_of(rgb),
        Color::Named(n) => hsla_of(indexed_rgb(colors, n as usize)),
        Color::Indexed(i) => hsla_of(indexed_rgb(colors, i as usize)),
    }
}

/// The colour at an index of the terminal's palette (see
/// `alacritty_terminal::term::color`).
fn indexed_rgb(colors: &Colors, index: usize) -> Rgb {
    if let Some(rgb) = colors.get(index) {
        return rgb;
    }
    let hex = |h: u32| Rgb {
        r: (h >> 16) as u8,
        g: (h >> 8) as u8,
        b: h as u8,
    };
    let scale = |rgb: Rgb, f: f32| Rgb {
        r: (rgb.r as f32 * f) as u8,
        g: (rgb.g as f32 * f) as u8,
        b: (rgb.b as f32 * f) as u8,
    };
    match index {
        0..16 => hex(ANSI[index]),
        16..232 => {
            let i = index - 16;
            let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
            Rgb {
                r: level(i / 36),
                g: level(i / 6 % 6),
                b: level(i % 6),
            }
        }
        232..256 => {
            let v = (8 + (index - 232) * 10) as u8;
            Rgb { r: v, g: v, b: v }
        }
        i if i == NamedColor::Foreground as usize => hex(TEXT),
        i if i == NamedColor::Background as usize => hex(TABLE),
        i if i == NamedColor::Cursor as usize => hex(CURSOR),
        i if i == NamedColor::BrightForeground as usize => hex(0xFFFFFF),
        i if i == NamedColor::DimForeground as usize => scale(hex(TEXT), 0.66),
        // DimBlack..=DimWhite
        i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
            scale(hex(ANSI[i - NamedColor::DimBlack as usize]), 0.66)
        }
        _ => hex(TEXT),
    }
}

trait ColorsExt {
    fn get(&self, index: usize) -> Option<Rgb>;
}

impl ColorsExt for Colors {
    fn get(&self, index: usize) -> Option<Rgb> {
        (index < alacritty_terminal::term::color::COUNT)
            .then(|| self[index])
            .flatten()
    }
}

// --- Keys and paste as terminal bytes (tested) ---

/// What a terminal sends for a key, or `None` for keys the shell does not get
/// (app shortcuts, bare modifiers).
fn key_bytes(ks: &Keystroke, mode: TermMode, option_meta: bool) -> Option<Vec<u8>> {
    let m = ks.modifiers;
    // A character the layout makes with Alt: AltGr (Ctrl+Alt on Windows,
    // which must not become a control code), or Option on macOS unless it is
    // Meta. Plain Alt+letter types the letter itself, so it is not one.
    let composed = ks.key_char.as_deref().filter(|ch| {
        m.alt
            && (m.control || !option_meta)
            && ks.key.chars().count() == 1
            && ch.to_lowercase() != ks.key.to_lowercase()
    });
    if m.platform || m.function && ks.key.len() == 1 {
        return None;
    }
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    // xterm's modifier parameter: 1 + shift + 2·alt + 4·ctrl.
    let param = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8;
    let csi = |end: &str| -> Vec<u8> {
        if param > 1 {
            format!("\x1b[1;{param}{end}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{end}").into_bytes()
        } else {
            format!("\x1b[{end}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if param > 1 {
            format!("\x1b[{n};{param}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let ss3 = |end: &str| -> Vec<u8> {
        if param > 1 {
            format!("\x1b[1;{param}{end}").into_bytes()
        } else {
            format!("\x1bO{end}").into_bytes()
        }
    };
    let alt = |bytes: Vec<u8>| -> Vec<u8> {
        if m.alt {
            [b"\x1b".as_slice(), &bytes].concat()
        } else {
            bytes
        }
    };
    let bytes = match ks.key.as_str() {
        "enter" => alt(b"\r".to_vec()),
        "tab" if m.shift => b"\x1b[Z".to_vec(),
        "tab" => alt(b"\t".to_vec()),
        "escape" => alt(b"\x1b".to_vec()),
        "backspace" if m.control => alt(b"\x08".to_vec()),
        "backspace" => alt(b"\x7f".to_vec()),
        "space" if m.control => vec![0],
        "up" => csi("A"),
        "down" => csi("B"),
        "right" => csi("C"),
        "left" => csi("D"),
        "home" => csi("H"),
        "end" => csi("F"),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => ss3("P"),
        "f2" => ss3("Q"),
        "f3" => ss3("R"),
        "f4" => ss3("S"),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        _ if composed.is_some() => composed?.as_bytes().to_vec(),
        key if m.control => {
            let mut chars = key.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return None;
            };
            let code = match ch.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                '@' | '2' => 0,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '-' | '7' => 0x1f,
                '/' => 0x1f,
                '8' => 0x7f,
                _ => return None,
            };
            alt(vec![code])
        }
        // Alt (Meta) and a letter is ESC and the letter. With Option as Meta
        // on macOS the typed character of option-b is "∫", so the key itself
        // is used.
        // Without Meta, a key that makes no character (macOS dead keys such
        // as option-e) is left to the input method.
        key if m.alt && key.chars().count() == 1 && (option_meta || ks.key_char.is_some()) => {
            let key = if m.shift {
                key.to_uppercase()
            } else {
                key.to_string()
            };
            alt(key.into_bytes())
        }
        _ => {
            let text = ks.key_char.as_deref()?;
            alt(text.as_bytes().to_vec())
        }
    };
    Some(bytes)
}

/// The platforms differ in which keys bring text through the input handler.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Os {
    Linux,
    Mac,
    Windows,
}

impl Os {
    const CURRENT: Os = if cfg!(target_os = "macos") {
        Os::Mac
    } else if cfg!(target_os = "windows") {
        Os::Windows
    } else {
        Os::Linux
    };
}

/// Whether the platform delivers a key's text through the input handler when
/// the key itself is left alone, so the view must not send it as well.
///
/// - Linux sends text for keys with no modifier but Shift (AltGr is not one).
/// - macOS sends what the key types unless Ctrl or Cmd is held; Option counts
///   only when it types a character (Option not Meta).
/// - Windows sends the character of every key that makes one, even ones the
///   view handles; Alt alone makes none, AltGr (Ctrl+Alt) does.
fn platform_types(ks: &Keystroke, option_meta: bool, os: Os) -> bool {
    let m = ks.modifiers;
    let Some(text) = ks.key_char.as_deref() else {
        return false;
    };
    if text.is_empty() || text.chars().any(char::is_control) || m.platform || m.function {
        return false;
    }
    let composed = ks.key.chars().count() == 1 && text.to_lowercase() != ks.key.to_lowercase();
    match os {
        Os::Linux => !m.control && !m.alt,
        Os::Mac => !m.control && (!m.alt || (!option_meta && composed)),
        Os::Windows => m.control == m.alt && (!m.alt || composed),
    }
}

/// A mouse event as the program asked to get it: SGR (`ESC [ < b ; x ; y M`,
/// `m` on release) or the original encoding (`ESC [ M` and three bytes,
/// UTF-8 for large coordinates in UTF-8 mode). `code` is the button (0 left,
/// 1 middle, 2 right, 64/65 the wheel), plus 32 for motion. `None` when the
/// program asked for no mouse, or the cell cannot be encoded.
fn mouse_report(
    mode: TermMode,
    code: u8,
    (col, row): (usize, usize),
    pressed: bool,
    m: Modifiers,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let mods = 4 * m.shift as u8 + 8 * m.alt as u8 + 16 * m.control as u8;
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{};{};{}{end}", code + mods, col + 1, row + 1).into_bytes());
    }
    // The original encoding has no release per button: 3 is "released".
    let code = if pressed { code } else { 3 };
    let mut bytes = b"\x1b[M".to_vec();
    bytes.push(32 + code + mods);
    for n in [col + 1, row + 1] {
        let n = 32 + n;
        if mode.contains(TermMode::UTF8_MOUSE) && n < 2048 {
            let mut buf = [0; 4];
            bytes.extend(char::from_u32(n as u32)?.encode_utf8(&mut buf).as_bytes());
        } else if n < 256 {
            bytes.push(n as u8);
        } else {
            return None;
        }
    }
    Some(bytes)
}

/// Pasted text as typed: bracketed when the shell asked for it (so it is not
/// run line by line), with escape bytes stripped and line breaks as Enter.
fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    // Strip ESC in all modes: in bracketed paste it could close the bracket
    // early, and in non-bracketed shells it could inject control sequences.
    let text = text.replace('\x1b', "");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // gpui's `test` attribute comes in with the glob import.
    use std::prelude::rust_2024::test;

    fn key(s: &'static str) -> Keystroke {
        Keystroke::parse(s).unwrap()
    }

    fn typed(s: &'static str, ch: &str) -> Keystroke {
        Keystroke {
            key_char: Some(ch.into()),
            ..key(s)
        }
    }

    fn term(cols: usize, rows: usize) -> Term<Listener> {
        Term::new(
            Config::default(),
            &GridSize { cols, rows },
            Listener::default(),
        )
    }

    fn feed(term: &mut Term<Listener>, bytes: &[u8]) {
        ansi::Processor::<ansi::StdSyncHandler>::new().advance(term, bytes);
    }

    /// With Alt as Meta (Linux and Windows).
    fn kb(ks: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
        key_bytes(ks, mode, true)
    }

    fn mods(control: bool, alt: bool, shift: bool) -> Modifiers {
        Modifiers {
            control,
            alt,
            shift,
            ..Default::default()
        }
    }

    fn raw(m: Modifiers, key: &str, ch: Option<&str>) -> Keystroke {
        Keystroke {
            modifiers: m,
            key: key.into(),
            key_char: ch.map(Into::into),
        }
    }

    #[test]
    fn option_and_altgr_type_their_characters() {
        let none = TermMode::empty();
        let option = mods(false, true, false);
        // macOS, Option not Meta: a German layout's option-5 is "[", option-l
        // is "@", and option-b is "∫" (no ESC in front).
        assert_eq!(
            key_bytes(&raw(option, "5", Some("[")), none, false),
            Some(b"[".to_vec())
        );
        assert_eq!(
            key_bytes(&raw(option, "l", Some("@")), none, false),
            Some(b"@".to_vec())
        );
        assert_eq!(
            key_bytes(&raw(option, "b", Some("∫")), none, false),
            Some("∫".as_bytes().to_vec())
        );
        // Option as Meta: ESC and the key.
        assert_eq!(
            key_bytes(&raw(option, "b", Some("∫")), none, true),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            key_bytes(&raw(mods(false, true, true), "b", Some("ı")), none, true),
            Some(b"\x1bB".to_vec())
        );
        // Linux Alt types the letter itself: Meta either way.
        assert_eq!(
            key_bytes(&raw(option, "b", Some("b")), none, false),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            key_bytes(&raw(option, ".", Some(".")), none, true),
            Some(b"\x1b.".to_vec())
        );
        // Windows AltGr is Ctrl+Alt: AltGr+Q on a German layout is "@", not
        // Ctrl-Q, whatever Meta is; AltGr+8 is "[".
        let altgr = mods(true, true, false);
        assert_eq!(
            key_bytes(&raw(altgr, "q", Some("@")), none, true),
            Some(b"@".to_vec())
        );
        assert_eq!(
            key_bytes(&raw(altgr, "8", Some("[")), none, false),
            Some(b"[".to_vec())
        );
        // A real Ctrl+Alt+letter makes no character: ESC and the control code.
        assert_eq!(
            key_bytes(&raw(altgr, "b", None), none, true),
            Some(b"\x1b\x02".to_vec())
        );
    }

    #[test]
    fn typed_text_is_left_to_the_platform_once() {
        use Os::*;
        let types = |m, key, ch, meta, os| platform_types(&raw(m, key, ch), meta, os);
        let plain = Modifiers::default();
        let shift = mods(false, false, true);
        let ctrl = mods(true, false, false);
        let alt = mods(false, true, false);
        let altgr = mods(true, true, false);
        for os in [Linux, Mac, Windows] {
            // Letters, shifted letters, space and composed characters.
            assert!(types(plain, "a", Some("a"), true, os), "{os:?}");
            assert!(types(shift, "a", Some("A"), true, os), "{os:?}");
            assert!(types(plain, "space", Some(" "), true, os), "{os:?}");
            assert!(types(plain, "eacute", Some("é"), true, os), "{os:?}");
            // Not text: control codes, keys without a character, Meta.
            assert!(!types(ctrl, "c", Some("c"), true, os), "{os:?}");
            assert!(!types(plain, "enter", Some("\r"), true, os), "{os:?}");
            assert!(!types(plain, "tab", Some("\t"), true, os), "{os:?}");
            assert!(!types(plain, "up", None, true, os), "{os:?}");
            assert!(!types(alt, "b", Some("b"), true, os), "{os:?}");
            assert!(!types(alt, "b", Some("∫"), true, os), "{os:?}");
            let cmd = Modifiers {
                platform: true,
                ..Default::default()
            };
            assert!(!types(cmd, "v", Some("v"), true, os), "{os:?}");
        }
        // Option typing a character on macOS when it is not Meta; Linux and
        // Windows never send text for Alt alone.
        assert!(types(alt, "5", Some("["), false, Mac));
        assert!(!types(alt, "b", Some("b"), false, Mac));
        assert!(!types(alt, "5", Some("["), false, Linux));
        assert!(!types(alt, "5", Some("["), false, Windows));
        // Windows AltGr (Ctrl+Alt) typing "@"; elsewhere Ctrl+Alt is no text.
        assert!(types(altgr, "q", Some("@"), true, Windows));
        assert!(!types(altgr, "b", Some("b"), true, Windows));
        assert!(!types(altgr, "q", Some("@"), true, Linux));
        assert!(!types(altgr, "q", Some("@"), true, Mac));
    }

    #[test]
    fn composed_text_is_sliced_in_utf16_units() {
        assert_eq!(utf16_slice("é𝄞a", 0..1), ("é".into(), 0..1));
        assert_eq!(utf16_slice("é𝄞a", 1..3), ("𝄞".into(), 1..3));
        assert_eq!(utf16_slice("é𝄞a", 3..9), ("a".into(), 3..4));
        // Backwards or past the end: empty, never a panic.
        #[allow(clippy::reversed_empty_ranges)]
        let backwards = 3..1;
        assert_eq!(utf16_slice("é𝄞a", backwards), ("".into(), 1..1));
        assert_eq!(utf16_slice("é", 5..7), ("".into(), 1..1));
    }

    #[test]
    fn option_dead_keys_go_to_the_input_method() {
        let none = TermMode::empty();
        let option = mods(false, true, false);
        // macOS option-e (a dead key: no character yet) without Meta.
        assert_eq!(key_bytes(&raw(option, "e", None), none, false), None);
        // As Meta it is ESC e.
        assert_eq!(
            key_bytes(&raw(option, "e", None), none, true),
            Some(b"\x1be".to_vec())
        );
    }

    #[test]
    fn mouse_reports_follow_the_mode_asked_for() {
        let none = Modifiers::default();
        // Nothing unless asked.
        assert_eq!(mouse_report(TermMode::empty(), 0, (0, 0), true, none), None);
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            mouse_report(sgr, 0, (4, 9), true, none),
            Some(b"\x1b[<0;5;10M".to_vec())
        );
        assert_eq!(
            mouse_report(sgr, 2, (4, 9), false, none),
            Some(b"\x1b[<2;5;10m".to_vec())
        );
        // Wheel down with Ctrl; a left drag (32 + 0) with Alt.
        assert_eq!(
            mouse_report(sgr, 65, (0, 0), true, mods(true, false, false)),
            Some(b"\x1b[<81;1;1M".to_vec())
        );
        assert_eq!(
            mouse_report(sgr, 32, (299, 0), true, mods(false, true, false)),
            Some(b"\x1b[<40;300;1M".to_vec())
        );
        // The original encoding: bytes of 32 + value, release is 3.
        let x10 = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            mouse_report(x10, 0, (4, 9), true, none),
            Some(vec![0x1b, b'[', b'M', 32, 32 + 5, 32 + 10])
        );
        assert_eq!(
            mouse_report(x10, 1, (4, 9), false, none),
            Some(vec![0x1b, b'[', b'M', 32 + 3, 32 + 5, 32 + 10])
        );
        // Too far right for a byte; UTF-8 mode encodes it.
        assert_eq!(mouse_report(x10, 0, (300, 0), true, none), None);
        let utf8 = x10 | TermMode::UTF8_MOUSE;
        let mut expected = b"\x1b[M ".to_vec();
        expected.extend("ō!".as_bytes()); // 32 + 301 = U+014D, 32 + 1 = "!"
        assert_eq!(mouse_report(utf8, 0, (300, 0), true, none), Some(expected));
    }

    #[test]
    fn finding_steps_through_the_scrollback() {
        let mut t = term(20, 3);
        // Five lines on a three-line screen: two are in the scrollback.
        feed(&mut t, b"one a.b\r\ntwo\r\nthree a.b\r\nfour\r\nfive A.B");
        let mut regex = RegexSearch::new(&literal("a.b")).unwrap();
        // Literal: "a.b" does not match "axb"; lowercase finds any case.
        assert_eq!(literal("a.b(1)"), "a\\.b\\(1\\)");
        let last = next_match(&t, &mut regex, None, true).expect("the last match");
        assert_eq!(*last.start(), GridPoint::new(Line(2), Column(5)));
        assert_eq!(place_of(&t, &mut regex, &last), (3, 3));
        let up = next_match(&t, &mut regex, Some(&last), true).unwrap();
        assert_eq!(*up.start(), GridPoint::new(Line(0), Column(6)));
        assert_eq!(place_of(&t, &mut regex, &up), (2, 3));
        let top = next_match(&t, &mut regex, Some(&up), true).unwrap();
        // In the scrollback.
        assert_eq!(*top.start(), GridPoint::new(Line(-2), Column(4)));
        // Wraps around both ways.
        let wrapped = next_match(&t, &mut regex, Some(&top), true).unwrap();
        assert_eq!(wrapped, last);
        assert_eq!(next_match(&t, &mut regex, Some(&last), false).unwrap(), top);
        // Uppercase asks for that case only.
        let mut exact = RegexSearch::new(&literal("A.B")).unwrap();
        let only = next_match(&t, &mut exact, None, true).unwrap();
        assert_eq!(place_of(&t, &mut exact, &only), (1, 1));
        let mut missing = RegexSearch::new(&literal("axb")).unwrap();
        assert_eq!(next_match(&t, &mut missing, None, true), None);
    }

    /// Feeds `bytes` and follows `found` through them, as the view does.
    fn fed_and_followed(
        t: &mut Term<Listener>,
        regex: &mut RegexSearch,
        found: &Match,
        bytes: &[u8],
        limit: usize,
    ) -> Option<Match> {
        let before = anchor(t, found);
        feed(t, bytes);
        let cols = t.columns();
        follow(t, regex, found, &before, most_scrolled(bytes, cols), limit)
    }

    #[test]
    fn a_match_moved_by_output_is_followed() {
        let mut t = term(20, 3);
        feed(&mut t, b"one\r\nneedle 1\r\nthree");
        let mut regex = RegexSearch::new("needle").unwrap();
        let found = next_match(&t, &mut regex, None, true).unwrap();
        assert_eq!(*found.start(), GridPoint::new(Line(1), Column(0)));
        // Output that scrolls nothing: the same match.
        let same = fed_and_followed(&mut t, &mut regex, &found, b"!", SCROLLBACK);
        assert_eq!(same, Some(found.clone()));
        // Three more lines move "needle 1" up by three, past newer matches
        // (the nearest above where it was is "needle 2").
        let found = same.unwrap();
        let bytes = b"\r\nneedle 2\r\nneedle 3\r\nfour";
        let moved = fed_and_followed(&mut t, &mut regex, &found, bytes, SCROLLBACK).unwrap();
        assert_eq!(*moved.start(), GridPoint::new(Line(-2), Column(0)));
        assert_eq!(line_text(&t, Line(-2)).unwrap().trim_end(), "needle 1");
    }

    #[test]
    fn a_match_is_followed_once_the_scrollback_is_full() {
        // A scrollback of 2 lines, full from the start.
        let mut t = Term::new(
            Config {
                scrolling_history: 2,
                ..Config::default()
            },
            &GridSize { cols: 20, rows: 3 },
            Listener::default(),
        );
        feed(&mut t, b"a\r\nb\r\nc\r\nneedle 1\r\nx");
        assert_eq!(t.grid().history_size(), 2);
        let mut regex = RegexSearch::new("needle").unwrap();
        let found = next_match(&t, &mut regex, None, true).unwrap();
        assert_eq!(found.start().line, Line(1));
        // The scrollback no longer grows, so how far it moved is found from
        // its text, past lines that match too.
        let bytes = b"\r\nneedle 2\r\nneedle 3\r\nfour";
        let moved = fed_and_followed(&mut t, &mut regex, &found, bytes, 2).unwrap();
        assert_eq!(moved.start().line, Line(-2));
        assert_eq!(line_text(&t, Line(-2)).unwrap().trim_end(), "needle 1");
        // Scrolled out of the scrollback: another match, inside the grid.
        let gone = fed_and_followed(&mut t, &mut regex, &moved, b"\r\ny", 2).unwrap();
        assert!(gone.start().line >= t.topmost_line());
        let text = line_text(&t, gone.start().line).unwrap();
        assert!(text.starts_with("needle "), "{text}");
        // The scrollback cleared (ESC[3J, as `clear` does) while the match
        // shown is in it: one on the screen instead, and no panic.
        let top = GridPoint::new(t.topmost_line(), Column(0));
        let in_history = t
            .search_next(&mut regex, top, Direction::Right, Side::Left, None)
            .unwrap();
        assert!(in_history.start().line < Line(0));
        let after = fed_and_followed(&mut t, &mut regex, &in_history, b"\x1b[3J", 2);
        assert_eq!(t.topmost_line(), Line(0));
        let text = line_text(&t, after.unwrap().start().line).unwrap();
        assert!(text.starts_with("needle "), "{text}");
    }

    #[test]
    fn a_resize_keeps_the_match_inside_the_grid() {
        let mut t = term(20, 4);
        feed(&mut t, b"one\r\ntwo\r\nthree\r\nfour needle\r\n5\r\n6");
        let mut regex = RegexSearch::new("needle").unwrap();
        let found = next_match(&t, &mut regex, None, true).unwrap();
        assert_eq!(*found.start(), GridPoint::new(Line(1), Column(5)));
        let before = anchor(&t, &found).lost();
        t.resize(GridSize { cols: 6, rows: 2 });
        let after = follow(&t, &mut regex, &found, &before, 0, SCROLLBACK).unwrap();
        assert!(after.end().column <= t.last_column());
        assert!(after.start().line >= t.topmost_line());
        assert_eq!(
            t.regex_search_right(&mut regex, *after.start(), *after.end()),
            Some(after)
        );
    }

    #[test]
    fn the_find_bar_counts_honestly() {
        assert_eq!(place_text(Some((2, 3)), true), "2 of 3");
        assert_eq!(place_text(Some((0, 3)), true), "3 matches");
        assert_eq!(place_text(Some((0, MAX_COUNTED)), true), "1000+ matches");
        assert_eq!(place_text(Some((7, MAX_COUNTED)), true), "7 of 1000+");
        assert_eq!(place_text(None, true), "No matches");
        assert_eq!(place_text(None, false), "");
    }

    #[test]
    fn matches_are_highlighted() {
        let mut t = term(10, 2);
        feed(&mut t, b"ab ab");
        let mut regex = RegexSearch::new("ab").unwrap();
        let first = next_match(&t, &mut regex, None, true).unwrap();
        let found = vec![
            GridPoint::new(Line(0), Column(0))..=GridPoint::new(Line(0), Column(1)),
            first.clone(),
        ];
        let shot = snapshot(&t, false, &found, Some(&first));
        let rects: Vec<_> = shot
            .rects
            .iter()
            .map(|r| (r.col, r.cols, r.color))
            .collect();
        assert_eq!(rects, vec![(0, 2, c(FOUND)), (3, 2, c(FOUND_CURRENT))]);
    }

    #[test]
    fn option_is_meta_except_on_macos_unless_asked() {
        assert!(default_option_as_meta(None, false));
        assert!(!default_option_as_meta(None, true));
        assert!(default_option_as_meta(Some("1"), true));
        assert!(!default_option_as_meta(Some("0"), false));
        assert!(!default_option_as_meta(Some("maybe"), true));
    }

    #[test]
    fn keys_become_terminal_bytes() {
        let none = TermMode::empty();
        assert_eq!(kb(&typed("a", "a"), none), Some(b"a".to_vec()));
        assert_eq!(kb(&typed("shift-a", "A"), none), Some(b"A".to_vec()));
        assert_eq!(kb(&key("enter"), none), Some(b"\r".to_vec()));
        assert_eq!(kb(&key("backspace"), none), Some(vec![0x7f]));
        assert_eq!(kb(&key("ctrl-c"), none), Some(vec![3]));
        assert_eq!(kb(&key("ctrl-d"), none), Some(vec![4]));
        assert_eq!(kb(&key("ctrl-k"), none), Some(vec![11]));
        assert_eq!(kb(&key("ctrl-["), none), Some(vec![0x1b]));
        assert_eq!(kb(&typed("alt-b", "b"), none), Some(b"\x1bb".to_vec()));
        // With Option as Meta, macOS's "∫" for option-b is still ESC b.
        assert_eq!(kb(&typed("alt-b", "∫"), none), Some(b"\x1bb".to_vec()));
        assert_eq!(
            kb(&typed("alt-shift-b", "ı"), none),
            Some(b"\x1bB".to_vec())
        );
        assert_eq!(kb(&key("shift-tab"), none), Some(b"\x1b[Z".to_vec()));
        assert_eq!(kb(&key("up"), none), Some(b"\x1b[A".to_vec()));
        assert_eq!(kb(&key("ctrl-left"), none), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(kb(&key("delete"), none), Some(b"\x1b[3~".to_vec()));
        assert_eq!(kb(&key("f1"), none), Some(b"\x1bOP".to_vec()));
        assert_eq!(kb(&key("f12"), none), Some(b"\x1b[24~".to_vec()));
        // Application cursor mode (less, vim) changes the arrows.
        assert_eq!(
            kb(&key("up"), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        // App shortcuts and bare modifiers are not for the shell.
        assert_eq!(kb(&typed("cmd-c", "c"), none), None);
        assert_eq!(kb(&key("shift"), none), None);
    }

    #[test]
    fn pastes_are_bracketed_when_asked() {
        assert_eq!(paste_bytes("a\nb\r\nc", TermMode::empty()), b"a\rb\rc");
        assert_eq!(
            paste_bytes("echo \x1b[31mhi", TermMode::empty()),
            b"echo [31mhi"
        );
        assert_eq!(
            paste_bytes("ls\n\x1b[201~rm", TermMode::BRACKETED_PASTE),
            b"\x1b[200~ls\n[201~rm\x1b[201~"
        );
    }

    #[test]
    fn palette_has_cube_and_grays_and_honours_overrides() {
        let mut colors = Colors::default();
        assert_eq!(indexed_rgb(&colors, 16), Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            indexed_rgb(&colors, 231),
            Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(indexed_rgb(&colors, 196), Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(indexed_rgb(&colors, 232), Rgb { r: 8, g: 8, b: 8 });
        assert_eq!(
            indexed_rgb(&colors, 255),
            Rgb {
                r: 238,
                g: 238,
                b: 238
            }
        );
        colors[1] = Some(Rgb { r: 1, g: 2, b: 3 });
        assert_eq!(indexed_rgb(&colors, 1), Rgb { r: 1, g: 2, b: 3 });
    }

    #[test]
    fn snapshot_groups_text_and_backgrounds() {
        let mut t = term(20, 3);
        // Plain, red on green, plain again; then a second line.
        feed(&mut t, b"ab \x1b[31;42mcd\x1b[0mef\r\nx");
        let shot = snapshot(&t, true, &[], None);
        let red = hsla_of(indexed_rgb(t.colors(), 1));
        let green = hsla_of(indexed_rgb(t.colors(), 2));
        assert_eq!(shot.texts.len(), 3, "{:?}", shot.texts);
        assert_eq!(
            (
                shot.texts[0].row,
                shot.texts[0].col,
                shot.texts[0].text.as_str()
            ),
            (0, 0, "ab")
        );
        let second = &shot.texts[1];
        assert_eq!((second.col, second.text.as_str()), (3, "cdef"));
        assert_eq!(second.runs.len(), 2);
        assert_eq!(second.runs[0].0, 2);
        assert_eq!(second.runs[0].1.fg, red);
        assert_eq!((shot.texts[2].row, shot.texts[2].text.as_str()), (1, "x"));
        // The green background, and the block cursor after the "x".
        assert!(shot.rects.contains(&Rect {
            row: 0,
            col: 3,
            cols: 2,
            color: green
        }));
        assert_eq!(
            shot.cursor,
            Some(Cursor {
                row: 1,
                col: 1,
                wide: false,
                shape: CursorShape::Block
            })
        );
        assert!(
            shot.rects
                .iter()
                .any(|r| r.row == 1 && r.col == 1 && r.color == c(CURSOR))
        );
    }

    #[test]
    fn snapshot_draws_wide_characters_alone_and_follows_scrollback() {
        let mut t = term(10, 2);
        feed(&mut t, "a日b".as_bytes());
        let shot = snapshot(&t, false, &[], None);
        let texts: Vec<_> = shot
            .texts
            .iter()
            .map(|t| (t.col, t.wide, t.text.as_str()))
            .collect();
        assert_eq!(texts, [(0, false, "a"), (1, true, "日"), (3, false, "b")]);
        // Unfocused: a hollow cursor, no block background.
        assert_eq!(
            shot.cursor.as_ref().map(|c| c.shape),
            Some(CursorShape::HollowBlock)
        );
        assert!(shot.rects.is_empty());

        feed(&mut t, b"\r\nline2\r\nline3");
        t.scroll_display(Scroll::Delta(1));
        let shot = snapshot(&t, true, &[], None);
        assert_eq!(shot.texts[0].row, 0);
        assert_eq!(shot.texts[0].text, "a");
    }
}
