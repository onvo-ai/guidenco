//! Names and characters to USB HID usage codes, US layout.
//!
//! The target machine decides what a scan code means, so a target set to a
//! different layout produces different punctuation. That is inherent to
//! injecting HID scan codes.

use crate::util::py_repr;

pub const MOD_LCTRL: u8 = 0x01;
pub const MOD_LSHIFT: u8 = 0x02;
pub const MOD_LALT: u8 = 0x04;
pub const MOD_LGUI: u8 = 0x08;
pub const MOD_RCTRL: u8 = 0x10;
pub const MOD_RSHIFT: u8 = 0x20;
pub const MOD_RALT: u8 = 0x40;
pub const MOD_RGUI: u8 = 0x80;

pub fn modifier(name: &str) -> Option<u8> {
    Some(match name {
        "ctrl" | "control" => MOD_LCTRL,
        "shift" => MOD_LSHIFT,
        "alt" | "option" | "opt" => MOD_LALT,
        "cmd" | "command" | "super" | "win" | "windows" | "meta" | "gui" => MOD_LGUI,
        "rctrl" => MOD_RCTRL,
        "rshift" => MOD_RSHIFT,
        "ralt" | "altgr" => MOD_RALT,
        "rcmd" => MOD_RGUI,
        _ => return None,
    })
}

fn unshifted(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' => 0x04 + (c as u8 - b'a'),
        '1'..='9' => 0x1E + (c as u8 - b'1'),
        '0' => 0x27,
        '\n' | '\r' => 0x28,
        '\t' => 0x2B,
        ' ' => 0x2C,
        '-' => 0x2D,
        '=' => 0x2E,
        '[' => 0x2F,
        ']' => 0x30,
        '\\' => 0x31,
        ';' => 0x33,
        '\'' => 0x34,
        '`' => 0x35,
        ',' => 0x36,
        '.' => 0x37,
        '/' => 0x38,
        _ => return None,
    })
}

fn shifted_base(c: char) -> Option<char> {
    Some(match c {
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        ')' => '0',
        '_' => '-',
        '+' => '=',
        '{' => '[',
        '}' => ']',
        '|' => '\\',
        ':' => ';',
        '"' => '\'',
        '~' => '`',
        '<' => ',',
        '>' => '.',
        '?' => '/',
        'A'..='Z' => c.to_ascii_lowercase(),
        _ => return None,
    })
}

/// A character to (usage code, whether Shift is needed).
pub fn char_key(c: char) -> Option<(u8, bool)> {
    if let Some(u) = unshifted(c) {
        return Some((u, false));
    }
    shifted_base(c).and_then(unshifted).map(|u| (u, true))
}

pub fn named(name: &str) -> Option<u8> {
    let fixed = match name {
        "return" | "enter" => 0x28,
        "kp_enter" => 0x58,
        "escape" | "esc" => 0x29,
        "backspace" | "bksp" | "delete_back" => 0x2A,
        "tab" => 0x2B,
        "space" | "spacebar" => 0x2C,
        "capslock" => 0x39,
        "printscreen" | "prtsc" => 0x46,
        "scrolllock" => 0x47,
        "pause" => 0x48,
        "insert" => 0x49,
        "home" => 0x4A,
        "pageup" | "pgup" => 0x4B,
        "delete" | "del" | "forwarddelete" => 0x4C,
        "end" => 0x4D,
        "pagedown" | "pgdn" => 0x4E,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "numlock" => 0x53,
        "menu" | "application" => 0x65,
        "kp_divide" => 0x54,
        "kp_multiply" => 0x55,
        "kp_subtract" => 0x56,
        "kp_add" => 0x57,
        "kp_decimal" => 0x63,
        "kp0" => 0x62,
        _ => 0,
    };
    if fixed != 0 {
        return Some(fixed);
    }
    let num = |prefix: &str| -> Option<u8> {
        let rest = name.strip_prefix(prefix)?;
        if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        rest.parse().ok()
    };
    if let Some(n) = num("f") {
        return match n {
            1..=12 => Some(0x39 + n),
            13..=24 => Some(0x68 + (n - 13)),
            _ => None,
        };
    }
    if let Some(n @ 1..=9) = num("kp") {
        return Some(0x59 + (n - 1));
    }
    None
}

/// Turn "ctrl+shift+t" into (modifier bits, usage code).
pub fn parse_combo(combo: &str) -> Result<(u8, u8), String> {
    let mut parts: Vec<&str> = combo
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("empty key combination".into());
    }
    // A trailing "+" means the key IS plus, e.g. "ctrl++".
    if combo.trim_end().ends_with('+') {
        parts.push("+");
    }
    let mut modifiers = 0u8;
    for name in &parts[..parts.len() - 1] {
        match modifier(&name.to_lowercase()) {
            Some(bit) => modifiers |= bit,
            None => {
                return Err(format!(
                    "unknown modifier {} in {}",
                    py_repr(name),
                    py_repr(combo)
                ))
            }
        }
    }
    let key = parts[parts.len() - 1];
    let lower = key.to_lowercase();
    if let Some(usage) = named(&lower) {
        return Ok((modifiers, usage));
    }
    let single = |s: &str| {
        let mut it = s.chars();
        match (it.next(), it.next()) {
            (Some(c), None) => char_key(c),
            _ => None,
        }
    };
    match single(key).or_else(|| single(&lower)) {
        Some((usage, shift)) => Ok((
            if shift {
                modifiers | MOD_LSHIFT
            } else {
                modifiers
            },
            usage,
        )),
        None => Err(format!(
            "unknown key {} in {}",
            py_repr(key),
            py_repr(combo)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        assert_eq!(parse_combo("ctrl+c"), Ok((MOD_LCTRL, 0x06)));
        assert_eq!(
            parse_combo("cmd+shift+4"),
            Ok((MOD_LGUI | MOD_LSHIFT, 0x21))
        );
        assert_eq!(parse_combo("Return"), Ok((0, 0x28)));
        assert_eq!(parse_combo("F5"), Ok((0, 0x3E)));
        assert_eq!(parse_combo("f13"), Ok((0, 0x68)));
        assert_eq!(parse_combo("f24"), Ok((0, 0x73)));
        assert_eq!(parse_combo("kp0"), Ok((0, 0x62)));
        assert_eq!(parse_combo("kp9"), Ok((0, 0x61)));
        assert_eq!(parse_combo("ctrl++"), Ok((MOD_LCTRL | MOD_LSHIFT, 0x2E)));
        assert_eq!(parse_combo("A"), Ok((MOD_LSHIFT, 0x04)));
        assert_eq!(parse_combo("?"), Ok((MOD_LSHIFT, 0x38)));
        assert_eq!(parse_combo(" alt + tab "), Ok((MOD_LALT, 0x2B)));
    }

    #[test]
    fn unknown_keys_explain_themselves() {
        assert_eq!(parse_combo(""), Err("empty key combination".into()));
        assert_eq!(
            parse_combo("hyper+a"),
            Err("unknown modifier 'hyper' in 'hyper+a'".into())
        );
        assert_eq!(
            parse_combo("ctrl+foo"),
            Err("unknown key 'foo' in 'ctrl+foo'".into())
        );
        assert_eq!(parse_combo("f25"), Err("unknown key 'f25' in 'f25'".into()));
    }

    #[test]
    fn characters() {
        assert_eq!(char_key('a'), Some((0x04, false)));
        assert_eq!(char_key('Z'), Some((0x1D, true)));
        assert_eq!(char_key('\r'), Some((0x28, false)));
        assert_eq!(char_key('"'), Some((0x34, true)));
        assert_eq!(char_key('—'), None);
    }
}
