//! Native async SSH transport backed by `russh`.

use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use russh::client;
use russh::keys::PublicKey;
use russh::{ChannelMsg, Disconnect};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::known_hosts::{HostKeyStatus, KnownHosts};
use crate::login::{Attempt, Login, LoginContext, LoginMemory};
use crate::ssh_config::{self, ForwardAgent, SshConfig};
use crate::{
    AuthConfig, ConnectionSpec, CredentialPrompt, HostKeyDecision, HostKeyPrompt,
    NoCredentialPrompt, PtySize, Transport, TransportError, TransportEvent, TransportHandle,
    TransportSession,
};

const MAX_PROXY_JUMP_HOPS: usize = 8;

/// Cap simultaneous in-flight SSH handshakes below OpenSSH's default `MaxStartups` (10:30:60)
/// so connecting to 24+ hosts (especially via a shared `ProxyJump` bastion) doesn't trigger
/// `Connection reset by peer`.
const MAX_CONCURRENT_CONNECTS: usize = 6;

#[derive(Clone)]
pub struct SshTransport {
    pub known_hosts: KnownHosts,
    pub host_key_prompt: Arc<dyn HostKeyPrompt>,
    pub auth: AuthConfig,
    pub ssh_config: SshConfig,
    pub credential_prompt: Arc<dyn CredentialPrompt>,
    login_memory: Arc<LoginMemory>,
    connect_slots: Arc<Semaphore>,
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
            credential_prompt: Arc::new(NoCredentialPrompt),
            login_memory: Arc::default(),
            connect_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTS)),
        }
    }

    pub fn with_ssh_config(mut self, ssh_config: SshConfig) -> Self {
        self.ssh_config = ssh_config;
        self
    }

    /// Ask the user through `prompt` when a password, passphrase or other answer is needed.
    pub fn with_credential_prompt(mut self, prompt: Arc<dyn CredentialPrompt>) -> Self {
        self.credential_prompt = prompt;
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
        attempt: Arc<Attempt>,
        alive: watch::Sender<()>,
    ) -> ClientHandler {
        ClientHandler {
            host: spec.hostname.clone(),
            port: spec.port,
            known_hosts: self.known_hosts_for(spec),
            host_key_prompt: Arc::clone(&self.host_key_prompt),
            attempt,
            forward_agent: self.forwarded_agent_socket(spec),
            _alive: alive,
        }
    }

    /// The local agent that `spec`'s host may use, if any.
    fn forwarded_agent_socket(&self, spec: &ConnectionSpec) -> Option<PathBuf> {
        match &spec.forward_agent {
            ForwardAgent::No => None,
            ForwardAgent::Yes => self.auth.agent_socket(),
            ForwardAgent::Socket(s) => match s.strip_prefix('$') {
                Some(name) => std::env::var_os(name).map(PathBuf::from),
                None => Some(ssh_config::expand_tilde(s)),
            },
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
        let mut hop = parse_jump_spec(raw, &self.ssh_config);
        // Jump hosts only pass the connection on, so they never get to use the agent.
        hop.forward_agent = ForwardAgent::No;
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

/// Limit how long a step may take, not counting the time spent waiting for the user.
async fn with_timeout<F, T>(
    fut: F,
    attempt: &Attempt,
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
                if !attempt.is_waiting_for_user() {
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
    attempt: Arc<Attempt>,
    forward_agent: Option<PathBuf>,
    /// Dropped together with the handler, which tells the login that the connection is gone.
    _alive: watch::Sender<()>,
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
                let decision = self
                    .attempt
                    .wait_for_user(self.host_key_prompt.confirm_unknown_host(
                        &self.host,
                        self.port,
                        &fingerprint,
                    ))
                    .await;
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

    async fn server_channel_open_agent_forward(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        tokio::spawn(serve_forwarded_agent(channel, self.forward_agent.clone()));
        Ok(())
    }
}

/// Connect a channel that the server opened to the local agent. A server can try this without
/// being asked, so it only works if forwarding is on for this host.
async fn serve_forwarded_agent(channel: russh::Channel<client::Msg>, socket: Option<PathBuf>) {
    #[cfg(unix)]
    if let Some(socket) = socket
        && let Ok(mut agent) = tokio::net::UnixStream::connect(socket).await
    {
        let mut remote = channel.into_stream();
        let _ = tokio::io::copy_bidirectional(&mut remote, &mut agent).await;
        return;
    }
    #[cfg(not(unix))]
    let _ = socket;
    let _ = channel.close().await;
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
    child: tokio::process::Child,
}

impl Drop for ProxyCommandStream {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            // Terminate the whole process group so grandchildren (e.g. `nc`, `ssh -W`)
            // spawned by `sh -c` are not orphaned when the session closes.
            let _ = std::process::Command::new("kill")
                .args(["-9", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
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
            #[cfg(unix)]
            c.process_group(0);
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
                child,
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

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const AUTH_TIMEOUT: Duration = Duration::from_secs(60);

impl SshTransport {
    #[allow(clippy::too_many_arguments)]
    async fn connect_stream_and_auth<S>(
        &self,
        spec: &ConnectionSpec,
        stream: S,
        handshake_timeout_msg: String,
        auth_timeout_msg: String,
        err_prefix: Option<&str>,
        proxy_stderr: Option<ProxyStderr>,
        attempt: &Arc<Attempt>,
    ) -> Result<client::Handle<ClientHandler>, TransportError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let cfg = self.make_client_config(spec);
        let (alive_tx, alive) = watch::channel(());
        let handler = self.make_handler(spec, Arc::clone(attempt), alive_tx);
        let mut session = match with_timeout(
            client::connect_stream(cfg, stream, handler),
            attempt,
            HANDSHAKE_TIMEOUT,
            handshake_timeout_msg,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                return Err(if let Some(stderr) = proxy_stderr {
                    format_proxy_err(err_prefix.unwrap_or("ProxyCommand failed"), e, stderr).await
                } else if let Some(prefix) = err_prefix {
                    wrap_hop_err(prefix, e)
                } else {
                    e
                });
            }
        };
        let ctx = LoginContext {
            spec,
            auth: &self.auth,
            prompt: self.credential_prompt.as_ref(),
            memory: &self.login_memory,
            attempt,
        };
        let login = Login::new(ctx, &mut session, alive).run();
        with_timeout(login, attempt, AUTH_TIMEOUT, auth_timeout_msg).await?;
        Ok(session)
    }
}

/// Move data between an open shell and the app until either side ends the session.
///
/// Sending waits for the server to make room. The server may only do that once we have read what
/// it sent, so sending and reading always go on side by side.
async fn run_session(
    session: client::Handle<ClientHandler>,
    channel: russh::Channel<client::Msg>,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    evt_tx: mpsc::UnboundedSender<TransportEvent>,
) {
    let (mut reader, writer) = channel.split();
    let (data_tx, mut data_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let send_data = async {
        while let Some(bytes) = data_rx.recv().await {
            writer.data(&bytes[..]).await?;
        }
        // Only reached if `data_tx` is gone, and that lives as long as this session.
        std::future::pending::<Result<(), russh::Error>>().await
    };
    let run_commands = async {
        // Resizing and closing overtake input that is still waiting to be sent.
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Write(bytes) => {
                    let _ = data_tx.send(bytes);
                }
                SessionCommand::Resize(sz) => {
                    let _ = writer
                        .window_change(
                            sz.cols as u32,
                            sz.rows as u32,
                            sz.pixel_width as u32,
                            sz.pixel_height as u32,
                        )
                        .await;
                }
                SessionCommand::Close => break,
            }
        }
        let _ = writer.eof().await;
        let _ = session
            .disconnect(Disconnect::ByApplication, "closed", "en")
            .await;
    };
    let read = async {
        while let Some(msg) = reader.wait().await {
            let event = match msg {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    TransportEvent::Data(data.to_vec())
                }
                ChannelMsg::ExitStatus { exit_status } => TransportEvent::ExitStatus(exit_status),
                ChannelMsg::Close => break,
                _ => continue,
            };
            if evt_tx.send(event).is_err() {
                break;
            }
        }
    };

    let reason = tokio::select! {
        res = send_data => res.err().map(|e| e.to_string()),
        () = run_commands => None,
        () = read => None,
    };
    let _ = evt_tx.send(TransportEvent::Disconnected(reason));
}

#[async_trait]
impl Transport for SshTransport {
    async fn connect(
        &self,
        spec: &ConnectionSpec,
        initial_size: PtySize,
    ) -> Result<TransportSession, TransportError> {
        let attempt = Arc::new(Attempt::new(Arc::clone(&self.connect_slots)));
        loop {
            attempt.take_slot().await;
            let res = self.connect_once(spec, initial_size, &attempt).await;
            attempt.release_slot();
            // Servers hang up on a login that takes too long. The user has answered by now, so
            // connect again and use the answer.
            if res.is_err() && attempt.take_expired() {
                continue;
            }
            return res;
        }
    }
}

impl SshTransport {
    async fn connect_once(
        &self,
        spec: &ConnectionSpec,
        initial_size: PtySize,
        attempt: &Arc<Attempt>,
    ) -> Result<TransportSession, TransportError> {
        let mut jump_sessions: Vec<client::Handle<ClientHandler>> = Vec::new();

        let session = if !spec.proxy_jump.is_empty() {
            let hops = self.resolve_jump_chain(&spec.proxy_jump)?;
            for (idx, hop) in hops.iter().enumerate() {
                let auth_timeout_msg = format!("ProxyJump hop '{}' auth timed out", hop.alias);
                let hop_session = if idx == 0 {
                    if let Some(proxy_cmd) = &hop.proxy_command {
                        let (stream, stderr) = ProxyCommandStream::spawn(proxy_cmd, hop)?;
                        let prefix =
                            format!("ProxyJump hop '{}' via ProxyCommand failed", hop.alias);
                        self.connect_stream_and_auth(
                            hop,
                            stream,
                            format!("ProxyJump hop '{}' via ProxyCommand timed out", hop.alias),
                            auth_timeout_msg,
                            Some(&prefix),
                            Some(stderr),
                            attempt,
                        )
                        .await?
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
                        let prefix = format!(
                            "ProxyJump hop '{}' ({}:{}) failed",
                            hop.alias, hop.hostname, hop.port
                        );
                        self.connect_stream_and_auth(
                            hop,
                            tcp,
                            format!("ProxyJump hop '{}' ({addr}) handshake timed out", hop.alias),
                            auth_timeout_msg,
                            Some(&prefix),
                            None,
                            attempt,
                        )
                        .await?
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
                    let prefix = format!("ProxyJump hop '{}' handshake failed", hop.alias);
                    self.connect_stream_and_auth(
                        hop,
                        tunnel.into_stream(),
                        format!("ProxyJump hop '{}' handshake timed out", hop.alias),
                        auth_timeout_msg,
                        Some(&prefix),
                        None,
                        attempt,
                    )
                    .await?
                };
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

            self.connect_stream_and_auth(
                spec,
                tunnel.into_stream(),
                format!(
                    "SSH handshake to '{}:{}' timed out",
                    spec.hostname, spec.port
                ),
                format!("SSH auth to '{}:{}' timed out", spec.hostname, spec.port),
                None,
                None,
                attempt,
            )
            .await?
        } else if let Some(proxy_cmd) = &spec.proxy_command {
            let (stream, stderr) = ProxyCommandStream::spawn(proxy_cmd, spec)?;
            self.connect_stream_and_auth(
                spec,
                stream,
                format!("ProxyCommand handshake to '{}' timed out", spec.alias),
                format!("SSH auth to '{}' timed out", spec.alias),
                Some("ProxyCommand failed"),
                Some(stderr),
                attempt,
            )
            .await?
        } else {
            let addr = format_socket_target(&spec.hostname, spec.port);
            let tcp =
                tokio::time::timeout(TCP_CONNECT_TIMEOUT, tokio::net::TcpStream::connect(&addr))
                    .await
                    .map_err(|_| {
                        TransportError::ConnectFailed(format!("connection to {addr} timed out"))
                    })?
                    .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
            self.connect_stream_and_auth(
                spec,
                tcp,
                format!("SSH handshake to {addr} timed out"),
                format!("SSH auth to {addr} timed out"),
                None,
                None,
                attempt,
            )
            .await?
        };

        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| TransportError::Protocol(e.to_string()))?;

        if self.forwarded_agent_socket(spec).is_some() {
            channel
                .agent_forward(false)
                .await
                .map_err(|e| TransportError::Protocol(e.to_string()))?;
        }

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

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
        let (evt_tx, evt_rx) = mpsc::unbounded_channel::<TransportEvent>();

        tokio::spawn(async move {
            // Keep intermediate ProxyJump sessions alive until the target session terminates.
            let _keep_jumps_alive = jump_sessions;
            run_session(session, channel, cmd_rx, evt_tx).await;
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
            identities_only: false,
            forward_agent: ForwardAgent::No,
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
