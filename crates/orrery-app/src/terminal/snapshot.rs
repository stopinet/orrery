//! Pixel-independent terminal screen snapshot and ANSI colour resolution.

use std::hash::{Hash, Hasher};

use alacritty_terminal::event::EventListener;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::Match;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui_kit::{Hsla, rgb};

use crate::theme::{TABLE, TEXT};

/// Fixed dark-terminal colour (independent of UI light/dark theme so ANSI
/// output remains legible on the dark terminal surface).
pub(super) fn term_color(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// The 16 ANSI colours, muted to sit on the app's dark background.
const ANSI: [u32; 16] = [
    0x2A313B, 0xC2645D, 0x7FB37F, 0xC4A35A, 0x5B8FD0, 0xA88BC9, 0x5FB3B3, 0xC9D1D9, // normal
    0x6E7681, 0xDB9A94, 0x9CD19C, 0xD6BD80, 0x8DAFD8, 0xC3A9E0, 0x7FCFCF, 0xF0F3F6, // bright
];
pub(super) const CURSOR: u32 = 0xC9D1D9;
const SELECTION: u32 = 0x2D4A70;
/// Found text, and the match shown.
pub(super) const FOUND: u32 = 0x5A4A1E;
pub(super) const FOUND_CURRENT: u32 = 0xD29922;

// --- What is on screen, independent of pixels (tested) ---

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Style {
    pub(super) fg: Hsla,
    pub(super) bold: bool,
    pub(super) italic: bool,
    pub(super) underline: bool,
    pub(super) strike: bool,
}

fn norm_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

impl Eq for Style {}

impl Hash for Style {
    fn hash<H: Hasher>(&self, state: &mut H) {
        norm_f32_bits(self.fg.h).hash(state);
        norm_f32_bits(self.fg.s).hash(state);
        norm_f32_bits(self.fg.l).hash(state);
        norm_f32_bits(self.fg.a).hash(state);
        self.bold.hash(state);
        self.italic.hash(state);
        self.underline.hash(state);
        self.strike.hash(state);
    }
}

/// A background differing from the terminal's, `cols` cells wide.
#[derive(Debug, PartialEq)]
pub(super) struct Rect {
    pub(super) row: usize,
    pub(super) col: usize,
    pub(super) cols: usize,
    pub(super) color: Hsla,
}

/// Text from `col` on, one cell per character (two when `wide`).
#[derive(Debug, PartialEq)]
pub(super) struct Text {
    pub(super) row: usize,
    pub(super) col: usize,
    pub(super) wide: bool,
    /// Number of terminal cells covered by `text` (tracked in O(1)).
    pub(super) cell_count: usize,
    pub(super) text: String,
    /// Byte lengths and styles, covering `text`.
    pub(super) runs: Vec<(usize, Style)>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Cursor {
    pub(super) row: usize,
    pub(super) col: usize,
    pub(super) wide: bool,
    pub(super) shape: CursorShape,
}

#[derive(Debug, Default)]
pub(super) struct Snapshot {
    pub(super) rects: Vec<Rect>,
    pub(super) texts: Vec<Text>,
    pub(super) cursor: Option<Cursor>,
}

/// The visible screen as backgrounds, text runs and a cursor, in cells.
pub(super) fn snapshot<T: EventListener>(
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
            bg = term_color(SELECTION);
        } else if current.is_some_and(|m| m.contains(&item.point)) {
            fg = default_bg;
            bg = term_color(FOUND_CURRENT);
        } else if found
            .get(next_found)
            .is_some_and(|m| m.contains(&item.point))
        {
            bg = term_color(FOUND);
        }
        let is_cursor = item.point == cursor_point;
        if is_cursor && cursor_shape == Some(CursorShape::Block) {
            let cursor = colors[NamedColor::Cursor].map_or(term_color(CURSOR), hsla_of);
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
        let base_ch = if ch == '\0' { ' ' } else { ch };
        let extra = cell.zerowidth();
        match shot.texts.last_mut() {
            Some(t) if !wide && !t.wide && t.row == row && t.col + t.cells() == col => {
                let before = t.text.len();
                t.text.push(base_ch);
                if let Some(extra) = extra {
                    t.text.extend(extra);
                }
                let added = t.text.len() - before;
                t.cell_count += 1;
                match t.runs.last_mut() {
                    Some((len, s)) if *s == style => *len += added,
                    _ => t.runs.push((added, style)),
                }
            }
            _ => {
                let mut text = String::with_capacity(base_ch.len_utf8());
                text.push(base_ch);
                if let Some(extra) = extra {
                    text.extend(extra);
                }
                let len = text.len();
                shot.texts.push(Text {
                    row,
                    col,
                    wide,
                    cell_count: cols,
                    runs: vec![(len, style)],
                    text,
                });
            }
        }
    }
    shot
}

impl Text {
    /// Cells covered (zero-width marks share their base's cell).
    pub(super) fn cells(&self) -> usize {
        self.cell_count
    }
}

/// Whether a character takes a cell of its own (combining marks do not).
pub(super) fn unicode_width(c: char) -> usize {
    // Zero-width characters are stored apart (`zerowidth()`) and only ever
    // follow their base here, so only these need excluding.
    match c {
        '\u{0300}'..='\u{036F}' | '\u{200B}'..='\u{200F}' | '\u{FE00}'..='\u{FE0F}' => 0,
        _ => 1,
    }
}

pub(super) fn hsla_of(rgb: Rgb) -> Hsla {
    term_color(((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | rgb.b as u32)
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
pub(super) fn indexed_rgb(colors: &Colors, index: usize) -> Rgb {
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
