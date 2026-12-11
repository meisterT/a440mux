//! Native async SSH transport backed by `russh`.

use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use russh::client;
use russh::keys::agent::client::AgentClient;
use russh::keys::{PrivateKeyWithHashAlg, PublicKey};
use russh::{ChannelMsg, Disconnect};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::known_hosts::{HostKeyStatus, KnownHosts};
use crate::ssh_config::SshConfig;
use crate::{
    AuthConfig, ConnectionSpec, HostKeyDecision, HostKeyPrompt, PtySize, Transport, TransportError,
    TransportEvent, TransportHandle, TransportSession,
};

const MAX_PROXY_JUMP_HOPS: usize = 8;

#[derive(Clone)]
pub struct SshTransport {
    pub known_hosts: KnownHosts,
    pub host_key_prompt: Arc<dyn HostKeyPrompt>,
    pub auth: AuthConfig,
    pub ssh_config: SshConfig,
}

impl SshTransport {
    pub fn new(
        known_hosts: KnownHosts,
        host_key_prompt: Arc<dyn HostKeyPrompt>,
        auth: AuthConfig,
    ) -> Self {
        Self {
            known_hosts,
            host_key_prompt,
            auth,
            ssh_config: SshConfig::load_default(),
        }
    }

    pub fn with_ssh_config(mut self, ssh_config: SshConfig) -> Self {
        self.ssh_config = ssh_config;
        self
    }

    fn known_hosts_for(&self, spec: &ConnectionSpec) -> KnownHosts {
        if let Some(path) = &spec.user_known_hosts_file {
            KnownHosts::open(path.clone())
        } else {
            self.known_hosts.clone()
        }
    }

    fn make_handler(&self, spec: &ConnectionSpec) -> ClientHandler {
        ClientHandler {
            host: spec.hostname.clone(),
            port: spec.port,
            known_hosts: self.known_hosts_for(spec),
            host_key_prompt: Arc::clone(&self.host_key_prompt),
        }
    }

    fn make_client_config(&self, spec: &ConnectionSpec) -> Arc<client::Config> {
        let mut config = client::Config::default();
        if spec.keepalive_interval_secs > 0 {
            config.keepalive_interval = Some(Duration::from_secs(spec.keepalive_interval_secs));
            config.keepalive_max = 3;
        }
        // Prefer host-key algorithms already saved in known_hosts for this host (matching OpenSSH),
        // so servers with older ECDSA/RSA entries negotiate their known key instead of failing.
        let saved = self
            .known_hosts_for(spec)
            .saved_key_algorithms(&spec.hostname, spec.port);
        if !saved.is_empty() {
            let defaults = config.preferred.key.as_ref();
            let mut reordered = Vec::with_capacity(defaults.len());
            for alg in defaults {
                let matches_saved = saved.iter().any(|s| {
                    s == alg
                        || (matches!(s, russh::keys::Algorithm::Rsa { .. })
                            && matches!(alg, russh::keys::Algorithm::Rsa { .. }))
                });
                if matches_saved {
                    reordered.push(alg.clone());
                }
            }
            for alg in defaults {
                if !reordered.contains(alg) {
                    reordered.push(alg.clone());
                }
            }
            config.preferred.key = std::borrow::Cow::Owned(reordered);
        }
        Arc::new(config)
    }

    /// Expand a `ProxyJump` list (including any nested `ProxyJump` defined on jump hosts in `~/.ssh/config`).
    fn resolve_jump_chain(
        &self,
        raw_jumps: &[String],
    ) -> Result<Vec<ConnectionSpec>, TransportError> {
        let mut chain = Vec::new();
        for raw in raw_jumps {
            self.expand_jump_hop(raw, &mut chain, 0)?;
        }
        Ok(chain)
    }

    fn expand_jump_hop(
        &self,
        raw: &str,
        out: &mut Vec<ConnectionSpec>,
        depth: usize,
    ) -> Result<(), TransportError> {
        if depth >= MAX_PROXY_JUMP_HOPS || out.len() >= MAX_PROXY_JUMP_HOPS {
            return Err(TransportError::ConnectFailed(format!(
                "ProxyJump chain exceeded maximum depth ({MAX_PROXY_JUMP_HOPS})"
            )));
        }
        let hop = parse_jump_spec(raw, &self.ssh_config);
        for nested in &hop.proxy_jump {
            self.expand_jump_hop(nested, out, depth + 1)?;
        }
        out.push(hop);
        Ok(())
    }
}

