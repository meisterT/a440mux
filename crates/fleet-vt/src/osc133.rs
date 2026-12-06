//! Streaming OSC 133 shell integration parser and heuristic prompt fallback.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommandPhase {
    #[default]
    Unknown,
    /// Prompt is being rendered (`OSC 133 ; A`).
    Prompt,
    /// User is entering a command (`OSC 133 ; B`).
    Input,
    /// Command is actively executing (`OSC 133 ; C`).
    Executing,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellIntegrationState {
    pub phase: CommandPhase,
    pub last_exit_code: Option<i32>,
    pub waiting_for_password: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Ground,
    Esc,
    Csi,
    OscPayload,
    OscEsc,
}

/// Streaming byte-by-byte parser for OSC 133 semantic prompt markers and O(1) active-line heuristics.
#[derive(Debug, Clone)]
pub struct Osc133Tracker {
    state: ParserState,
    buf: Vec<u8>,
    csi_buf: Vec<u8>,
    line_buf: Vec<u8>,
    pub integration: ShellIntegrationState,
}

impl Default for Osc133Tracker {
    fn default() -> Self {
        Self {
            state: ParserState::Ground,
            buf: Vec::with_capacity(64),
            csi_buf: Vec::with_capacity(32),
            line_buf: Vec::with_capacity(128),
            integration: ShellIntegrationState::default(),
        }
    }
}

impl Osc133Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear transient stream state on SSH reconnect without retaining stale prompts or partial escapes.
    pub fn reset_transient(&mut self) {
        self.state = ParserState::Ground;
        self.buf.clear();
        self.csi_buf.clear();
        self.line_buf.clear();
        self.integration.waiting_for_password = false;
        self.integration.phase = CommandPhase::Unknown;
        self.integration.last_exit_code = None;
    }

    pub fn feed(&mut self, data: &[u8]) {
        for &b in data {
            match self.state {
                ParserState::Ground => match b {
                    0x1b => self.state = ParserState::Esc,
                    b'\r' | b'\n' => {
                        self.line_buf.clear();
                    }
                    0x08 | 0x7f => {
                        // Pop one UTF-8 codepoint on backspace
                        while let Some(last) = self.line_buf.pop() {
                            if (last & 0b1100_0000) != 0b1000_0000 {
                                break;
                            }
                        }
                    }
                    b if b >= 0x20 && self.line_buf.len() < 256 => {
                        self.line_buf.push(b);
                    }
                    _ => {}
                },
                ParserState::Esc => match b {
                    b']' => {
                        self.buf.clear();
                        self.state = ParserState::OscPayload;
                    }
                    b'[' => {
                        self.csi_buf.clear();
                        self.state = ParserState::Csi;
                    }
                    0x1b => self.state = ParserState::Esc,
                    _ => self.state = ParserState::Ground,
                },
                ParserState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        // Erase-in-line / erase-in-display clears the tracked line fragment
                        if matches!(b, b'J' | b'K')
                            && (self.csi_buf.is_empty()
                                || self.csi_buf == b"2"
                                || self.csi_buf == b"1")
                        {
                            self.line_buf.clear();
                        }
                        self.state = ParserState::Ground;
                    } else if b == 0x1b {
                        self.state = ParserState::Esc;
                    } else if self.csi_buf.len() < 32 {
                        self.csi_buf.push(b);
                    }
                }
                ParserState::OscPayload => {
                    if b == 0x07 {
                        self.handle_osc();
                        self.state = ParserState::Ground;
                    } else if b == 0x1b {
                        self.state = ParserState::OscEsc;
                    } else if self.buf.len() < 512 {
                        self.buf.push(b);
                    }
                }
                ParserState::OscEsc => {
                    if b == b'\\' {
                        self.handle_osc();
                        self.state = ParserState::Ground;
                    } else {
                        // Aborted OSC, treat as new ESC sequence
                        self.buf.clear();
                        if b == b']' {
                            self.state = ParserState::OscPayload;
                        } else if b == b'[' {
                            self.csi_buf.clear();
                            self.state = ParserState::Csi;
                        } else {
                            self.state = ParserState::Ground;
                        }
                    }
                }
            }
        }
        let line = String::from_utf8_lossy(&self.line_buf).into_owned();
        self.update_heuristics(&line);
    }

    fn handle_osc(&mut self) {
        let Ok(text) = std::str::from_utf8(&self.buf) else {
            return;
        };
        let Some(rest) = text.strip_prefix("133;") else {
            return;
        };

        let mut parts = rest.split(';');
        let Some(kind) = parts.next() else {
            return;
        };

        match kind {
            "A" => {
                self.integration.phase = CommandPhase::Prompt;
                self.integration.waiting_for_password = false;
            }
            "B" => {
                self.integration.phase = CommandPhase::Input;
                self.integration.waiting_for_password = false;
            }
            "C" => {
                self.integration.phase = CommandPhase::Executing;
                self.integration.waiting_for_password = false;
            }
            "D" => {
                self.integration.phase = CommandPhase::Prompt;
                self.integration.waiting_for_password = false;
                if let Some(code_str) = parts.next()
                    && let Ok(code) = code_str.trim().parse::<i32>()
                {
                    self.integration.last_exit_code = Some(code);
                }
            }
            _ => {}
        }
    }

    /// Detect password prompts from the current active line.
    pub fn update_heuristics(&mut self, current_line: &str) {
        let lower = current_line.trim_end().to_ascii_lowercase();
        self.integration.waiting_for_password = lower.ends_with("password:")
            || lower.contains("[sudo] password for")
            || lower.ends_with("passphrase:")
            || (lower.contains("enter passphrase for") && lower.ends_with(':'));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_continuation_bytes_do_not_corrupt_osc_state() {
        let mut tracker = Osc133Tracker::new();
        // '❯' (E2 9D AF) contains 0x9D, '✓' (E2 9C 93) contains 0x9C
        tracker.feed("✓ ~/work ❯ sudo ls\r\n[sudo] password for alice: ".as_bytes());
        assert!(tracker.integration.waiting_for_password);
    }
}
