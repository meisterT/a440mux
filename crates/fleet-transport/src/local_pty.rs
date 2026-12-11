//! Local PTY transport (using `portable-pty`) for local shells, demos, and deterministic testing.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use portable_pty::{CommandBuilder, MasterPty, PtySize as PortableSize, native_pty_system};
use tokio::sync::mpsc;

use crate::{
    ConnectionSpec, PtySize, Transport, TransportError, TransportEvent, TransportHandle,
    TransportSession,
};

#[derive(Clone, Default)]
pub struct LocalPtyTransport {
    pub program: Option<String>,
    pub args: Vec<String>,
}

struct LocalPtyHandle {
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn portable_pty::ChildKiller + Send + Sync>>,
}

impl Drop for LocalPtyHandle {
    fn drop(&mut self) {
        if let Ok(mut k) = self.killer.lock() {
            let _ = k.kill();
        }
    }
}

impl TransportHandle for LocalPtyHandle {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        let mut w = self.writer.lock().map_err(|_| TransportError::Closed)?;
        w.write_all(data)
            .and_then(|_| w.flush())
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    fn resize(&self, size: PtySize) -> Result<(), TransportError> {
        let m = self.master.lock().map_err(|_| TransportError::Closed)?;
        m.resize(PortableSize {
            rows: size.rows.max(1),
            cols: size.cols.max(1),
            pixel_width: size.pixel_width,
            pixel_height: size.pixel_height,
        })
        .map_err(|e| TransportError::Io(e.to_string()))
    }

    fn close(&self) -> Result<(), TransportError> {
        if let Ok(mut k) = self.killer.lock() {
            let _ = k.kill();
        }
        Ok(())
    }
}

#[async_trait]
impl Transport for LocalPtyTransport {
    async fn connect(
        &self,
        spec: &ConnectionSpec,
        initial_size: PtySize,
    ) -> Result<TransportSession, TransportError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PortableSize {
                rows: initial_size.rows.max(1),
                cols: initial_size.cols.max(1),
                pixel_width: initial_size.pixel_width,
                pixel_height: initial_size.pixel_height,
            })
            .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;

        let shell = self
            .program
            .clone()
            .or_else(|| std::env::var("SHELL").ok())
            .unwrap_or_else(|| "/bin/sh".to_string());

        let mut cmd = CommandBuilder::new(shell);
        for arg in &self.args {
            cmd.arg(arg);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("FLEET_HOST", &spec.alias);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| TransportError::ConnectFailed(e.to_string()))?;
        let killer = child.clone_killer();
        // Drop slave side in parent immediately so master receives clean EOF when shell exits
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TransportError::Io(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| TransportError::Io(e.to_string()))?;

        let (evt_tx, evt_rx) = mpsc::unbounded_channel();

        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut fatal_err: Option<String> = None;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if evt_tx
                            .send(TransportEvent::Data(buf[..n].to_vec()))
                            .is_err()
                        {
                            let _ = child.kill();
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        // On Linux, PTY slave hangup after `exit` yields EIO (errno 5) — normal EOF.
                        if e.raw_os_error() != Some(5) {
                            fatal_err = Some(e.to_string());
                        }
                        break;
                    }
                }
            }
            if let Ok(status) = child.wait() {
                let _ = evt_tx.send(TransportEvent::ExitStatus(status.exit_code()));
            }
            let _ = evt_tx.send(TransportEvent::Disconnected(fatal_err));
        });

        Ok(TransportSession {
            handle: Arc::new(LocalPtyHandle {
                writer: Mutex::new(writer),
                master: Mutex::new(pair.master),
                killer: Mutex::new(killer),
            }),
            events: evt_rx,
        })
    }
}
