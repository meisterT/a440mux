//! Ephemeral in-process `russh` SSH server for end-to-end fleet integration testing.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::agent::client::AgentClient;
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{Auth, Msg, Response, Server as _, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// One question of a keyboard-interactive login.
#[derive(Debug, Clone)]
pub struct MockPrompt {
    pub text: &'static str,
    pub echo: bool,
    pub answer: &'static str,
}

/// How a mock server behaves. By default it lets everyone in without a login.
#[derive(Debug, Clone)]
pub struct MockOptions {
    pub allow_none: bool,
    pub password: Option<&'static str>,
    pub keyboard_interactive: Vec<MockPrompt>,
    pub authorized_keys: Vec<PublicKey>,
    pub max_auth_attempts: usize,
    pub window_size: u32,
    /// Hang up when the client is silent for this long.
    pub inactivity_timeout: Option<Duration>,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            allow_none: true,
            password: None,
            keyboard_interactive: Vec::new(),
            authorized_keys: Vec::new(),
            max_auth_attempts: 10,
            window_size: 2 * 1024 * 1024,
            inactivity_timeout: None,
        }
    }
}

impl MockOptions {
    /// Requires one of the login methods that the caller then configures.
    pub fn with_login() -> Self {
        Self {
            allow_none: false,
            ..Default::default()
        }
    }

    fn methods(&self) -> MethodSet {
        let mut methods = MethodSet::empty();
        if !self.authorized_keys.is_empty() {
            methods.push(MethodKind::PublicKey);
        }
        if !self.keyboard_interactive.is_empty() {
            methods.push(MethodKind::KeyboardInteractive);
        }
        if self.password.is_some() {
            methods.push(MethodKind::Password);
        }
        methods
    }
}

/// An ephemeral in-process SSH server with configurable logins ([`MockOptions`]),
/// opens a pseudo-shell that echoes commands, supports `hostname`, `echo`, `exit <code>`,
/// and emits OSC 133 semantic prompt markers.
pub struct EphemeralSshServer {
    pub addr: SocketAddr,
    pub host_name: String,
    pub public_key: PublicKey,
    log: Arc<Mutex<Vec<String>>>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl EphemeralSshServer {
    pub async fn spawn(host_name: impl Into<String>) -> std::io::Result<Self> {
        Self::spawn_with(host_name, MockOptions::default()).await
    }

    /// What happened so far: login attempts (`"password"`, `"key <fingerprint>"`, ...) and the
    /// identities seen through a forwarded agent (`"agent <count>"`).
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    pub async fn spawn_with(
        host_name: impl Into<String>,
        options: MockOptions,
    ) -> std::io::Result<Self> {
        let host_name = host_name.into();
        let key = PrivateKey::random(&mut rand_core_rng(), Algorithm::Ed25519)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let public_key = key.public_key().clone();

        let config = Arc::new(russh::server::Config {
            keys: vec![key],
            methods: options.methods(),
            max_auth_attempts: options.max_auth_attempts,
            auth_rejection_time: Duration::ZERO,
            window_size: options.window_size,
            inactivity_timeout: options.inactivity_timeout,
            ..Default::default()
        });

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_host_name = host_name.clone();
        let log = Arc::new(Mutex::new(Vec::new()));
        let server_log = Arc::clone(&log);

        tokio::spawn(async move {
            let mut srv = MockSshServer {
                host_name: server_host_name,
                options: Arc::new(options),
                log: server_log,
            };
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        if let Ok((stream, _)) = accept_res {
                            let cfg = Arc::clone(&config);
                            let handler = srv.new_client(None);
                            tokio::spawn(async move {
                                let _ = russh::server::run_stream(cfg, stream, handler).await;
                            });
                        }
                    }
                }
            }
        });

        Ok(Self {
            addr,
            host_name,
            public_key,
            log,
            shutdown_tx: Some(shutdown_tx),
        })
    }
}

impl Drop for EphemeralSshServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Minimal CSPRNG wrapper backed by `russh::keys::ssh_key::rand_core::OsRng`.
fn rand_core_rng() -> russh::keys::ssh_key::rand_core::OsRng {
    russh::keys::ssh_key::rand_core::OsRng
}

#[derive(Clone)]
struct MockSshServer {
    host_name: String,
    options: Arc<MockOptions>,
    log: Arc<Mutex<Vec<String>>>,
}

struct MockSshHandler {
    host_name: String,
    options: Arc<MockOptions>,
    log: Arc<Mutex<Vec<String>>>,
    line_buffers: HashMap<ChannelId, String>,
    forwarded: HashMap<ChannelId, mpsc::UnboundedSender<Vec<u8>>>,
}

impl MockSshHandler {
    fn record(&self, event: impl Into<String>) {
        self.log.lock().unwrap().push(event.into());
    }

    fn accept_if(&self, ok: bool) -> Auth {
        if ok {
            return Auth::Accept;
        }
        // Like OpenSSH, keep offering a method after a failed try. russh would drop it.
        Auth::Reject {
            proceed_with_methods: Some(self.options.methods()),
            partial_success: false,
        }
    }

