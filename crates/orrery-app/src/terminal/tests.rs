use alacritty_terminal::index::Direction;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::Match;
use alacritty_terminal::vte::ansi::{CursorShape, Rgb};

use super::input::{Os, key_bytes, mouse_report, paste_bytes, platform_types};
use super::render::utf16_slice;
use super::search::{
    MAX_COUNTED, anchor, follow, line_text, literal, most_scrolled, next_match, place_of,
    place_text,
};
use super::snapshot::{
    CURSOR, Cursor, FOUND, FOUND_CURRENT, Rect, hsla_of, indexed_rgb, snapshot, term_color,
};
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
    assert_eq!(
        rects,
        vec![(0, 2, term_color(FOUND)), (3, 2, term_color(FOUND_CURRENT))]
    );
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
            .any(|r| r.row == 1 && r.col == 1 && r.color == term_color(CURSOR))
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
        .map(|t| (t.col, t.wide, t.cells(), t.text.as_str()))
        .collect();
    assert_eq!(
        texts,
        [(0, false, 1, "a"), (1, true, 2, "日"), (3, false, 1, "b")]
    );
    // Combining marks share their base cell's width.
    let mut t2 = term(10, 2);
    feed(&mut t2, "e\u{0301}x".as_bytes());
    let shot2 = snapshot(&t2, false, &[], None);
    assert_eq!(shot2.texts.len(), 1);
    assert_eq!(shot2.texts[0].cells(), 2);
    assert_eq!(shot2.texts[0].text, "e\u{0301}x");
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
