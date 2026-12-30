//! OpenSSH `~/.ssh/config` parser with wildcard matching and ProxyJump support.

use std::path::{Path, PathBuf};

/// Whether remote hosts may use the local ssh-agent (`ForwardAgent`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ForwardAgent {
    #[default]
    No,
    Yes,
    /// Forward this agent instead: a socket path, or `$NAME` of a variable holding one.
    Socket(String),
}

impl ForwardAgent {
    fn parse(value: &str) -> Self {
        match value {
            v if v.eq_ignore_ascii_case("yes") => Self::Yes,
            v if v.is_empty() || v.eq_ignore_ascii_case("no") => Self::No,
            v => Self::Socket(v.to_string()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostBlock {
    pub patterns: Vec<String>,
    /// Enclosing `Host` pattern conditions inherited from parent `Include` directives.
    pub guard_patterns: Vec<Vec<String>>,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<PathBuf>,
    pub identities_only: Option<bool>,
    pub identity_agent: Option<String>,
    pub proxy_jump: Option<String>,
    pub proxy_command: Option<String>,
    pub user_known_hosts_file: Option<String>,
    pub forward_agent: Option<ForwardAgent>,
    pub server_alive_interval: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHost {
    pub alias: String,
    pub hostname: String,
    pub user: String,
    pub port: u16,
    pub identity_files: Vec<PathBuf>,
    pub identities_only: bool,
    pub identity_agent: Option<String>,
    pub proxy_jump: Vec<String>,
    pub proxy_command: Option<String>,
    pub user_known_hosts_file: Option<PathBuf>,
    pub forward_agent: ForwardAgent,
    pub server_alive_interval: u64,
}

#[derive(Debug, Clone, Default)]
pub struct SshConfig {
    pub blocks: Vec<HostBlock>,
}

impl SshConfig {
    pub fn load_default() -> Self {
        let Some(home) = dirs::home_dir() else {
            return Self::default();
        };
        let path = home.join(".ssh").join("config");
        Self::load_from_path(&path).unwrap_or_default()
    }

    pub fn load_from_path(path: &Path) -> std::io::Result<Self> {
        let mut blocks = Vec::new();
        let root_dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::load_into(path, &root_dir, 0, &[], &mut blocks)?;
        Ok(Self { blocks })
    }

    fn load_into(
        path: &Path,
        root_dir: &Path,
        depth: usize,
        enclosing_guards: &[Vec<String>],
        blocks: &mut Vec<HostBlock>,
    ) -> std::io::Result<()> {
        if depth > 4 {
            return Ok(());
        }
        let content = std::fs::read_to_string(path)?;
        Self::parse_into(&content, Some(root_dir), depth, enclosing_guards, blocks);
        Ok(())
    }

    pub fn parse(input: &str) -> Self {
        let mut blocks: Vec<HostBlock> = Vec::new();
        Self::parse_into(input, None, 0, &[], &mut blocks);
        Self { blocks }
    }

    fn parse_into(
        input: &str,
        include_base: Option<&Path>,
        depth: usize,
        enclosing_guards: &[Vec<String>],
        blocks: &mut Vec<HostBlock>,
    ) {
        let mut current: Option<HostBlock> = None;

        for raw_line in input.lines() {
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }

            let Some((key, val)) = split_kv(line) else {
                continue;
            };
            let key_lower = key.to_ascii_lowercase();

            if key_lower == "include" {
                let prev_patterns = current.as_ref().map(|b| b.patterns.clone());
                if let Some(base) = include_base {
                    if let Some(block) = current.take() {
                        blocks.push(block);
                    }
                    let mut nested_guards = enclosing_guards.to_vec();
                    if let Some(ref pats) = prev_patterns {
                        nested_guards.push(pats.clone());
                    }
                    for pat in val.split_whitespace() {
                        let expanded = if pat.starts_with('~') {
                            expand_tilde(pat)
                        } else {
                            let p = Path::new(pat);
                            if p.is_absolute() {
                                p.to_path_buf()
                            } else {
                                base.join(p)
                            }
                        };
                        for inc_path in expand_include_glob(&expanded) {
                            let _ =
                                Self::load_into(&inc_path, base, depth + 1, &nested_guards, blocks);
                        }
                    }
                    if let Some(patterns) = prev_patterns {
                        current = Some(HostBlock {
                            patterns,
                            guard_patterns: enclosing_guards.to_vec(),
                            ..Default::default()
                        });
                    }
                }
                continue;
            }

            if key_lower == "host" {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                let patterns = val
                    .split_whitespace()
                    .map(|s| unquote_outer(s).to_string())
                    .collect();
                current = Some(HostBlock {
                    patterns,
                    guard_patterns: enclosing_guards.to_vec(),
                    ..Default::default()
                });
                continue;
            }

            if key_lower == "match" {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                let patterns = if unquote_outer(val).trim().eq_ignore_ascii_case("all") {
                    vec!["*".to_string()]
                } else {
                    Vec::new()
                };
                current = Some(HostBlock {
                    patterns,
                    guard_patterns: enclosing_guards.to_vec(),
                    ..Default::default()
                });
                continue;
            }

            // Options before any `Host` line apply to `*` (still scoped by enclosing_guards)
            let block = current.get_or_insert_with(|| HostBlock {
                patterns: vec!["*".to_string()],
                guard_patterns: enclosing_guards.to_vec(),
                ..Default::default()
            });

            match key_lower.as_str() {
                "hostname" => {
                    if block.hostname.is_none() {
                        block.hostname = Some(unquote_outer(val).to_string());
                    }
                }
                "user" => {
                    if block.user.is_none() {
                        block.user = Some(unquote_outer(val).to_string());
                    }
                }
                "port" => {
                    if block.port.is_none()
                        && let Ok(p) = unquote_outer(val).parse::<u16>()
                    {
                        block.port = Some(p);
                    }
                }
                "identityfile" => {
                    block.identity_files.push(expand_tilde(unquote_outer(val)));
                }
                "proxyjump" => {
                    // OpenSSH first-match-wins across both ProxyJump and ProxyCommand (whichever
                    // appears first wins; preserve `"none"` to block fallback to wildcard blocks).
                    if block.proxy_jump.is_none() && block.proxy_command.is_none() {
                        block.proxy_jump = Some(unquote_outer(val).to_string());
                    }
                }
                "proxycommand" => {
                    if block.proxy_command.is_none() && block.proxy_jump.is_none() {
                        block.proxy_command = Some(val.to_string());
                    }
                }
                "userknownhostsfile" => {
                    if block.user_known_hosts_file.is_none() {
                        block.user_known_hosts_file = Some(val.to_string());
                    }
                }
                "forwardagent" => {
                    if block.forward_agent.is_none() {
                        block.forward_agent = Some(ForwardAgent::parse(unquote_outer(val)));
                    }
                }
                "identitiesonly" => {
                    if block.identities_only.is_none() {
                        block.identities_only =
                            Some(unquote_outer(val).eq_ignore_ascii_case("yes"));
                    }
                }
                "identityagent" => {
                    if block.identity_agent.is_none() {
                        block.identity_agent = Some(unquote_outer(val).to_string());
                    }
                }
                "serveraliveinterval" => {
                    if block.server_alive_interval.is_none()
                        && let Ok(secs) = unquote_outer(val).parse::<u64>()
                    {
                        block.server_alive_interval = Some(secs);
                    }
                }
                _ => {}
            }
        }

        if let Some(block) = current {
            blocks.push(block);
        }
    }

    /// Resolve a host alias using OpenSSH first-match-wins semantics.
    pub fn resolve(&self, alias: &str) -> ResolvedHost {
        let mut hostname: Option<String> = None;
        let mut user: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut identity_files: Vec<PathBuf> = Vec::new();
        let mut proxy_jump: Option<String> = None;
        let mut proxy_command: Option<String> = None;
        let mut user_known_hosts_file: Option<String> = None;
        let mut forward_agent: Option<ForwardAgent> = None;
        let mut identities_only: Option<bool> = None;
        let mut identity_agent: Option<String> = None;
        let mut server_alive_interval: Option<u64> = None;

        for block in &self.blocks {
            if !patterns_match(&block.patterns, alias)
                || !block
                    .guard_patterns
                    .iter()
                    .all(|g| patterns_match(g, alias))
            {
                continue;
            }
            if hostname.is_none() {
                hostname = block.hostname.clone();
            }
            if user.is_none() {
                user = block.user.clone();
            }
            if port.is_none() {
                port = block.port;
            }
            identity_files.extend(block.identity_files.iter().cloned());
            if proxy_jump.is_none() && proxy_command.is_none() {
                if block.proxy_jump.is_some() {
                    proxy_jump = block.proxy_jump.clone();
                } else if block.proxy_command.is_some() {
                    proxy_command = block.proxy_command.clone();
                }
            }
            if user_known_hosts_file.is_none() {
                user_known_hosts_file = block.user_known_hosts_file.clone();
            }
            if forward_agent.is_none() {
                forward_agent = block.forward_agent.clone();
            }
            if identities_only.is_none() {
                identities_only = block.identities_only;
            }
            if identity_agent.is_none() {
                identity_agent = block.identity_agent.clone();
            }
            if server_alive_interval.is_none() {
                server_alive_interval = block.server_alive_interval;
            }
        }

        let default_user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "root".to_string());
        let resolved_user = user.unwrap_or(default_user);
        let resolved_port = port.unwrap_or(22);
        let resolved_hostname = hostname
            .unwrap_or_else(|| alias.to_string())
            .replace("%h", alias)
            .replace("%p", &resolved_port.to_string())
            .replace("%r", &resolved_user);

        let jumps = proxy_jump
            .filter(|pj| !pj.eq_ignore_ascii_case("none"))
            .map(|pj| {
                pj.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                    .collect()
            })
            .unwrap_or_default();

        let resolved_proxy_cmd = proxy_command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("none"));
        let resolved_known_hosts = user_known_hosts_file
            .as_deref()
            .and_then(first_path_token)
            .map(|p| {
                if p.eq_ignore_ascii_case("none") {
                    if cfg!(windows) {
                        PathBuf::from("NUL")
                    } else {
                        PathBuf::from("/dev/null")
                    }
                } else {
                    expand_tilde(p)
                }
            });

        ResolvedHost {
            alias: alias.to_string(),
            hostname: resolved_hostname,
            user: resolved_user,
            port: resolved_port,
            identity_files,
            identities_only: identities_only.unwrap_or(false),
            identity_agent,
            proxy_jump: jumps,
            proxy_command: resolved_proxy_cmd,
            user_known_hosts_file: resolved_known_hosts,
            forward_agent: forward_agent.unwrap_or_default(),
            server_alive_interval: server_alive_interval.unwrap_or(30),
        }
    }

    /// Return all concrete (non-wildcard, non-negated) host aliases declared in the config.
    pub fn list_concrete_hosts(&self) -> Vec<String> {
        let mut out = Vec::new();
        for block in &self.blocks {
            for pat in &block.patterns {
                if !pat.contains('*')
                    && !pat.contains('?')
                    && !pat.starts_with('!')
                    && !out.contains(pat)
                {
                    out.push(pat.clone());
                }
            }
        }
        out
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let mut split_idx = None;
    for (idx, ch) in line.char_indices() {
        if ch.is_whitespace() || ch == '=' {
            split_idx = Some(idx);
            break;
        }
    }
    let idx = split_idx?;
    let key = &line[..idx];
    let rest = line[idx..].trim_start_matches(|c: char| c.is_whitespace() || c == '=');
    let val = rest.trim();
    if key.is_empty() || val.is_empty() {
        return None;
    }
    Some((key, val))
}

fn unquote_outer(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(s)
}

fn first_path_token(s: &str) -> Option<&str> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"').unwrap_or(rest.len());
        let tok = &rest[..end];
        (!tok.is_empty()).then_some(tok)
    } else {
        s.split_whitespace().next().filter(|t| !t.is_empty())
    }
}

/// The agent socket at a path, or in the variable `$NAME`.
pub(crate) fn agent_socket_path(value: &str) -> Option<PathBuf> {
    match value.strip_prefix('$') {
        Some(name) => std::env::var_os(name).map(PathBuf::from),
        None => Some(expand_tilde(value)),
    }
}

pub(crate) fn expand_tilde(path: &str) -> PathBuf {
    if path == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    if let Some(stripped) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    PathBuf::from(path)
}

fn expand_include_glob(pattern_path: &Path) -> Vec<PathBuf> {
    let Some(file_pat) = pattern_path.file_name().and_then(|f| f.to_str()) else {
        return Vec::new();
    };
    if !file_pat.contains('*') && !file_pat.contains('?') {
        return if pattern_path.is_file() {
            vec![pattern_path.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let Some(parent) = pattern_path.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matched: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| wildcard_match(file_pat, n))
        })
        .collect();
    matched.sort();
    matched
}

fn patterns_match(patterns: &[String], host: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    let mut matched_positive = false;
    for pat in patterns {
        let pat_lower = pat.to_ascii_lowercase();
        if let Some(neg) = pat_lower.strip_prefix('!') {
            if wildcard_match(neg, &host_lower) {
                return false;
            }
        } else if wildcard_match(&pat_lower, &host_lower) {
            matched_positive = true;
        }
    }
    matched_positive
}

pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wildcards_proxyjump_and_first_match_wins() {
        let cfg = SshConfig::parse(
            r#"
            # Prod web cluster
            Host web-* !web-canary
                User deploy
                Port 2222
                ProxyJump bastion.internal,jump2.internal
                IdentityFile ~/.ssh/id_prod

            Host web-01
                HostName 10.0.1.11
                User override_ignored_because_first_wins

            Host bastion.internal
                ProxyJump none

            Host *
                User fallback
                ProxyJump bastion.internal
                ServerAliveInterval 15
            "#,
        );

        let web01 = cfg.resolve("web-01");
        assert_eq!(web01.hostname, "10.0.1.11");
        assert_eq!(web01.user, "deploy");
        assert_eq!(web01.port, 2222);
        assert_eq!(web01.proxy_jump, vec!["bastion.internal", "jump2.internal"]);
        assert_eq!(web01.server_alive_interval, 15);
        assert_eq!(web01.identity_files.len(), 1);

        let bastion = cfg.resolve("bastion.internal");
        assert!(bastion.proxy_jump.is_empty());

        let canary = cfg.resolve("web-canary");
        assert_eq!(canary.user, "fallback");
        assert_eq!(canary.port, 22);
        assert_eq!(canary.proxy_jump, vec!["bastion.internal"]);

        assert_eq!(
            cfg.list_concrete_hosts(),
            vec!["web-01", "bastion.internal"]
        );
    }

