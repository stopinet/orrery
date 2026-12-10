//! Scrollback search state, match navigation, and match anchoring across live output.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point as GridPoint, Side};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use gpui_kit::Entity;
use gpui_kit::component::input::InputState;

/// Matches counted at most (and highlighted on screen at most).
pub(super) const MAX_COUNTED: usize = 1000;
/// How often the count is redone while output arrives.
pub(super) const RECOUNT_EVERY: std::time::Duration = std::time::Duration::from_millis(300);

pub(super) struct Search {
    pub(super) input: Entity<InputState>,
    /// The query as a search; `None` while empty.
    pub(super) regex: Option<RegexSearch>,
    /// The match shown.
    pub(super) current: Option<Match>,
    /// Its place among all matches (1-based; 0 past [`MAX_COUNTED`]), and
    /// how many there are.
    pub(super) place: Option<(usize, usize)>,
    /// Output arrived since `place` was counted, at `counted`.
    pub(super) stale: bool,
    pub(super) counted: std::time::Instant,
    pub(super) _sub: gpui_kit::Subscription,
}

/// The match after `current` going up (older) or down, wrapping around; the
/// last one in the scrollback without a current one.
pub(super) fn next_match<T>(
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
pub(super) fn place_text(place: Option<(usize, usize)>, has_query: bool) -> String {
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
pub(super) fn most_scrolled(bytes: &[u8], cols: usize) -> usize {
    let feeds = bytes
        .iter()
        .filter(|b| matches!(b, b'\n' | 0x0b | 0x0c))
        .count();
    feeds + bytes.len() / cols.max(1) + 1
}

/// What the grid looked like around the match shown, before it changed.
#[derive(Clone, Debug)]
pub(super) struct Anchor {
    /// Lines of scrollback then.
    history: usize,
    /// The text of the match's first line; `None` once it cannot be told
    /// (the lines rewrapped).
    line: Option<String>,
}

impl Anchor {
    pub(super) fn lost(self) -> Self {
        Self { line: None, ..self }
    }
}

pub(super) fn anchor<T>(term: &Term<T>, current: &Match) -> Anchor {
    Anchor {
        history: term.grid().history_size(),
        line: line_text(term, current.start().line),
    }
}

/// A line's characters, or `None` when it is not in the grid.
pub(super) fn line_text<T>(term: &Term<T>, line: Line) -> Option<String> {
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
pub(super) fn follow<T>(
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
pub(super) fn place_of<T>(
    term: &Term<T>,
    regex: &mut RegexSearch,
    current: &Match,
) -> (usize, usize) {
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
pub(super) fn literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if "\\.+*?()|[]{}^$".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
