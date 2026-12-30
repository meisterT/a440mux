use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use fleet_core::FleetManager;
use fleet_inventory::{AnsibleInventory, SshConfigInventory, demo_local_hosts};
use fleet_transport::{
    AuthConfig, ChannelCredentialPrompt, ChannelHostKeyPrompt, HostKeyPrompt, KnownHosts,
    LocalPtyTransport, PtySize, SshTransport, Transport, TrustOnFirstUse,
};
use fleet_ui::config::AppConfig;
use fleet_ui::{CliOverrides, FleetApp, Prompts};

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
    about = "A ClusterSSH replacement written in Rust"
)]
struct Cli {
    /// SSH host aliases (resolved via ~/.ssh/config) or [user@]host[:port] targets
    hosts: Vec<String>,

    /// Log in as this user on every host (overrides ssh config / inventory)
    #[arg(short = 'l', long)]
    user: Option<String>,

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

fn make_ssh_transport(tofu: bool) -> (Arc<dyn Transport>, Prompts) {
    let (host_key_prompt, host_keys): (Arc<dyn HostKeyPrompt>, _) = if tofu {
        (Arc::new(TrustOnFirstUse), None)
    } else {
        let (prompt, rx) = ChannelHostKeyPrompt::new();
        (Arc::new(prompt), Some(rx))
    };
    let (credential_prompt, credentials) = ChannelCredentialPrompt::new();
    let transport = SshTransport::new(
        KnownHosts::open_default(),
        host_key_prompt,
        AuthConfig::default(),
    )
    .with_credential_prompt(Arc::new(credential_prompt));
    let prompts = Prompts {
        host_keys,
        credentials: Some(credentials),
    };
    (Arc::new(transport), prompts)
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    let rt = tokio::runtime::Runtime::new()?;
    let persisted_cfg = AppConfig::load_default();

    let (transport, hosts, prompts, is_local_mode): (Arc<dyn Transport>, Vec<_>, Prompts, bool) =
        if let Some(n) = cli.local {
            (
                Arc::new(LocalPtyTransport::default()),
                demo_local_hosts(n),
                Prompts::default(),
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
            if let Some(u) = &cli.user {
                hosts.iter_mut().for_each(|h| h.user = u.clone());
            }
            let (t, prompts) = make_ssh_transport(cli.tofu);
            (t, hosts, prompts, false)
        } else {
            (
                Arc::new(LocalPtyTransport::default()),
                demo_local_hosts(4),
                Prompts::default(),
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

    FleetApp::run(rt, fleet, persisted_cfg, overrides, prompts)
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