    #[test]
    fn parses_agent_and_identity_restrictions() {
        let cfg = SshConfig::parse(
            r#"
            Host strict
                IdentitiesOnly yes
                ForwardAgent yes
                IdentityAgent "~/with space/agent.sock"
                IdentityFile ~/.ssh/id_strict
            Host socket
                ForwardAgent /run/agent.sock
            Host *
                IdentitiesOnly no
                IdentityAgent none
                ForwardAgent no
            "#,
        );
        let strict = cfg.resolve("strict");
        assert!(strict.identities_only);
        assert_eq!(strict.forward_agent, ForwardAgent::Yes);
        let agent = strict.identity_agent.as_deref();
        assert_eq!(agent, Some("~/with space/agent.sock"));
        let socket = cfg.resolve("socket");
        assert_eq!(socket.identity_agent.as_deref(), Some("none"));
        assert!(!socket.identities_only);
        let path = ForwardAgent::Socket("/run/agent.sock".into());
        assert_eq!(socket.forward_agent, path);
        assert_eq!(cfg.resolve("other").forward_agent, ForwardAgent::No);
        // Handing out the agent must always be a choice.
        let unset = SshConfig::default().resolve("other");
        assert!(!unset.identities_only);
        assert_eq!(unset.identity_agent, None);
        assert_eq!(unset.forward_agent, ForwardAgent::No);
    }

