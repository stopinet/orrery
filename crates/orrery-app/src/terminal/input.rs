//! Keyboard, mouse-reporting, and bracketed-paste encoding into terminal bytes.

use alacritty_terminal::term::TermMode;
use gpui_kit::{Keystroke, Modifiers};

// --- Keys and paste as terminal bytes (tested) ---

/// What a terminal sends for a key, or `None` for keys the shell does not get
/// (app shortcuts, bare modifiers).
pub(super) fn key_bytes(ks: &Keystroke, mode: TermMode, option_meta: bool) -> Option<Vec<u8>> {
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
pub(super) enum Os {
    Linux,
    Mac,
    Windows,
}

impl Os {
    pub(super) const CURRENT: Os = if cfg!(target_os = "macos") {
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
pub(super) fn platform_types(ks: &Keystroke, option_meta: bool, os: Os) -> bool {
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
pub(super) fn mouse_report(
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
pub(super) fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    // Strip ESC in all modes: in bracketed paste it could close the bracket
    // early, and in non-bracketed shells it could inject control sequences.
    let text = text.replace('\x1b', "");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}
