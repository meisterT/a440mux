//! Strict `~/.ssh/known_hosts` verification and trust persistence.
//! Supports plain hostnames, `[host]:port`, wildcards, and OpenSSH `|1|...` hashed entries.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use russh::keys::known_hosts::{check_known_hosts_path, learn_known_hosts_path};
use russh::keys::{Error as KeyError, HashAlg, PublicKey};

static KNOWN_HOSTS_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    Trusted,
    Unknown {
        fingerprint: String,
    },
    Mismatch {
        line: usize,
        actual_fingerprint: String,
    },
}

#[derive(Debug, Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn default_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".ssh")
            .join("known_hosts")
    }

    pub fn open_default() -> Self {
        Self {
            path: Self::default_path(),
        }
    }

    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verify(&self, host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
        let actual_fp = key.fingerprint(HashAlg::Sha256).to_string();
        if !self.path.exists() {
            return HostKeyStatus::Unknown {
                fingerprint: actual_fp,
            };
        }

        match check_known_hosts_path(host, port, key, &self.path) {
            Ok(true) => HostKeyStatus::Trusted,
            Ok(false) => HostKeyStatus::Unknown {
                fingerprint: actual_fp,
            },
            Err(KeyError::KeyChanged { line }) => HostKeyStatus::Mismatch {
                line,
                actual_fingerprint: actual_fp,
            },
            Err(_) => HostKeyStatus::Unknown {
                fingerprint: actual_fp,
            },
        }
    }

    pub fn trust_and_save(&self, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
        let _guard = KNOWN_HOSTS_WRITE_LOCK.lock().unwrap();
        if self.path.exists()
            && matches!(
                check_known_hosts_path(host, port, key, &self.path),
                Ok(true)
            )
        {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        learn_known_hosts_path(host, port, key, &self.path)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }
}