    #[test]
    fn match_block_does_not_leak_and_bare_ipv6_parses() {
        let cfg = SshConfig::parse(
            r#"
            Host app-01
                HostName 10.0.0.1

            Match exec "test -f /nonexistent"
                User leaked_user
                ProxyJump leaked_jump

            Host *
                User default_user
            "#,
        );
        let app = cfg.resolve("app-01");
        assert_eq!(app.user, "default_user");
        assert!(app.proxy_jump.is_empty());

        let bare_v6 = crate::ssh::parse_jump_spec("admin@2001:db8::1", &cfg);
        assert_eq!(bare_v6.user, "admin");
        assert_eq!(bare_v6.hostname, "2001:db8::1");
        assert_eq!(bare_v6.port, 22);

        let bracket_v6 = crate::ssh::parse_jump_spec("admin@[2001:db8::1]:2222", &cfg);
        assert_eq!(bracket_v6.hostname, "2001:db8::1");
        assert_eq!(bracket_v6.port, 2222);

        // user@host splits at the last '@' and Host matching is case-insensitive
        let at_user = crate::ssh::parse_jump_spec("alice@corp@APP-01", &cfg);
        assert_eq!(at_user.user, "alice@corp");
        assert_eq!(at_user.hostname, "10.0.0.1");
    }