    fn is_authorized(&self, key: &PublicKey) -> bool {
        self.options
            .authorized_keys
            .iter()
            .any(|k| k.key_data() == key.key_data())
    }
}

impl russh::server::Server for MockSshServer {
    type Handler = MockSshHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        MockSshHandler {
            host_name: self.host_name.clone(),
            options: Arc::clone(&self.options),
            log: Arc::clone(&self.log),
            line_buffers: HashMap::new(),
            forwarded: HashMap::new(),
        }
    }
}

impl russh::server::Handler for MockSshHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(self.accept_if(self.options.allow_none))
    }

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        self.record("password");
        Ok(self.accept_if(self.options.password == Some(password)))
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        self.record(format!("key {}", key.fingerprint(Default::default())));
        Ok(self.accept_if(self.is_authorized(key)))
    }

    async fn auth_publickey(&mut self, _user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        Ok(self.accept_if(self.is_authorized(key)))
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        let Some(response) = response else {
            self.record("keyboard-interactive");
            return Ok(Auth::Partial {
                name: "".into(),
                instructions: "Mock login".into(),
                prompts: self
                    .options
                    .keyboard_interactive
                    .iter()
                    .map(|p| (p.text.into(), p.echo))
                    .collect::<Vec<_>>()
                    .into(),
            });
        };
        let answers: Vec<_> = response.collect();
        let expected = &self.options.keyboard_interactive;
        Ok(self.accept_if(
            answers.len() == expected.len()
                && answers
                    .iter()
                    .zip(expected)
                    .all(|(got, want)| got[..] == *want.answer.as_bytes()),
        ))
    }

    async fn agent_request(
        &mut self,
        _channel: ChannelId,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        // Use the forwarded agent once, the way a remote `ssh-add -l` would.
        let handle = session.handle();
        let log = Arc::clone(&self.log);
        tokio::spawn(async move {
            let count = match handle.channel_open_agent().await {
                Ok(channel) => AgentClient::connect(channel.into_stream())
                    .request_identities()
                    .await
                    .map(|ids| ids.len().to_string()),
                Err(_) => return,
            };
            log.lock()
                .unwrap()
                .push(format!("agent {}", count.unwrap_or_else(|e| e.to_string())));
        });
        Ok(true)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.line_buffers.insert(channel.id(), String::new());
        Ok(true)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        let target = format!("{host_to_connect}:{port_to_connect}");
        let Ok(tcp) = tokio::net::TcpStream::connect(&target).await else {
            return Ok(false);
        };
        let (mut tcp_read, mut tcp_write) = tcp.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let chan_id = channel.id();
        self.forwarded.insert(chan_id, tx);

        // Client -> remote TCP target
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if tcp_write.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            let _ = tcp_write.shutdown().await;
        });

        // Remote TCP target -> client SSH channel
        let handle = session.handle();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                match tcp_read.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = handle.eof(chan_id).await;
                        let _ = handle.close(chan_id).await;
                        break;
                    }
                    Ok(n) => {
                        if handle
                            .data(chan_id, buf[..n].to_vec().into())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        Ok(true)
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let prompt = format!("\x1b]133;A\x07{}~$ \x1b]133;B\x07", self.host_name);
        session.data(channel, prompt.into_bytes().into())?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.forwarded.get(&channel) {
            let _ = tx.send(data.to_vec());
            return Ok(());
        }
        let buf = self.line_buffers.entry(channel).or_default();
        let mut echo = Vec::new();
        for &b in data {
            if matches!(b, b'\r' | b'\n') && !echo.is_empty() {
                session.data(channel, std::mem::take(&mut echo).into())?;
            }
            if b == b'\r' || b == b'\n' {
                let cmd = buf.trim().to_string();
                buf.clear();

                let mut out = String::from("\r\n\x1b]133;C\x07");
                let exit_code: i32;
                if cmd == "hostname" {
                    out.push_str(&format!("{}\r\n", self.host_name));
                    exit_code = 0;
                } else if let Some(rest) = cmd.strip_prefix("echo ") {
                    out.push_str(&format!("{rest}\r\n"));
                    exit_code = 0;
                } else if let Some(code_str) = cmd.strip_prefix("fail ") {
                    exit_code = code_str.trim().parse::<i32>().unwrap_or(1);
                    out.push_str(&format!("error on {}\r\n", self.host_name));
                } else if !cmd.is_empty() {
                    out.push_str(&format!("ran:{cmd}\r\n"));
                    exit_code = 0;
                } else {
                    exit_code = 0;
                }

                out.push_str(&format!(
                    "\x1b]133;D;{exit_code}\x07\x1b]133;A\x07{}~$ \x1b]133;B\x07",
                    self.host_name
                ));
                session.data(channel, out.into_bytes().into())?;
            } else if b == 0x7f || b == 0x08 {
                buf.pop();
            } else {
                buf.push(b as char);
                echo.push(b);
            }
        }
        if !echo.is_empty() {
            session.data(channel, echo.into())?;
        }
        Ok(())
    }
}
