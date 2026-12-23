//! Ephemeral in-process `russh` SSH server for end-to-end fleet integration testing.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// How a mock server behaves.
#[derive(Debug, Clone)]
pub struct MockOptions {
    pub window_size: u32,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            window_size: 2 * 1024 * 1024,
        }
    }
}

/// An ephemeral in-process SSH server that accepts password or none auth,
/// opens a pseudo-shell that echoes commands, supports `hostname`, `echo`, `exit <code>`,
/// and emits OSC 133 semantic prompt markers.
pub struct EphemeralSshServer {
    pub addr: SocketAddr,
    pub host_name: String,
    pub public_key: russh::keys::PublicKey,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl EphemeralSshServer {
    pub async fn spawn(host_name: impl Into<String>) -> std::io::Result<Self> {
        Self::spawn_with(host_name, MockOptions::default()).await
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
            window_size: options.window_size,
            ..Default::default()
        });

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_host_name = host_name.clone();

        tokio::spawn(async move {
            let mut srv = MockSshServer {
                host_name: server_host_name,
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
}

struct MockSshHandler {
    host_name: String,
    line_buffers: HashMap<ChannelId, String>,
    forwarded: HashMap<ChannelId, mpsc::UnboundedSender<Vec<u8>>>,
}

impl russh::server::Server for MockSshServer {
    type Handler = MockSshHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        MockSshHandler {
            host_name: self.host_name.clone(),
            line_buffers: HashMap::new(),
            forwarded: HashMap::new(),
        }
    }
}

impl russh::server::Handler for MockSshHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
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