    #[test]
    fn include_inside_host_is_scoped_and_nested_relative_paths_resolve_from_root() {
        let dir =
            std::env::temp_dir().join(format!("a440mux_test_ssh_include_{}", std::process::id()));
        let sub = dir.join("conf.d");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub).unwrap();

        // Nested file referenced relative to root `dir`, not `conf.d`
        std::fs::write(dir.join("nested.conf"), "Port 2299\n").unwrap();
        std::fs::write(
            sub.join("prod.conf"),
            "User prod_included\nInclude nested.conf\n",
        )
        .unwrap();
        let main_cfg = dir.join("config");
        std::fs::write(
            &main_cfg,
            "\
Host prod-*
    Include conf.d/prod.conf
    ProxyJump prod-bastion

Match all
    ServerAliveInterval 45

Host *
    User fallback_user
",
        )
        .unwrap();

        let cfg = SshConfig::load_from_path(&main_cfg).unwrap();

        // prod-01 inherits included User, nested Port, post-Include ProxyJump, and Match all keepalive
        let prod = cfg.resolve("prod-01");
        assert_eq!(prod.user, "prod_included");
        assert_eq!(prod.port, 2299);
        assert_eq!(prod.proxy_jump, vec!["prod-bastion"]);
        assert_eq!(prod.server_alive_interval, 45);