/// Format a `host:port` socket target, bracketing bare IPv6 literals (`[2001:db8::1]:22`).
fn format_socket_target(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Parse an OpenSSH destination (`[user@]host[:port]` or `[user@][ipv6]:port`)
/// and resolve it against `ssh_config`. Used for CLI hosts, Launcher `connect`, and `ProxyJump`.
pub fn parse_jump_spec(raw: &str, ssh_config: &SshConfig) -> ConnectionSpec {
    let trimmed = raw.trim();
    let (user_override, host_port) = match trimmed.rsplit_once('@') {
        Some((u, rest)) if !u.is_empty() && !rest.is_empty() => (Some(u.to_string()), rest),
        _ => (None, trimmed),
    };

    let (host_alias, port_override) = if let Some(rest) = host_port.strip_prefix('[') {
        if let Some((bracketed, after)) = rest.split_once(']') {
            let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
            (bracketed, port)
        } else {
            (host_port, None)
        }
    } else if let Some((h, p)) = host_port.rsplit_once(':')
        && !h.contains(':')
    {
        if let Ok(port) = p.parse::<u16>() {
            (h, Some(port))
        } else {
            (host_port, None)
        }
    } else {
        (host_port, None)
    };

    let mut spec = ConnectionSpec::from(ssh_config.resolve(host_alias));
    if let Some(u) = user_override {
        spec.user = u;
    }
    if let Some(p) = port_override {
        spec.port = p;
    }
    spec
}

struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: KnownHosts,
    host_key_prompt: Arc<dyn HostKeyPrompt>,
}

impl client::Handler for ClientHandler {
    type Error = TransportError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        match self
            .known_hosts
            .verify(&self.host, self.port, server_public_key)
        {
            HostKeyStatus::Trusted => Ok(true),
            HostKeyStatus::Unknown { fingerprint } => {
                match self
                    .host_key_prompt
                    .confirm_unknown_host(&self.host, self.port, &fingerprint)
                    .await
                {
                    HostKeyDecision::TrustAndSave => {
                        let _ = self.known_hosts.trust_and_save(
                            &self.host,
                            self.port,
                            server_public_key,
                        );
                        Ok(true)
                    }
                    HostKeyDecision::TrustOnce => Ok(true),
                    HostKeyDecision::Reject => Err(TransportError::HostKeyRejected {
                        host: self.host.clone(),
                        reason: format!("unknown host key rejected ({fingerprint})"),
                    }),
                }
            }
            HostKeyStatus::Mismatch {
                line,
                actual_fingerprint,
            } => Err(TransportError::HostKeyRejected {
                host: self.host.clone(),
                reason: format!(
                    "HOST KEY MISMATCH at known_hosts line {line}! actual={actual_fingerprint}"
                ),
            }),
        }
    }
}

enum SessionCommand {
    Write(Vec<u8>),
    Resize(PtySize),
    Close,
}

#[derive(Clone)]
struct SshHandle {
    tx: mpsc::UnboundedSender<SessionCommand>,
}

impl TransportHandle for SshHandle {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.tx
            .send(SessionCommand::Write(data.to_vec()))
            .map_err(|_| TransportError::Closed)
    }

    fn resize(&self, size: PtySize) -> Result<(), TransportError> {
        self.tx
            .send(SessionCommand::Resize(size))
            .map_err(|_| TransportError::Closed)
    }

    fn close(&self) -> Result<(), TransportError> {
        let _ = self.tx.send(SessionCommand::Close);
        Ok(())
    }
}

async fn authenticate_session(
    session: &mut client::Handle<ClientHandler>,
    spec: &ConnectionSpec,
    auth: &AuthConfig,
) -> Result<(), TransportError> {
    // 1. Try ssh-agent if SSH_AUTH_SOCK is present
    #[cfg(unix)]
    if auth.use_agent
        && let Ok(sock) = std::env::var("SSH_AUTH_SOCK")
        && let Ok(mut agent) = AgentClient::connect_uds(&sock).await
        && let Ok(identities) = agent.request_identities().await
    {
        let hash_alg = session
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();
        for pubkey in identities {
            if let Ok(res) = session
                .authenticate_publickey_with(&spec.user, pubkey, hash_alg, &mut agent)
                .await
                && res.success()
            {
                return Ok(());
            }
        }
    }

    // 2. Try configured identity files + standard defaults
    let mut candidate_keys: Vec<PathBuf> = spec.identity_files.clone();
    if candidate_keys.is_empty()
        && let Some(home) = dirs::home_dir()
    {
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let p = home.join(".ssh").join(name);
            if p.exists() {
                candidate_keys.push(p);
            }
        }
    }

    let hash_alg = session
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten();
    for key_path in candidate_keys {
        if !key_path.exists() {
            continue;
        }
        let key_res = russh::keys::load_secret_key(&key_path, None).or_else(|_| {
            if let Some(pass) = auth.passphrase.as_ref() {
                russh::keys::load_secret_key(&key_path, Some(pass.as_str()))
            } else {
                Err(russh::keys::Error::KeyIsEncrypted)
            }
        });
        if let Ok(key) = key_res {
            let key_with_hash = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
            if let Ok(res) = session
                .authenticate_publickey(&spec.user, key_with_hash)
                .await
                && res.success()
            {
                return Ok(());
            }
        }
    }

    // 3. Password fallback
    if let Some(password) = &auth.password {
        let pw: Zeroizing<String> = password.clone();
        let res = session
            .authenticate_password(&spec.user, pw.as_str())
            .await
            .map_err(|e| TransportError::AuthFailed(e.to_string()))?;
        if res.success() {
            return Ok(());
        }
    }

    // 4. None auth (useful for mock test servers)
    if auth.allow_none_auth
        && let Ok(res) = session.authenticate_none(&spec.user).await
        && res.success()
    {
        return Ok(());
    }

    Err(TransportError::AuthFailed(format!(
        "all authentication methods failed for {}@{}",
        spec.user, spec.hostname
    )))
}

