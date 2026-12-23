//! Key mapping from `winit` logical keys to `libghostty-vt` key encoder and raw VT fallback.

use fleet_core::{FleetManager, SessionId};
use ghostty_vt_sys as gsys;
use winit::keyboard::{Key, ModifiersState, NamedKey};

pub(crate) fn ghostty_mods(mods: ModifiersState) -> gsys::GhosttyMods {
    let mut out: gsys::GhosttyMods = 0;
    for (held, flag) in [
        (mods.shift_key(), gsys::GHOSTTY_MODS_SHIFT),
        (mods.control_key(), gsys::GHOSTTY_MODS_CTRL),
        (mods.alt_key(), gsys::GHOSTTY_MODS_ALT),
        (mods.super_key(), gsys::GHOSTTY_MODS_SUPER),
    ] {
        if held {
            out |= flag;
        }
    }
    out
}

/// Encode a keystroke against a specific session's active terminal modes (application cursor, kitty keyboard, etc.).
pub fn encode_key_for_session(
    fleet: &FleetManager,
    id: SessionId,
    key: &Key,
    unshifted_key: Option<&Key>,
    mods: ModifiersState,
    text: Option<&str>,
    repeat: bool,
) -> Vec<u8> {
    if let Some(gkey) = map_winit_to_ghostty_key(key) {
        let gmods = ghostty_mods(mods);
        let clean_utf8 = text.filter(|t| !t.chars().any(|c| c.is_control()));
        let unshifted_cp = match unshifted_key.unwrap_or(key) {
            Key::Character(c) => c.chars().next(),
            _ => None,
        };
        let shifted_cp = match key {
            Key::Character(c) => c.chars().next(),
            _ => None,
        };
        let mut consumed_mods: gsys::GhosttyMods = 0;
        if clean_utf8.is_some() && mods.shift_key() && unshifted_cp != shifted_cp {
            consumed_mods |= gsys::GHOSTTY_MODS_SHIFT;
        }
        if let Some(session) = fleet.session(id)
            && let Ok(encoded) = session.inner.lock().unwrap().terminal.encode_key(
                gkey,
                gmods,
                consumed_mods,
                clean_utf8,
                unshifted_cp,
                repeat,
            )
            && !encoded.is_empty()
        {
            return encoded;
        }
    }
    encode_raw_key(key, mods, text)
}

pub fn map_winit_to_ghostty_key(key: &Key) -> Option<gsys::GhosttyKey> {
    match key {
        Key::Named(NamedKey::Enter) => Some(gsys::GHOSTTY_KEY_ENTER),
        Key::Named(NamedKey::Backspace) => Some(gsys::GHOSTTY_KEY_BACKSPACE),
        Key::Named(NamedKey::Tab) => Some(gsys::GHOSTTY_KEY_TAB),
        Key::Named(NamedKey::Escape) => Some(gsys::GHOSTTY_KEY_ESCAPE),
        Key::Named(NamedKey::Space) => Some(gsys::GHOSTTY_KEY_SPACE),
        Key::Named(NamedKey::Delete) => Some(gsys::GHOSTTY_KEY_DELETE),
        Key::Named(NamedKey::Insert) => Some(gsys::GHOSTTY_KEY_INSERT),
        Key::Named(NamedKey::Home) => Some(gsys::GHOSTTY_KEY_HOME),
        Key::Named(NamedKey::End) => Some(gsys::GHOSTTY_KEY_END),
        Key::Named(NamedKey::PageUp) => Some(gsys::GHOSTTY_KEY_PAGE_UP),
        Key::Named(NamedKey::PageDown) => Some(gsys::GHOSTTY_KEY_PAGE_DOWN),
        Key::Named(NamedKey::ArrowUp) => Some(gsys::GHOSTTY_KEY_ARROW_UP),
        Key::Named(NamedKey::ArrowDown) => Some(gsys::GHOSTTY_KEY_ARROW_DOWN),
        Key::Named(NamedKey::ArrowLeft) => Some(gsys::GHOSTTY_KEY_ARROW_LEFT),
        Key::Named(NamedKey::ArrowRight) => Some(gsys::GHOSTTY_KEY_ARROW_RIGHT),
        Key::Named(NamedKey::F1) => Some(gsys::GHOSTTY_KEY_F1),
        Key::Named(NamedKey::F2) => Some(gsys::GHOSTTY_KEY_F2),
        Key::Named(NamedKey::F3) => Some(gsys::GHOSTTY_KEY_F3),
        Key::Named(NamedKey::F4) => Some(gsys::GHOSTTY_KEY_F4),
        Key::Named(NamedKey::F5) => Some(gsys::GHOSTTY_KEY_F5),
        Key::Named(NamedKey::F6) => Some(gsys::GHOSTTY_KEY_F6),
        Key::Named(NamedKey::F7) => Some(gsys::GHOSTTY_KEY_F7),
        Key::Named(NamedKey::F8) => Some(gsys::GHOSTTY_KEY_F8),
        Key::Named(NamedKey::F9) => Some(gsys::GHOSTTY_KEY_F9),
        Key::Named(NamedKey::F10) => Some(gsys::GHOSTTY_KEY_F10),
        Key::Named(NamedKey::F11) => Some(gsys::GHOSTTY_KEY_F11),
        Key::Named(NamedKey::F12) => Some(gsys::GHOSTTY_KEY_F12),
        Key::Character(c) if c.len() == 1 => {
            let b = c.as_bytes()[0];
            let lower = b.to_ascii_lowercase();
            if lower.is_ascii_lowercase() {
                Some(gsys::GHOSTTY_KEY_A + (lower - b'a') as gsys::GhosttyKey)
            } else if b.is_ascii_digit() {
                Some(gsys::GHOSTTY_KEY_DIGIT_0 + (b - b'0') as gsys::GhosttyKey)
            } else {
                match b {
                    b'`' | b'~' => Some(gsys::GHOSTTY_KEY_BACKQUOTE),
                    b'\\' | b'|' => Some(gsys::GHOSTTY_KEY_BACKSLASH),
                    b'[' | b'{' => Some(gsys::GHOSTTY_KEY_BRACKET_LEFT),
                    b']' | b'}' => Some(gsys::GHOSTTY_KEY_BRACKET_RIGHT),
                    b',' | b'<' => Some(gsys::GHOSTTY_KEY_COMMA),
                    b'=' | b'+' => Some(gsys::GHOSTTY_KEY_EQUAL),
                    b'-' | b'_' => Some(gsys::GHOSTTY_KEY_MINUS),
                    b'.' | b'>' => Some(gsys::GHOSTTY_KEY_PERIOD),
                    b'\'' | b'"' => Some(gsys::GHOSTTY_KEY_QUOTE),
                    b';' | b':' => Some(gsys::GHOSTTY_KEY_SEMICOLON),
                    b'/' | b'?' => Some(gsys::GHOSTTY_KEY_SLASH),
                    _ => None,
                }
            }
        }
        _ => None,
    }
}

