//! GPUI layout, painting, and platform text-input (IME) handling for [`TerminalView`].

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point as GridPoint};
use alacritty_terminal::term::search::{Match, RegexIter};
use alacritty_terminal::vte::ansi::CursorShape;
use gpui_kit::*;

use super::search::{MAX_COUNTED, RECOUNT_EVERY, Search, next_match, place_of};
use super::snapshot::{CURSOR, Style, snapshot, term_color, unicode_width};
use super::{FONT_SIZE, LINE_HEIGHT, TerminalView};
use crate::theme::{MONO_FONT, TABLE, TEXT};

/// Cache key for a shaped terminal line segment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ShapeKey {
    wide: bool,
    text: String,
    runs: Vec<(usize, Style)>,
}

impl TerminalView {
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
        let metrics = (self.cell, window.scale_factor().to_bits());
        if self.shaped_metrics != metrics {
            self.shaped_cache.clear();
            self.shaped_metrics = metrics;
        }
        let mut prev_cache = std::mem::take(&mut self.shaped_cache);
        let mut next_cache = HashMap::with_capacity(shot.texts.len());
        let mut texts = Vec::with_capacity(shot.texts.len());
        for t in shot.texts {
            let origin = at(t.row, t.col);
            let key = ShapeKey {
                wide: t.wide,
                text: t.text,
                runs: t.runs,
            };
            let line = if let Some(line) = prev_cache.remove(&key) {
                next_cache.insert(key, line.clone());
                line
            } else if let Some(line) = next_cache.get(&key) {
                line.clone()
            } else {
                let runs: Vec<TextRun> = key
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
                let width = cell.width * if key.wide { 2. } else { 1. };
                let shaped = Arc::new(window.text_system().shape_line(
                    key.text.clone().into(),
                    px(FONT_SIZE),
                    &runs,
                    Some(width),
                ));
                next_cache.insert(key, shaped.clone());
                shaped
            };
            texts.push((origin, line));
        }
        self.shaped_cache = next_cache;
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
            (parts, term_color(CURSOR))
        });
        // Text being composed, underlined over the cursor (only while
        // focused: typing goes elsewhere otherwise).
        let marked = self.marked.as_ref().filter(|_| focused).map(|text| {
            let fg = term_color(TEXT);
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

pub(super) fn size_of_cell(width: Pixels) -> Size<Pixels> {
    size(width, px(LINE_HEIGHT))
}

struct Frame {
    rects: Vec<(Bounds<Pixels>, Hsla)>,
    texts: Vec<(Point<Pixels>, Arc<ShapedLine>)>,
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
pub(super) fn utf16_slice(s: &str, range: Range<usize>) -> (String, Range<usize>) {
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
            .bg(term_color(TABLE))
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
                            window.paint_quad(fill(bounds, term_color(TABLE)));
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
