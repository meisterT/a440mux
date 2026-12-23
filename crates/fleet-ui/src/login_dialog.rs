//! The dialog that asks for a password, a key passphrase or answers to a server's questions.

use std::time::{Duration, Instant};

use fleet_transport::{
    CredentialChallenge, CredentialPurpose, CredentialReply, CredentialRequest, Zeroizing,
};
use winit::keyboard::{Key, NamedKey};

use crate::text_input::TextInput;

/// The dialog can pop up while the user is typing into a terminal. Keys pressed this early were
/// not meant for it.
const IGNORE_KEYS_FOR: Duration = Duration::from_millis(350);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum LoginAction {
    Submit { reuse: bool },
    Skip { all: bool },
    Paste,
}

pub(crate) struct LoginDialog {
    challenge: CredentialChallenge,
    pub(crate) inputs: Vec<TextInput>,
    pub(crate) active: usize,
    shown_at: Instant,
}

impl LoginDialog {
    pub(crate) fn new(challenge: CredentialChallenge) -> Self {
        let fields = challenge.request.fields.len();
        Self {
            challenge,
            inputs: vec![TextInput::default(); fields],
            active: 0,
            shown_at: Instant::now(),
        }
    }

    pub(crate) fn request(&self) -> &CredentialRequest {
        &self.challenge.request
    }

    /// Whether nobody waits for the answer any more.
    pub(crate) fn is_stale(&self) -> bool {
        self.challenge.reply.is_closed()
    }

    #[cfg(test)]
    pub(crate) fn end_grace_period(&mut self) {
        self.shown_at -= IGNORE_KEYS_FOR;
    }

    /// Edit the fields. Returns what to do if the key asks for more than that.
    pub(crate) fn handle_key(
        &mut self,
        key: &Key,
        ctrl: bool,
        shift: bool,
        text: Option<&str>,
        repeat: bool,
    ) -> Option<LoginAction> {
        if self.shown_at.elapsed() < IGNORE_KEYS_FOR {
            return None;
        }
        let last = self.inputs.len().saturating_sub(1);
        match key {
            Key::Named(NamedKey::Escape) if !repeat => {
                return Some(LoginAction::Skip { all: shift });
            }
            Key::Named(NamedKey::Enter) if !repeat => {
                if self.active < last && !ctrl {
                    self.active += 1;
                } else {
                    let reuse = ctrl && self.request().reusable;
                    return Some(LoginAction::Submit { reuse });
                }
            }
            Key::Named(NamedKey::Tab) if shift => self.active = self.active.saturating_sub(1),
            Key::Named(NamedKey::ArrowUp) => self.active = self.active.saturating_sub(1),
            Key::Named(NamedKey::Tab | NamedKey::ArrowDown) => {
                self.active = (self.active + 1).min(last);
            }
            Key::Character(c) if ctrl && c.eq_ignore_ascii_case("v") => {
                return (!repeat).then_some(LoginAction::Paste);
            }
            _ => {
                if let Some(input) = self.inputs.get_mut(self.active) {
                    input.handle_key(key, ctrl, text);
                }
            }
        }
        None
    }

    /// Insert pasted text, without the line break that often comes along with a copied password.
    pub(crate) fn paste(&mut self, text: &str) {
        let line = text.trim_end_matches(['\r', '\n']);
        if let Some(input) = self.inputs.get_mut(self.active)
            && !line.contains(|c: char| c.is_control())
        {
            input.insert(line);
        }
    }

    /// Hand the answer to the waiting login. Paste is not an answer and changes nothing.
    pub(crate) fn finish(self, action: LoginAction) {
        let values = self
            .inputs
            .into_iter()
            .map(|input| Zeroizing::new(input.text));
        let reply = match action {
            LoginAction::Submit { reuse } => CredentialReply::Answer {
                values: values.collect(),
                reuse,
            },
            LoginAction::Skip { all } => {
                // Collected all the same, to wipe what was typed.
                drop(values.collect::<Vec<_>>());
                CredentialReply::Skip { all }
            }
            LoginAction::Paste => return,
        };
        let _ = self.challenge.reply.send(reply);
    }

    pub(crate) fn title(&self) -> String {
        let r = self.request();
        match &r.purpose {
            CredentialPurpose::Password => format!("Password for {}@{}", r.user, r.alias),
            CredentialPurpose::KeyPassphrase(path) => {
                format!("Passphrase for key {}", path.display())
            }
            CredentialPurpose::ServerQuestions => format!("Log in as {}@{}", r.user, r.alias),
        }
    }

    pub(crate) fn note(&self) -> Option<&'static str> {
        match self.request().purpose {
            CredentialPurpose::KeyPassphrase(_) => {
                Some("The key stays unlocked for all hosts until a440mux quits.")
            }
            _ => None,
        }
    }

    pub(crate) fn buttons(&self) -> Vec<(&'static str, LoginAction)> {
        let submit = match self.request().purpose {
            CredentialPurpose::KeyPassphrase(_) => "Unlock (Enter)",
            _ => "Log in (Enter)",
        };
        let mut buttons = vec![(submit, LoginAction::Submit { reuse: false })];
        if self.request().reusable {
            let action = LoginAction::Submit { reuse: true };
            buttons.push(("Use for all hosts (Ctrl+Enter)", action));
        }
        buttons.push(("Skip (Esc)", LoginAction::Skip { all: false }));
        buttons.push(("Skip all (Shift+Esc)", LoginAction::Skip { all: true }));
        buttons
    }

    /// What to show in field `i`: hidden answers as dots, and the cursor only in the active one.
    pub(crate) fn field_text(&self, i: usize, max_chars: usize) -> String {
        let input = &self.inputs[i];
        let hidden = !self.request().fields[i].echo;
        let shown = if hidden {
            TextInput {
                text: "•".repeat(input.text.chars().count()),
                cursor: input.cursor,
            }
        } else {
            input.clone()
        };
        if i == self.active {
            shown.format_windowed("", "", max_chars)
        } else {
            shown.text.chars().take(max_chars).collect()
        }
    }
}