pub fn encode_raw_key(key: &Key, mods: ModifiersState, text: Option<&str>) -> Vec<u8> {
    let ctrl = mods.control_key();
    let alt = mods.alt_key();

    if ctrl {
        let ctrl_byte: Option<u8> = match key {
            Key::Named(NamedKey::Space) => Some(0x00),
            Key::Character(c) => c.chars().next().and_then(|ch| {
                let lower = ch.to_ascii_lowercase();
                if lower.is_ascii_lowercase() {
                    Some((lower as u8) - b'a' + 1)
                } else {
                    match ch {
                        '@' | ' ' | '2' => Some(0x00),
                        '[' | '3' => Some(0x1b),
                        '\\' | '|' | '4' => Some(0x1c),
                        ']' | '5' => Some(0x1d),
                        '^' | '6' => Some(0x1e),
                        '_' | '/' | '7' => Some(0x1f),
                        '8' => Some(0x7f),
                        _ => None,
                    }
                }
            }),
            _ => None,
        };
        if let Some(b) = ctrl_byte {
            return if alt { vec![0x1b, b] } else { vec![b] };
        }
    }

    let seq: Option<&[u8]> = match key {
        Key::Named(NamedKey::Enter) => Some(b"\r"),
        Key::Named(NamedKey::Backspace) => Some(b"\x7f"),
        Key::Named(NamedKey::Tab) => Some(b"\t"),
        Key::Named(NamedKey::Escape) => Some(b"\x1b"),
        Key::Named(NamedKey::ArrowUp) => Some(b"\x1b[A"),
        Key::Named(NamedKey::ArrowDown) => Some(b"\x1b[B"),
        Key::Named(NamedKey::ArrowRight) => Some(b"\x1b[C"),
        Key::Named(NamedKey::ArrowLeft) => Some(b"\x1b[D"),
        Key::Named(NamedKey::Home) => Some(b"\x1b[H"),
        Key::Named(NamedKey::End) => Some(b"\x1b[F"),
        Key::Named(NamedKey::Delete) => Some(b"\x1b[3~"),
        Key::Named(NamedKey::PageUp) => Some(b"\x1b[5~"),
        Key::Named(NamedKey::PageDown) => Some(b"\x1b[6~"),
        _ => None,
    };

    if let Some(bytes) = seq {
        return bytes.to_vec();
    }

    if let Some(t) = text
        && !t.is_empty()
    {
        let mut out = Vec::with_capacity(t.len() + 1);
        if alt {
            out.push(0x1b);
        }
        out.extend_from_slice(t.as_bytes());
        return out;
    }
    Vec::new()
}
