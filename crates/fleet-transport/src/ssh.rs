//! Native async SSH transport backed by `russh`.

use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use russh::client;
use russh::keys::agent::client::AgentClient;
use russh::keys::{PrivateKeyWithHashAlg, PublicKey};
use russh::{ChannelMsg, Disconnect};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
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

    fn make_handler(
        &self,
        spec: &ConnectionSpec,
        prompt_waiting: Arc<AtomicUsize>,
    ) -> ClientHandler {
        ClientHandler {
            host: spec.hostname.clone(),
            port: spec.port,
            known_hosts: self.known_hosts_for(spec),
            host_key_prompt: Arc::clone(&self.host_key_prompt),
            prompt_waiting,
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

struct PromptWaitGuard(Arc<AtomicUsize>);

impl PromptWaitGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}

impl Drop for PromptWaitGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Enforce an SSH handshake timeout while pausing the timer whenever the interactive
/// host-key modal is open awaiting user input.
async fn handshake_with_timeout<F, T>(
    fut: F,
    prompt_waiting: Arc<AtomicUsize>,
    timeout: Duration,
    timeout_msg: String,
) -> Result<T, TransportError>
where
    F: std::future::Future<Output = Result<T, TransportError>>,
{
    tokio::pin!(fut);
    let mut elapsed = Duration::ZERO;
    let step = Duration::from_millis(500);
    loop {
        tokio::select! {
            res = &mut fut => return res,
            _ = tokio::time::sleep(step) => {
                if prompt_waiting.load(Ordering::Acquire) == 0 {
                    elapsed += step;
                    if elapsed >= timeout {
                        return Err(TransportError::ConnectFailed(timeout_msg));
                    }
                }
            }
        }
    }
}

struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: KnownHosts,
    host_key_prompt: Arc<dyn HostKeyPrompt>,
    prompt_waiting: Arc<AtomicUsize>,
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
                let decision = {
                    let _guard = PromptWaitGuard::enter(&self.prompt_waiting);
                    self.host_key_prompt
                        .confirm_unknown_host(&self.host, self.port, &fingerprint)
                        .await
                };
                match decision {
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

/// Reject shell metacharacters in `ProxyCommand` token values (CVE-2023-51385 hardening).
fn validate_proxy_token(label: &str, value: &str) -> Result<(), TransportError> {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(
                    c,
                    ';' | '|'
                        | '&'
                        | '$'
                        | '`'
                        | '('
                        | ')'
                        | '<'
                        | '>'
                        | '\\'
                        | '\''
                        | '"'
                        | '{'
                        | '}'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '!'
                        | '~'
                        | '#'
                )
        })
    {
        return Err(TransportError::ConnectFailed(format!(
            "refusing unsafe {label} '{value}' in ProxyCommand"
        )));
    }
    Ok(())
}

/// Expand OpenSSH `ProxyCommand` tokens (`%%`, `%h`, `%p`, `%r`, `%n`), rejecting shell metacharacters.
pub fn expand_proxy_command(
    template: &str,
    spec: &ConnectionSpec,
) -> Result<String, TransportError> {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('h') => {
                    validate_proxy_token("hostname", &spec.hostname)?;
                    out.push_str(&spec.hostname);
                }
                Some('p') => out.push_str(&spec.port.to_string()),
                Some('r') => {
                    validate_proxy_token("username", &spec.user)?;
                    out.push_str(&spec.user);
                }
                Some('n') => {
                    validate_proxy_token("alias", &spec.alias)?;
                    out.push_str(&spec.alias);
                }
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
    Ok(out)
}

/// Async stream wrapping an OpenSSH `ProxyCommand` child process's stdin/stdout pipes.
struct ProxyCommandStream {
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    _child: tokio::process::Child,
}

