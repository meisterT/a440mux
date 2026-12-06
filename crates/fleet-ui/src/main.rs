use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use fleet_core::FleetManager;
use fleet_inventory::{AnsibleInventory, SshConfigInventory, demo_local_hosts};
use fleet_transport::{
    AuthConfig, ChannelHostKeyPrompt, HostKeyChallenge, HostKeyPrompt, KnownHosts,
    LocalPtyTransport, PtySize, SshTransport, Transport, TrustOnFirstUse,
};
use fleet_ui::config::AppConfig;
use fleet_ui::{CliOverrides, FleetApp};
use tokio::sync::mpsc;

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliTheme {
    #[value(name = "tokyo-day")]
    TokyoDay,
    #[value(name = "tokyo-dark")]
    TokyoDark,
}

impl CliTheme {
    fn as_str(self) -> &'static str {
        match self {
            CliTheme::TokyoDay => "tokyo-day",
            CliTheme::TokyoDark => "tokyo-dark",
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "a440mux",
    version,
    about = "Modern multi-host SSH fleet terminal powered by libghostty-vt"
)]
struct Cli {
    /// SSH host aliases (resolved via ~/.ssh/config) or [user@]host[:port] targets
    hosts: Vec<String>,

    /// Launch N local PTY panes instead of SSH (great for local testing & demos)
    #[arg(long)]
    local: Option<usize>,

    /// Load hosts from an Ansible INI inventory file
    #[arg(long)]
    ansible: Option<PathBuf>,

    /// Filter Ansible inventory to a specific group (e.g. web, prod)
    #[arg(long)]
    group: Option<String>,

    /// Maximum columns in Grid view (runtime override; not saved to config.toml)
    #[arg(long)]
    max_cols: Option<usize>,

    /// Maximum rows per page in Grid view (runtime override; not saved to config.toml)
    #[arg(long)]
    max_rows: Option<usize>,

    /// Color theme (runtime override; not saved to config.toml)
    #[arg(long, value_enum)]
    theme: Option<CliTheme>,

    /// Automatically trust unknown SSH host keys on first use and save to ~/.ssh/known_hosts
    #[arg(long)]
    tofu: bool,
}

fn make_ssh_transport(
    tofu: bool,
) -> (
    Arc<dyn Transport>,
    Option<mpsc::UnboundedReceiver<HostKeyChallenge>>,
) {
    if tofu {
        let prompt: Arc<dyn HostKeyPrompt> = Arc::new(TrustOnFirstUse);
        (
            Arc::new(SshTransport::new(
                KnownHosts::open_default(),
                prompt,
                AuthConfig::default(),
            )),
            None,
        )
    } else {
        let (prompt, rx) = ChannelHostKeyPrompt::new();
        (
            Arc::new(SshTransport::new(
                KnownHosts::open_default(),
                Arc::new(prompt),
                AuthConfig::default(),
            )),
            Some(rx),
        )
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    let rt = tokio::runtime::Runtime::new()?;
    let persisted_cfg = AppConfig::load_default();

    let (transport, hosts, host_key_rx, is_local_mode): (
        Arc<dyn Transport>,
        Vec<_>,
        Option<mpsc::UnboundedReceiver<HostKeyChallenge>>,
        bool,
    ) = if let Some(n) = cli.local {
        (
            Arc::new(LocalPtyTransport::default()),
            demo_local_hosts(n),
            None,
            true,
        )
    } else if cli.ansible.is_some() || !cli.hosts.is_empty() {
        let mut hosts = Vec::new();
        if let Some(ansible_path) = cli.ansible {
            hosts.extend(AnsibleInventory::new(ansible_path, cli.group).list_hosts()?);
        }
        if !cli.hosts.is_empty() {
            let ssh_inv = SshConfigInventory::load_default();
            hosts.extend(cli.hosts.iter().map(|h| ssh_inv.resolve_host(h)));
        }
        let (t, rx) = make_ssh_transport(cli.tofu);
        (t, hosts, rx, false)
    } else {
        (
            Arc::new(LocalPtyTransport::default()),
            demo_local_hosts(4),
            None,
            true,
        )
    };

    let overrides = CliOverrides {
        theme: cli.theme.map(|t| t.as_str().to_string()),
        max_cols: cli.max_cols,
        max_rows: cli.max_rows,
        is_local_mode,
    };

    let mut fleet = FleetManager::new(
        transport,
        hosts,
        PtySize::default(),
        persisted_cfg.max_scrollback,
    )?;
    fleet.normalize_diff = persisted_cfg.normalize_diff;

    FleetApp::run(rt, fleet, persisted_cfg, overrides, host_key_rx)
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    #[test]
    fn manpage_documents_all_cli_flags() {
        let manpage = include_str!("../../../assets/a440mux.1");
        let cmd = Cli::command();
        for arg in cmd.get_arguments() {
            if let Some(long) = arg.get_long() {
                let escaped = format!(r"\-\-{}", long.replace('-', r"\-"));
                assert!(
                    manpage.contains(&escaped),
                    "CLI flag --{long} is missing from assets/a440mux.1"
                );
            }
        }
    }
}