        // dev-01 must NOT receive anything from the Include inside `Host prod-*` or its post-Include options
        let dev = cfg.resolve("dev-01");
        assert_eq!(dev.user, "fallback_user");
        assert_eq!(dev.port, 22);
        assert!(dev.proxy_jump.is_empty());
        assert_eq!(dev.server_alive_interval, 45);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_proxy_command_and_user_known_hosts_file() {
        let cfg = SshConfig::parse(
            r#"
Host direct.corp.example
    ProxyCommand none

Host jump-first.corp.example
    ProxyJump bastion.corp.example
    ProxyCommand /usr/local/bin/corp-proxy %h %p

Host *.corp.example
    User ops
    ProxyCommand ~/.ssh/corp-proxy %h %p
    ProxyJump ignored-bastion
    UserKnownHostsFile /tmp/known_hosts_corp
    IdentityFile /tmp/corp-key
"#,
        );
        let h = cfg.resolve("worker-01.eu.corp.example");
        assert_eq!(h.user, "ops");
        assert_eq!(h.proxy_command.as_deref(), Some("~/.ssh/corp-proxy %h %p"));
        assert!(h.proxy_jump.is_empty());
        assert_eq!(
            h.user_known_hosts_file.as_deref(),
            Some(Path::new("/tmp/known_hosts_corp"))
        );

        // `ProxyCommand none` overrides the wildcard block via first-match-wins.
        let direct = cfg.resolve("direct.corp.example");
        assert_eq!(direct.proxy_command, None);

        // `ProxyJump` appearing before `ProxyCommand` wins.
        let jf = cfg.resolve("jump-first.corp.example");
        assert_eq!(jf.proxy_jump, vec!["bastion.corp.example"]);
        assert_eq!(jf.proxy_command, None);
    }

    #[test]
    fn preserves_quotes_in_proxy_command_and_parses_known_hosts_edge_cases() {
        let cfg = SshConfig::parse(
            r#"
Host quoted-cmd
    ProxyCommand sh -c "exec nc %h %p"
    UserKnownHostsFile "/tmp/my known hosts" /tmp/fallback

Host quoted-bin
    ProxyCommand "/opt/my proxy/bin" %h %p
    UserKnownHostsFile none
"#,
        );
        let a = cfg.resolve("quoted-cmd");
        assert_eq!(a.proxy_command.as_deref(), Some(r#"sh -c "exec nc %h %p""#));
        assert_eq!(
            a.user_known_hosts_file.as_deref(),
            Some(Path::new("/tmp/my known hosts"))
        );

        let b = cfg.resolve("quoted-bin");
        assert_eq!(
            b.proxy_command.as_deref(),
            Some(r#""/opt/my proxy/bin" %h %p"#)
        );
        assert_eq!(
            b.user_known_hosts_file.as_deref(),
            Some(Path::new(if cfg!(windows) { "NUL" } else { "/dev/null" }))
        );
    }
}
