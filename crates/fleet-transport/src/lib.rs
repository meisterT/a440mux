pub mod known_hosts;
pub mod local_pty;
pub mod mock_server;
pub mod ssh;
pub mod ssh_config;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

pub use known_hosts::{HostKeyStatus, KnownHosts};
pub use local_pty::LocalPtyTransport;
pub use ssh::SshTransport;
pub use ssh_config::{ResolvedHost, SshConfig};

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("connection failed: {0}")]
    ConnectFailed(String),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("host key rejected for {host}: {reason}")]
    HostKeyRejected { host: String, reason: String },
    #[error("SSH protocol error: {0}")]
    Protocol(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("transport session is closed")]
    Closed,
}

impl From<russh::Error> for TransportError {
    fn from(e: russh::Error) -> Self {
        TransportError::Protocol(e.to_string())
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectionSpec {
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Vec<String>,
    pub proxy_command: Option<String>,
    pub user_known_hosts_file: Option<PathBuf>,
    pub keepalive_interval_secs: u64,
}

impl From<ResolvedHost> for ConnectionSpec {
    fn from(r: ResolvedHost) -> Self {
        Self {
            alias: r.alias,
            hostname: r.hostname,
            port: r.port,
            user: r.user,
            identity_files: r.identity_files,
            proxy_jump: r.proxy_jump,
            proxy_command: r.proxy_command,
            user_known_hosts_file: r.user_known_hosts_file,
            keepalive_interval_secs: r.server_alive_interval,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub use_agent: bool,
    pub passphrase: Option<Zeroizing<String>>,
    pub password: Option<Zeroizing<String>>,
    pub allow_none_auth: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            use_agent: true,
            passphrase: None,
            password: None,
            allow_none_auth: false,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum HostKeyDecision {
    TrustAndSave,
    TrustOnce,
    Reject,
}

#[async_trait]
pub trait HostKeyPrompt: Send + Sync {
    async fn confirm_unknown_host(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
    ) -> HostKeyDecision;
}

/// Trust-on-first-use policy (only for automated tests or explicit user opt-in).
pub struct TrustOnFirstUse;

#[async_trait]
impl HostKeyPrompt for TrustOnFirstUse {
    async fn confirm_unknown_host(
        &self,
        _host: &str,
        _port: u16,
        _fingerprint: &str,
    ) -> HostKeyDecision {
        HostKeyDecision::TrustAndSave
    }
}

/// Interactive host-key verification challenge forwarded to a UI layer.
pub struct HostKeyChallenge {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub reply: tokio::sync::oneshot::Sender<HostKeyDecision>,
}

/// `HostKeyPrompt` implementation that sends challenges over a channel for interactive UI approval.
pub struct ChannelHostKeyPrompt {
    tx: mpsc::UnboundedSender<HostKeyChallenge>,
}

impl ChannelHostKeyPrompt {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<HostKeyChallenge>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }
}

#[async_trait]
impl HostKeyPrompt for ChannelHostKeyPrompt {
    async fn confirm_unknown_host(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
    ) -> HostKeyDecision {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let challenge = HostKeyChallenge {
            host: host.to_string(),
            port,
            fingerprint: fingerprint.to_string(),
            reply: reply_tx,
        };
        if self.tx.send(challenge).is_err() {
            return HostKeyDecision::Reject;
        }
        reply_rx.await.unwrap_or(HostKeyDecision::Reject)
    }
}

#[derive(Debug, Clone)]
pub enum TransportEvent {
    Data(Vec<u8>),
    ExitStatus(u32),
    Disconnected(Option<String>),
}

pub trait TransportHandle: Send + Sync {
    fn write(&self, data: &[u8]) -> Result<(), TransportError>;
    fn resize(&self, size: PtySize) -> Result<(), TransportError>;
    fn close(&self) -> Result<(), TransportError>;
}

pub struct TransportSession {
    pub handle: Arc<dyn TransportHandle>,
    pub events: mpsc::UnboundedReceiver<TransportEvent>,
}

#[async_trait]
pub trait Transport: Send + Sync {
    async fn connect(
        &self,
        spec: &ConnectionSpec,
        initial_size: PtySize,
    ) -> Result<TransportSession, TransportError>;
}