/// Expand OpenSSH `ProxyCommand` tokens (`%%`, `%h`, `%p`, `%r`, `%n`).
pub fn expand_proxy_command(template: &str, spec: &ConnectionSpec) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('h') => out.push_str(&spec.hostname),
                Some('p') => out.push_str(&spec.port.to_string()),
                Some('r') => out.push_str(&spec.user),
                Some('n') => out.push_str(&spec.alias),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Async stream wrapping an OpenSSH `ProxyCommand` child process's stdin/stdout pipes.
struct ProxyCommandStream {
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    _child: tokio::process::Child,
}

impl ProxyCommandStream {
    fn spawn(template: &str, spec: &ConnectionSpec) -> Result<Self, TransportError> {
        let expanded = expand_proxy_command(template, spec);
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", &expanded]);
            c
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", &expanded]);
            c
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                TransportError::ConnectFailed(format!("ProxyCommand failed to spawn: {e}"))
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TransportError::ConnectFailed("ProxyCommand missing stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TransportError::ConnectFailed("ProxyCommand missing stdout".into()))?;
        Ok(Self {
            stdin,
            stdout,
            _child: child,
        })
    }
}

impl AsyncRead for ProxyCommandStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ProxyCommandStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

#[async_trait]
impl Transport for SshTransport {
    async fn connect(
        &self,
        spec: &ConnectionSpec,
        initial_size: PtySize,
    ) -> Result<TransportSession, TransportError> {
        let mut jump_sessions: Vec<client::Handle<ClientHandler>> = Vec::new();

        const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

        let session = if !spec.proxy_jump.is_empty() {
            let hops = self.resolve_jump_chain(&spec.proxy_jump)?;
            for (idx, hop) in hops.iter().enumerate() {
                let hop_cfg = self.make_client_config(hop);
                let hop_handler = self.make_handler(hop);
                let mut hop_session = if idx == 0 {
                    if let Some(proxy_cmd) = &hop.proxy_command {
                        let stream = ProxyCommandStream::spawn(proxy_cmd, hop)?;
                        client::connect_stream(hop_cfg, stream, hop_handler)
                            .await
                            .map_err(|e| {
                                TransportError::ConnectFailed(format!(
                                    "ProxyJump hop '{}' via ProxyCommand failed: {e}",
                                    hop.alias
                                ))
                            })?
                    } else {
                        let addr = format_socket_target(&hop.hostname, hop.port);
                        let tcp = tokio::time::timeout(
                            TCP_CONNECT_TIMEOUT,
                            tokio::net::TcpStream::connect(&addr),
                        )
                        .await
                        .map_err(|_| {
                            TransportError::ConnectFailed(format!(
                                "ProxyJump hop '{}' ({addr}) timed out",
                                hop.alias
                            ))
                        })?
                        .map_err(|e| {
                            TransportError::ConnectFailed(format!(
                                "ProxyJump hop '{}' ({addr}) failed: {e}",
                                hop.alias
                            ))
                        })?;
                        client::connect_stream(hop_cfg, tcp, hop_handler)
                            .await
                            .map_err(|e| {
                                TransportError::ConnectFailed(format!(
                                    "ProxyJump hop '{}' ({}:{}) failed: {e}",
                                    hop.alias, hop.hostname, hop.port
                                ))
                            })?
                    }
                } else {
                    let prev = jump_sessions.last().expect("previous jump session");
                    let tunnel = prev
                        .channel_open_direct_tcpip(&hop.hostname, hop.port as u32, "127.0.0.1", 0)
                        .await
                        .map_err(|e| {
                            TransportError::ConnectFailed(format!(
                                "ProxyJump direct-tcpip to '{}' ({}:{}) failed: {e}",
                                hop.alias, hop.hostname, hop.port
                            ))
                        })?;
                    client::connect_stream(hop_cfg, tunnel.into_stream(), hop_handler)
                        .await
                        .map_err(|e| {
                            TransportError::ConnectFailed(format!(
                                "ProxyJump hop '{}' handshake failed: {e}",
                                hop.alias
                            ))
                        })?
                };
                authenticate_session(&mut hop_session, hop, &self.auth).await?;
                jump_sessions.push(hop_session);
            }

            let last_jump = jump_sessions.last().expect("at least one jump session");
            let tunnel = last_jump
                .channel_open_direct_tcpip(&spec.hostname, spec.port as u32, "127.0.0.1", 0)
                .await
                .map_err(|e| {
                    TransportError::ConnectFailed(format!(
                        "ProxyJump direct-tcpip to target '{}:{}' failed: {e}",
                        spec.hostname, spec.port
                    ))
                })?;

            let target_cfg = self.make_client_config(spec);
            let target_handler = self.make_handler(spec);
            let mut s = client::connect_stream(target_cfg, tunnel.into_stream(), target_handler)
                .await
                .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
            authenticate_session(&mut s, spec, &self.auth).await?;
            s
        } else if let Some(proxy_cmd) = &spec.proxy_command {
            let config = self.make_client_config(spec);
            let handler = self.make_handler(spec);
            let stream = ProxyCommandStream::spawn(proxy_cmd, spec)?;
            let mut s = client::connect_stream(config, stream, handler)
                .await
                .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
            authenticate_session(&mut s, spec, &self.auth).await?;
            s
        } else {
            let config = self.make_client_config(spec);
            let handler = self.make_handler(spec);
            let addr = format_socket_target(&spec.hostname, spec.port);
            let tcp =
                tokio::time::timeout(TCP_CONNECT_TIMEOUT, tokio::net::TcpStream::connect(&addr))
                    .await
                    .map_err(|_| {
                        TransportError::ConnectFailed(format!("connection to {addr} timed out"))
                    })?
                    .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
            let mut s = client::connect_stream(config, tcp, handler)
                .await
                .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
            authenticate_session(&mut s, spec, &self.auth).await?;
            s
        };

        let mut channel = session
            .channel_open_session()
            .await
            .map_err(|e| TransportError::Protocol(e.to_string()))?;

        channel
            .request_pty(
                false,
                "xterm-256color",
                initial_size.cols as u32,
                initial_size.rows as u32,
                initial_size.pixel_width as u32,
                initial_size.pixel_height as u32,
                &[],
            )
            .await
            .map_err(|e| TransportError::Protocol(e.to_string()))?;

        channel
            .request_shell(false)
            .await
            .map_err(|e| TransportError::Protocol(e.to_string()))?;

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
        let (evt_tx, evt_rx) = mpsc::unbounded_channel::<TransportEvent>();

        tokio::spawn(async move {
            // Keep intermediate ProxyJump sessions alive until the target session terminates.
            let _keep_jumps_alive = jump_sessions;
            loop {
                tokio::select! {
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            SessionCommand::Write(bytes) => {
                                if let Err(e) = channel.data(&bytes[..]).await {
                                    let _ = evt_tx.send(TransportEvent::Disconnected(Some(e.to_string())));
                                    break;
                                }
                            }
                            SessionCommand::Resize(sz) => {
                                let _ = channel.window_change(
                                    sz.cols as u32,
                                    sz.rows as u32,
                                    sz.pixel_width as u32,
                                    sz.pixel_height as u32,
                                ).await;
                            }
                            SessionCommand::Close => {
                                let _ = channel.eof().await;
                                let _ = session.disconnect(Disconnect::ByApplication, "closed", "en").await;
                                let _ = evt_tx.send(TransportEvent::Disconnected(None));
                                break;
                            }
                        }
                    }
                    msg = channel.wait() => {
                        match msg {
                            Some(ChannelMsg::Data { data }) => {
                                if evt_tx.send(TransportEvent::Data(data.to_vec())).is_err() {
                                    break;
                                }
                            }
                            Some(ChannelMsg::ExtendedData { data, .. }) => {
                                if evt_tx.send(TransportEvent::Data(data.to_vec())).is_err() {
                                    break;
                                }
                            }
                            Some(ChannelMsg::ExitStatus { exit_status }) => {
                                let _ = evt_tx.send(TransportEvent::ExitStatus(exit_status));
                            }
                            Some(ChannelMsg::Eof) => {}
                            Some(ChannelMsg::Close) | None => {
                                let _ = evt_tx.send(TransportEvent::Disconnected(None));
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        Ok(TransportSession {
            handle: Arc::new(SshHandle { tx: cmd_tx }),
            events: evt_rx,
        })
    }
}
