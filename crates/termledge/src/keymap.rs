/// Encodes a Slint key-pressed event into xterm / VT100 byte sequences for a PTY.
/// Returns `None` if the key has no terminal representation.
pub fn encode_terminal_key(
    text: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    app_cursor: bool,
) -> Option<Vec<u8>> {
    // On macOS, Cmd+... is reserved for app shortcuts and never sent to PTY.
    #[cfg(target_os = "macos")]
    if meta {
        return None;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = meta;

    let mut ch_iter = text.chars();
    let ch = ch_iter.next()?;
    let is_single = ch_iter.next().is_none();

    // Slint private-use special key codes (U+F700.. / standard ASCII control codes).
    let mods = xterm_mod_param(shift, alt, ctrl);

    match ch {
        '\n' | '\r' => return Some(vec![b'\r']),
        '\t' => {
            return Some(if shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            });
        }
        '\u{0008}' => {
            // Backspace
            return Some(if alt { vec![0x1b, 0x7f] } else { vec![0x7f] });
        }
        '\u{001b}' => return Some(vec![0x1b]),
        '\u{007f}' => return Some(csi_tilde(3, mods)), // Delete
        // Slint Key.UpArrow / DownArrow / LeftArrow / RightArrow / Home / End / PageUp / PageDown
        '\u{F700}' => return Some(encode_cursor_key(b'A', mods, app_cursor)),
        '\u{F701}' => return Some(encode_cursor_key(b'B', mods, app_cursor)),
        '\u{F702}' => return Some(encode_cursor_key(b'D', mods, app_cursor)),
        '\u{F703}' => return Some(encode_cursor_key(b'C', mods, app_cursor)),
        '\u{F729}' => return Some(encode_cursor_key(b'H', mods, app_cursor)), // Home
        '\u{F72B}' => return Some(encode_cursor_key(b'F', mods, app_cursor)), // End
        '\u{F72C}' => return Some(csi_tilde(5, mods)),                        // PageUp
        '\u{F72D}' => return Some(csi_tilde(6, mods)),                        // PageDown
        '\u{F727}' => return Some(csi_tilde(2, mods)),                        // Insert
        '\u{F704}'..='\u{F70F}' => {
            // F1..F12
            let f_idx = (ch as u32) - 0xF704 + 1;
            return encode_fn_key(f_idx, mods);
        }
        _ => {}
    }

    if is_single && ctrl
        && let Some(c0) = ctrl_to_c0(ch)
    {
        return Some(if alt { vec![0x1b, c0] } else { vec![c0] });
    }

    // Printable UTF-8 text (including IME commits and shifted symbols).
    if !text.is_empty() && !ch.is_control() {
        let mut bytes = Vec::with_capacity(text.len() + 1);
        if alt {
            bytes.push(0x1b);
        }
        bytes.extend_from_slice(text.as_bytes());
        return Some(bytes);
    }

    None
}

fn xterm_mod_param(shift: bool, alt: bool, ctrl: bool) -> u8 {
    let mut m = 1u8;
    if shift {
        m += 1;
    }
    if alt {
        m += 2;
    }
    if ctrl {
        m += 4;
    }
    m
}

fn encode_cursor_key(code: u8, mods: u8, app_cursor: bool) -> Vec<u8> {
    if mods > 1 {
        format!("\x1b[1;{mods}{}", code as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', code]
    } else {
        vec![0x1b, b'[', code]
    }
}

fn csi_tilde(num: u8, mods: u8) -> Vec<u8> {
    if mods > 1 {
        format!("\x1b[{num};{mods}~").into_bytes()
    } else {
        format!("\x1b[{num}~").into_bytes()
    }
}

fn encode_fn_key(n: u32, mods: u8) -> Option<Vec<u8>> {
    match n {
        1 => Some(encode_ss3_or_csi(b'P', mods)),
        2 => Some(encode_ss3_or_csi(b'Q', mods)),
        3 => Some(encode_ss3_or_csi(b'R', mods)),
        4 => Some(encode_ss3_or_csi(b'S', mods)),
        5 => Some(csi_tilde(15, mods)),
        6 => Some(csi_tilde(17, mods)),
        7 => Some(csi_tilde(18, mods)),
        8 => Some(csi_tilde(19, mods)),
        9 => Some(csi_tilde(20, mods)),
        10 => Some(csi_tilde(21, mods)),
        11 => Some(csi_tilde(23, mods)),
        12 => Some(csi_tilde(24, mods)),
        _ => None,
    }
}

fn encode_ss3_or_csi(code: u8, mods: u8) -> Vec<u8> {
    if mods > 1 {
        format!("\x1b[1;{mods}{}", code as char).into_bytes()
    } else {
        vec![0x1b, b'O', code]
    }
}

fn ctrl_to_c0(ch: char) -> Option<u8> {
    match ch {
        'a'..='z' => Some((ch as u8) - b'a' + 1),
        'A'..='Z' => Some((ch as u8) - b'A' + 1),
        '@' | ' ' => Some(0x00),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_ctrl_c_arrows_and_meta() {
        assert_eq!(
            encode_terminal_key("c", true, false, false, false, false),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_terminal_key("\u{F700}", false, false, false, false, false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_terminal_key("\u{F700}", false, false, false, false, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_terminal_key("\u{F703}", true, false, false, false, false),
            Some(b"\x1b[1;5C".to_vec())
        );
    }

    #[test]
    fn encodes_multibyte_utf8_and_ime_committed_text() {
        // Multi-character CJK IME commit
        assert_eq!(
            encode_terminal_key("你好世界", false, false, false, false, false),
            Some("你好世界".as_bytes().to_vec())
        );
        // Japanese Kana/Kanji IME commit
        assert_eq!(
            encode_terminal_key("日本語テスト", false, false, false, false, false),
            Some("日本語テスト".as_bytes().to_vec())
        );
        // Korean Hangul IME commit
        assert_eq!(
            encode_terminal_key("터미널", false, false, false, false, false),
            Some("터미널".as_bytes().to_vec())
        );
        // Accented Latin characters
        assert_eq!(
            encode_terminal_key("café naïve résumé", false, false, false, false, false),
            Some("café naïve résumé".as_bytes().to_vec())
        );
        // Emoji / 4-byte UTF-8 sequence
        assert_eq!(
            encode_terminal_key("🚀", false, false, false, false, false),
            Some("🚀".as_bytes().to_vec())
        );
        // Alt + non-ASCII character prefixes ESC
        let mut expected = vec![0x1b];
        expected.extend_from_slice("é".as_bytes());
        assert_eq!(
            encode_terminal_key("é", false, true, false, false, false),
            Some(expected)
        );
    }
}
