pub mod ansible;

use std::path::PathBuf;

use fleet_transport::{ConnectionSpec, ForwardAgent, SshConfig};
use thiserror::Error;

pub use ansible::AnsibleInventory;

#[derive(Debug, Error)]
pub enum InventoryError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEntry {
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub tags: Vec<String>,
    pub identity_files: Vec<PathBuf>,
    pub identities_only: bool,
    pub identity_agent: Option<String>,
    pub forward_agent: ForwardAgent,
    pub proxy_jump: Vec<String>,
    pub proxy_command: Option<String>,
    pub user_known_hosts_file: Option<PathBuf>,
    pub keepalive_interval_secs: u64,
}

pub(crate) fn default_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "root".to_string())
}

impl HostEntry {
    pub fn to_connection_spec(&self) -> ConnectionSpec {
        ConnectionSpec {
            alias: self.alias.clone(),
            hostname: self.hostname.clone(),
            port: self.port,
            user: self.user.clone(),
            identity_files: self.identity_files.clone(),
            identities_only: self.identities_only,
            identity_agent: self.identity_agent.clone(),
            forward_agent: self.forward_agent.clone(),
            proxy_jump: self.proxy_jump.clone(),
            proxy_command: self.proxy_command.clone(),
            user_known_hosts_file: self.user_known_hosts_file.clone(),
            keepalive_interval_secs: self.keepalive_interval_secs,
        }
    }
}

pub struct SshConfigInventory {
    config: SshConfig,
}

impl SshConfigInventory {
    pub fn load_default() -> Self {
        Self {
            config: SshConfig::load_default(),
        }
    }

    pub fn from_config(config: SshConfig) -> Self {
        Self { config }
    }

    /// Resolve a host specification (`alias`, `user@host`, `host:port`, `user@[ipv6]:port`) via `~/.ssh/config`.
    pub fn resolve_host(&self, raw: &str) -> HostEntry {
        let spec = fleet_transport::ssh::parse_jump_spec(raw, &self.config);
        HostEntry {
            alias: spec.alias,
            hostname: spec.hostname,
            port: spec.port,
            user: spec.user,
            tags: Vec::new(),
            identity_files: spec.identity_files,
            identities_only: spec.identities_only,
            identity_agent: spec.identity_agent,
            forward_agent: spec.forward_agent,
            proxy_jump: spec.proxy_jump,
            proxy_command: spec.proxy_command,
            user_known_hosts_file: spec.user_known_hosts_file,
            keepalive_interval_secs: spec.keepalive_interval_secs,
        }
    }

    pub fn list_hosts(&self) -> Vec<HostEntry> {
        self.config
            .list_concrete_hosts()
            .into_iter()
            .map(|alias| self.resolve_host(&alias))
            .collect()
    }
}

/// Generate a local demo fleet (useful for running with `LocalPtyTransport`).
pub fn demo_local_hosts(count: usize) -> Vec<HostEntry> {
    let user = default_user();
    (1..=count.max(1))
        .map(|i| {
            let group = if i <= count / 2 { "prod" } else { "staging" };
            HostEntry {
                alias: format!("node-{i:02}"),
                hostname: "127.0.0.1".to_string(),
                port: 22,
                user: user.clone(),
                tags: vec![group.to_string(), "local".to_string()],
                identity_files: Vec::new(),
                identities_only: false,
                identity_agent: None,
                forward_agent: ForwardAgent::No,
                proxy_jump: Vec::new(),
                proxy_command: None,
                user_known_hosts_file: None,
                keepalive_interval_secs: 30,
            }
        })
        .collect()
}
