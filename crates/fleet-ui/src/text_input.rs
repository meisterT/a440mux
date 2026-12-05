//! Reusable single-line text input with cursor navigation, word deletion, and windowed rendering.

use winit::keyboard::{Key, NamedKey};

#[derive(Debug, Default, Clone)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize,
}

impl TextInput {
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    pub fn insert(&mut self, ins: &str) {
        let len = self.text.chars().count();
        let idx = self.cursor.min(len);
        let b = char_to_byte_idx(&self.text, idx);
        self.text.insert_str(b, ins);
        self.cursor = idx + ins.chars().count();
    }

    pub fn backspace(&mut self) -> bool {
        let len = self.text.chars().count();
        let idx = self.cursor.min(len);
        if idx == 0 {
            return false;
        }
        let b0 = char_to_byte_idx(&self.text, idx - 1);
        let b1 = char_to_byte_idx(&self.text, idx);
        self.text.drain(b0..b1);
        self.cursor = idx - 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        let len = self.text.chars().count();
        let idx = self.cursor.min(len);
        if idx >= len {
            return false;
        }
        let b0 = char_to_byte_idx(&self.text, idx);
        let b1 = char_to_byte_idx(&self.text, idx + 1);
        self.text.drain(b0..b1);
        true
    }

    pub fn delete_word(&mut self) -> bool {
        let chars: Vec<char> = self.text.chars().collect();
        let idx = self.cursor.min(chars.len());
        if idx == 0 {
            return false;
        }
        let mut i = idx;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let b0 = char_to_byte_idx(&self.text, i);
        let b1 = char_to_byte_idx(&self.text, idx);
        self.text.drain(b0..b1);
        self.cursor = i;
        true
    }

    /// Handle standard single-line editing keys. Returns `Some(text_modified)` if consumed,
    /// or `None` if the key is not an editing key (e.g., `Enter`, `Escape`, `ArrowUp`/`Down`).
    pub fn handle_key(&mut self, key: &Key, ctrl: bool, text: Option<&str>) -> Option<bool> {
        match key {
            Key::Named(NamedKey::Backspace) => Some(self.backspace()),
            Key::Named(NamedKey::Delete) => Some(self.delete()),
            Key::Named(NamedKey::ArrowLeft) => {
                self.cursor = self.cursor.saturating_sub(1);
                Some(false)
            }
            Key::Named(NamedKey::ArrowRight) => {
                self.cursor = (self.cursor + 1).min(self.text.chars().count());
                Some(false)
            }
            Key::Named(NamedKey::Home) => {
                self.cursor = 0;
                Some(false)
            }
            Key::Named(NamedKey::End) => {
                self.move_end();
                Some(false)
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("w") => Some(self.delete_word()),
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("u") => {
                let changed = !self.text.is_empty();
                self.clear();
                Some(changed)
            }
            _ if !ctrl => {
                if let Some(t) = text
                    && !t.is_empty()
                    && !t.chars().any(|c| c.is_control())
                {
                    self.insert(t);
                    return Some(true);
                }
                None
            }
            _ => None,
        }
    }

    /// Format `prefix + windowed(text with cursor ▏) + suffix` so long inputs horizontally scroll around the cursor.
    pub fn format_windowed(&self, prefix: &str, suffix: &str, max_chars: usize) -> String {
        let chars: Vec<char> = self.text.chars().collect();
        let idx = self.cursor.min(chars.len());
        let prefix_len = prefix.chars().count();
        let suffix_len = suffix.chars().count();
        let budget = max_chars.saturating_sub(prefix_len + suffix_len + 1);

        if budget < 4 || chars.len() <= budget {
            let mut out = String::with_capacity(prefix.len() + self.text.len() + suffix.len() + 4);
            out.push_str(prefix);
            out.extend(&chars[..idx]);
            out.push('▏');
            out.extend(&chars[idx..]);
            out.push_str(suffix);
            return out;
        }

        let half = budget / 2;
        let mut start = idx.saturating_sub(half);
        let mut end = (start + budget).min(chars.len());
        if end - start < budget {
            start = end.saturating_sub(budget);
        }
        let has_left = start > 0;
        let has_right = end < chars.len();
        if has_left && end - start > 2 {
            start += 1;
        }
        if has_right && end - start > 2 {
            end -= 1;
        }

        let mut out = String::with_capacity(prefix.len() + budget + suffix.len() + 12);
        out.push_str(prefix);
        if has_left {
            out.push('…');
        }
        let rel_idx = idx.clamp(start, end);
        out.extend(&chars[start..rel_idx]);
        out.push('▏');
        out.extend(&chars[rel_idx..end]);
        if has_right {
            out.push('…');
        }
        out.push_str(suffix);
        out
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}
