//! Asking the user for passwords, key passphrases and other login answers.

use std::path::PathBuf;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialPurpose {
    Password,
    KeyPassphrase(PathBuf),
    /// Questions chosen by the server (keyboard-interactive), such as a one-time code.
    ServerQuestions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialField {
    pub label: String,
    /// Whether the typed text may be shown.
    pub echo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRequest {
    pub alias: String,
    pub user: String,
    pub hostname: String,
    pub port: u16,
    pub purpose: CredentialPurpose,
    /// Text from the server, cleaned of control characters. The server can write anything here.
    pub instructions: String,
    pub fields: Vec<CredentialField>,
    /// The previous answer was not accepted.
    pub retry: bool,
    /// Whether the answer may be used for the other hosts too.
    pub reusable: bool,
}

/// The user's reaction to a [`CredentialRequest`].
pub enum CredentialReply {
    /// One value per field.
    Answer {
        values: Vec<Zeroizing<String>>,
        /// Try the same answer on other hosts with this user name, once this host accepted it.
        reuse: bool,
    },
    Skip {
        /// Also skip every other host that is waiting to ask.
        all: bool,
    },
}

#[async_trait]
pub trait CredentialPrompt: Send + Sync {
    async fn ask(&self, request: CredentialRequest) -> CredentialReply;
}

/// Never asks: only keys and preconfigured passwords can log in.
pub struct NoCredentialPrompt;

#[async_trait]
impl CredentialPrompt for NoCredentialPrompt {
    async fn ask(&self, _request: CredentialRequest) -> CredentialReply {
        CredentialReply::Skip { all: false }
    }
}

/// A request on its way to the UI. Dropping it counts as skipping.
pub struct CredentialChallenge {
    pub request: CredentialRequest,
    pub reply: oneshot::Sender<CredentialReply>,
}

/// `CredentialPrompt` implementation that sends requests over a channel to a UI layer.
pub struct ChannelCredentialPrompt {
    tx: mpsc::UnboundedSender<CredentialChallenge>,
}

impl ChannelCredentialPrompt {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<CredentialChallenge>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }
}

#[async_trait]
impl CredentialPrompt for ChannelCredentialPrompt {
    async fn ask(&self, request: CredentialRequest) -> CredentialReply {
        let (reply, answer) = oneshot::channel();
        let _ = self.tx.send(CredentialChallenge { request, reply });
        answer.await.unwrap_or(CredentialReply::Skip { all: false })
    }
}