struct ProxyStderr {
    buf: Arc<Mutex<String>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ProxyCommandStream {
    fn spawn(template: &str, spec: &ConnectionSpec) -> Result<(Self, ProxyStderr), TransportError> {
        let expanded = expand_proxy_command(template, spec)?;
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
            .stderr(Stdio::piped())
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
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let task = child.stderr.take().map(|mut stderr| {
            let buf_ref = Arc::clone(&stderr_buf);
            tokio::spawn(async move {
                let mut tmp = [0u8; 512];
                while let Ok(n) = stderr.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    let chunk = String::from_utf8_lossy(&tmp[..n]);
                    if let Ok(mut s) = buf_ref.lock() {
                        s.push_str(&chunk);
                        if s.len() > 2048 {
                            let trim_at = s.len() - 2048;
                            let mut idx = trim_at;
                            while idx < s.len() && !s.is_char_boundary(idx) {
                                idx += 1;
                            }
                            s.drain(..idx);
                        }
                    }
                }
            })
        });
        Ok((
            Self {
                stdin,
                stdout,
                _child: child,
            },
            ProxyStderr {
                buf: stderr_buf,
                task,
            },
        ))
    }
}

async fn format_proxy_err(
    prefix: &str,
    err: TransportError,
    mut stderr: ProxyStderr,
) -> TransportError {
    if matches!(
        err,
        TransportError::HostKeyRejected { .. } | TransportError::AuthFailed(_)
    ) {
        return err;
    }
    if let Some(handle) = stderr.task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
    }
    let detail = stderr
        .buf
        .lock()
        .ok()
        .map(|s| {
            s.lines()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .unwrap_or_default();
    let base = match err {
        TransportError::ConnectFailed(msg) => msg,
        other => format!("{prefix}: {other}"),
    };
    if detail.trim().is_empty() {
        TransportError::ConnectFailed(base)
    } else {
        TransportError::ConnectFailed(format!("{base} ({})", detail.trim()))
    }
}

fn wrap_hop_err(prefix: &str, err: TransportError) -> TransportError {
    match err {
        e @ (TransportError::HostKeyRejected { .. }
        | TransportError::AuthFailed(_)
        | TransportError::ConnectFailed(_)) => e,
        other => TransportError::ConnectFailed(format!("{prefix}: {other}")),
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
        const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
        const AUTH_TIMEOUT: Duration = Duration::from_secs(60);

        let session = if !spec.proxy_jump.is_empty() {
            let hops = self.resolve_jump_chain(&spec.proxy_jump)?;
            for (idx, hop) in hops.iter().enumerate() {
                let hop_cfg = self.make_client_config(hop);
                let hop_prompt = Arc::new(AtomicUsize::new(0));
                let hop_handler = self.make_handler(hop, Arc::clone(&hop_prompt));
                let mut hop_session = if idx == 0 {
                    if let Some(proxy_cmd) = &hop.proxy_command {
                        let (stream, stderr) = ProxyCommandStream::spawn(proxy_cmd, hop)?;
                        match handshake_with_timeout(
                            client::connect_stream(hop_cfg, stream, hop_handler),
                            hop_prompt,
                            HANDSHAKE_TIMEOUT,
                            format!("ProxyJump hop '{}' via ProxyCommand timed out", hop.alias),
                        )
                        .await
                        {
                            Ok(s) => s,
                            Err(e) => {
                                return Err(format_proxy_err(
                                    &format!(
                                        "ProxyJump hop '{}' via ProxyCommand failed",
                                        hop.alias
                                    ),
                                    e,
                                    stderr,
                                )
                                .await);
                            }
                        }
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
                        handshake_with_timeout(
                            client::connect_stream(hop_cfg, tcp, hop_handler),
                            hop_prompt,
                            HANDSHAKE_TIMEOUT,
                            format!("ProxyJump hop '{}' ({addr}) handshake timed out", hop.alias),
                        )
                        .await
                        .map_err(|e| {
                            wrap_hop_err(
                                &format!(
                                    "ProxyJump hop '{}' ({}:{}) failed",
                                    hop.alias, hop.hostname, hop.port
                                ),
                                e,
                            )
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
                    handshake_with_timeout(
                        client::connect_stream(hop_cfg, tunnel.into_stream(), hop_handler),
                        hop_prompt,
                        HANDSHAKE_TIMEOUT,
                        format!("ProxyJump hop '{}' handshake timed out", hop.alias),
                    )
                    .await
                    .map_err(|e| {
                        wrap_hop_err(
                            &format!("ProxyJump hop '{}' handshake failed", hop.alias),
                            e,
                        )
                    })?
                };
                tokio::time::timeout(
                    AUTH_TIMEOUT,
                    authenticate_session(&mut hop_session, hop, &self.auth),
                )
                .await
                .map_err(|_| {
                    TransportError::ConnectFailed(format!(
                        "ProxyJump hop '{}' auth timed out",
                        hop.alias
                    ))
                })??;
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
            let target_prompt = Arc::new(AtomicUsize::new(0));
            let target_handler = self.make_handler(spec, Arc::clone(&target_prompt));
            let mut s = handshake_with_timeout(
                client::connect_stream(target_cfg, tunnel.into_stream(), target_handler),
                target_prompt,
                HANDSHAKE_TIMEOUT,
                format!(
                    "SSH handshake to '{}:{}' timed out",
                    spec.hostname, spec.port
                ),
            )
            .await?;
            tokio::time::timeout(AUTH_TIMEOUT, authenticate_session(&mut s, spec, &self.auth))
                .await
                .map_err(|_| {
                    TransportError::ConnectFailed(format!(
                        "SSH auth to '{}:{}' timed out",
                        spec.hostname, spec.port
                    ))
                })??;
            s
        } else if let Some(proxy_cmd) = &spec.proxy_command {
            let config = self.make_client_config(spec);
            let prompt = Arc::new(AtomicUsize::new(0));
            let handler = self.make_handler(spec, Arc::clone(&prompt));
            let (stream, stderr) = ProxyCommandStream::spawn(proxy_cmd, spec)?;
            let mut s = match handshake_with_timeout(
                client::connect_stream(config, stream, handler),
                prompt,
                HANDSHAKE_TIMEOUT,
                format!("ProxyCommand handshake to '{}' timed out", spec.alias),
            )
            .await
            {
                Ok(s) => s,
                Err(e) => return Err(format_proxy_err("ProxyCommand failed", e, stderr).await),
            };
            tokio::time::timeout(AUTH_TIMEOUT, authenticate_session(&mut s, spec, &self.auth))
                .await
                .map_err(|_| {
                    TransportError::ConnectFailed(format!("SSH auth to '{}' timed out", spec.alias))
                })??;
            s
        } else {
            let config = self.make_client_config(spec);
            let prompt = Arc::new(AtomicUsize::new(0));
            let handler = self.make_handler(spec, Arc::clone(&prompt));
            let addr = format_socket_target(&spec.hostname, spec.port);
            let tcp =
                tokio::time::timeout(TCP_CONNECT_TIMEOUT, tokio::net::TcpStream::connect(&addr))
                    .await
                    .map_err(|_| {
                        TransportError::ConnectFailed(format!("connection to {addr} timed out"))
                    })?
                    .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
            let mut s = handshake_with_timeout(
                client::connect_stream(config, tcp, handler),
                prompt,
                HANDSHAKE_TIMEOUT,
                format!("SSH handshake to {addr} timed out"),
            )
            .await?;
            tokio::time::timeout(AUTH_TIMEOUT, authenticate_session(&mut s, spec, &self.auth))
                .await
                .map_err(|_| {
                    TransportError::ConnectFailed(format!("SSH auth to {addr} timed out"))
                })??;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_spec(alias: &str, hostname: &str, user: &str) -> ConnectionSpec {
        ConnectionSpec {
            alias: alias.to_string(),
            hostname: hostname.to_string(),
            port: 2222,
            user: user.to_string(),
            identity_files: Vec::new(),
            proxy_jump: Vec::new(),
            proxy_command: None,
            user_known_hosts_file: None,
            keepalive_interval_secs: 30,
        }
    }

    #[test]
    fn expand_proxy_command_handles_tokens_escapes_and_rejects_injection() {
        let spec = test_spec("web-01", "10.0.0.5", "ops");
        assert_eq!(
            expand_proxy_command(
                "proxy --host %h --port %p --user %r --name %n %% %z %",
                &spec
            )
            .unwrap(),
            "proxy --host 10.0.0.5 --port 2222 --user ops --name web-01 % %z %"
        );

        // CVE-2023-51385: shell metacharacters or leading `-` must be rejected.
        let bad_host = test_spec("web-01", "host;id", "ops");
        assert!(expand_proxy_command("nc %h %p", &bad_host).is_err());

        let bad_user = test_spec("web-01", "10.0.0.5", "$(whoami)");
        assert!(expand_proxy_command("ssh -W %h:%p %r@jump", &bad_user).is_err());

        let dash_host = test_spec("web-01", "-oProxyCommand=id", "ops");
        assert!(expand_proxy_command("nc %h %p", &dash_host).is_err());
    }
}
