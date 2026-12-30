//! Ansible INI inventory parser supporting groups, `[group:vars]`, `[group:children]`,
//! host variables (`ansible_host`, `ansible_user`, `ansible_port`, `ansible_ssh_private_key_file`),
//! and numeric range patterns like `web-[01:04].example.com`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use fleet_transport::SshConfig;

use crate::{HostEntry, InventoryError};

pub struct AnsibleInventory {
    path: PathBuf,
    group_filter: Option<String>,
}

impl AnsibleInventory {
    pub fn new(path: PathBuf, group_filter: Option<String>) -> Self {
        Self { path, group_filter }
    }

    pub fn parse_str(
        content: &str,
        group_filter: Option<&str>,
    ) -> Result<Vec<HostEntry>, InventoryError> {
        Self::parse_str_with_ssh_config(content, group_filter, &SshConfig::default())
    }

    pub fn parse_str_with_ssh_config(
        content: &str,
        group_filter: Option<&str>,
        ssh_config: &SshConfig,
    ) -> Result<Vec<HostEntry>, InventoryError> {
        let mut group_order: Vec<String> = Vec::new();
        let mut group_hosts: BTreeMap<String, Vec<RawHost>> = BTreeMap::new();
        let mut group_vars: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut group_children: BTreeMap<String, Vec<String>> = BTreeMap::new();

        #[derive(Clone)]
        enum Section {
            Hosts(String),
            Vars(String),
            Children(String),
        }

        let mut section = Section::Hosts("ungrouped".to_string());

        for raw_line in content.lines() {
            let line = strip_inline_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let header = &line[1..line.len() - 1].trim();
                if let Some((grp, kind)) = header.split_once(':') {
                    match kind.trim() {
                        "vars" => section = Section::Vars(grp.trim().to_string()),
                        "children" => section = Section::Children(grp.trim().to_string()),
                        _ => section = Section::Hosts(grp.trim().to_string()),
                    }
                } else {
                    section = Section::Hosts((*header).to_string());
                }
                continue;
            }

            match &section {
                Section::Vars(grp) => {
                    if let Some((k, v)) = line.split_once('=') {
                        group_vars
                            .entry(grp.clone())
                            .or_default()
                            .insert(k.trim().to_string(), unquote(v.trim()));
                    }
                }
                Section::Children(grp) => {
                    let child = line.split_whitespace().next().unwrap_or("");
                    if !child.is_empty() {
                        group_children
                            .entry(grp.clone())
                            .or_default()
                            .push(child.to_string());
                    }
                }
                Section::Hosts(grp) => {
                    let tokens = split_host_tokens(line);
                    let Some(host_pattern) = tokens.first().map(String::as_str) else {
                        continue;
                    };
                    let mut vars = BTreeMap::new();
                    for token in tokens.iter().skip(1) {
                        if let Some((k, v)) = token.split_once('=') {
                            vars.insert(k.trim().to_string(), unquote(v.trim()));
                        }
                    }
                    if !group_hosts.contains_key(grp) {
                        group_order.push(grp.clone());
                    }
                    for expanded in expand_host_range(host_pattern) {
                        group_hosts.entry(grp.clone()).or_default().push(RawHost {
                            alias: expanded,
                            vars: vars.clone(),
                        });
                    }
                }
            }
        }

        // Build child -> direct parents map so we can walk ancestors by true depth
        let mut direct_parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (parent, children) in &group_children {
            for child in children {
                direct_parents
                    .entry(child.clone())
                    .or_default()
                    .push(parent.clone());
            }
        }

        let all_vars = group_vars.get("all").cloned().unwrap_or_default();

        // Merge hosts by alias (preserving first-seen order).
        // Collect all direct groups and host-level vars first so group vars can be applied
        // in strict ancestor-to-child order even when a host appears in multiple groups.
        type MergedHost = (BTreeSet<String>, BTreeMap<String, String>);
        let mut merged_order: Vec<String> = Vec::new();
        let mut merged_hosts: BTreeMap<String, MergedHost> = BTreeMap::new();

        for grp in &group_order {
            let Some(raws) = group_hosts.get(grp) else {
                continue;
            };
            for raw in raws {
                if !merged_hosts.contains_key(&raw.alias) {
                    merged_order.push(raw.alias.clone());
                }
                let entry = merged_hosts
                    .entry(raw.alias.clone())
                    .or_insert_with(|| (BTreeSet::new(), BTreeMap::new()));
                entry.0.insert(grp.clone());
                for (k, v) in &raw.vars {
                    entry.1.insert(k.clone(), v.clone());
                }
            }
        }

        let mut out = Vec::new();
        for alias in merged_order {
            let Some((direct_groups, host_vars)) = merged_hosts.remove(&alias) else {
                continue;
            };
            let ordered_groups = all_groups_by_depth(&direct_groups, &direct_parents);
            let mut groups: BTreeSet<String> = BTreeSet::new();
            let mut vars = all_vars.clone();
            for g in &ordered_groups {
                if let Some(gvars) = group_vars.get(g) {
                    for (k, v) in gvars {
                        vars.insert(k.clone(), v.clone());
                    }
                }
                if g != "ungrouped" {
                    groups.insert(g.clone());
                }
            }
            vars.extend(host_vars);
            if let Some(filter) = group_filter {
                let matches_filter = match filter {
                    "all" => true,
                    "ungrouped" => groups.is_empty(),
                    other => groups.contains(other),
                };
                if !matches_filter {
                    continue;
                }
            }

            let (alias_host, alias_port) = split_host_port(&alias);
            let explicit_host = vars
                .get("ansible_host")
                .or_else(|| vars.get("ansible_ssh_host"));
            let lookup_key = explicit_host.map(String::as_str).unwrap_or(alias_host);
            let ssh = ssh_config.resolve(lookup_key);

            let hostname = ssh.hostname;
            let port = vars
                .get("ansible_port")
                .or_else(|| vars.get("ansible_ssh_port"))
                .and_then(|p| p.parse::<u16>().ok())
                .or(alias_port)
                .unwrap_or(ssh.port);
            let user = vars
                .get("ansible_user")
                .or_else(|| vars.get("ansible_ssh_user"))
                .cloned()
                .unwrap_or(ssh.user);
            let identity_files = vars
                .get("ansible_ssh_private_key_file")
                .map(|p| vec![expand_tilde(p)])
                .unwrap_or(ssh.identity_files);

            let tags: Vec<String> = groups.into_iter().collect();

            out.push(HostEntry {
                alias,
                hostname,
                port,
                user,
                tags,
                identity_files,
                identities_only: ssh.identities_only,
                identity_agent: ssh.identity_agent,
                forward_agent: ssh.forward_agent,
                proxy_jump: ssh.proxy_jump,
                proxy_command: ssh.proxy_command,
                user_known_hosts_file: ssh.user_known_hosts_file,
                keepalive_interval_secs: ssh.server_alive_interval,
            });
        }

        Ok(out)
    }

    pub fn list_hosts(&self) -> Result<Vec<HostEntry>, InventoryError> {
        let content = std::fs::read_to_string(&self.path)?;
        let ssh_config = SshConfig::load_default();
        Self::parse_str_with_ssh_config(&content, self.group_filter.as_deref(), &ssh_config)
    }
}

#[derive(Clone)]
struct RawHost {
    alias: String,
    vars: BTreeMap<String, String>,
}

/// Return all direct and ancestor groups ordered from deepest ancestor down to direct child
/// groups so more-specific child groups override less-specific parent groups even when a host
/// is listed in both a parent and a child group.
fn all_groups_by_depth(
    direct_groups: &BTreeSet<String>,
    direct_parents: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut depths: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    for g in direct_groups {
        depths.insert(g.clone(), 0);
        queue.push_back((g.clone(), 0));
    }
    while let Some((cur, d)) = queue.pop_front() {
        if d >= 32 {
            continue;
        }
        if let Some(parents) = direct_parents.get(&cur) {
            for p in parents {
                if p == &cur {
                    continue;
                }
                let next_d = d + 1;
                let prev = depths.get(p).copied();
                if prev.is_none_or(|old| next_d > old) {
                    depths.insert(p.clone(), next_d);
                    queue.push_back((p.clone(), next_d));
                }
            }
        }
    }
    let mut ordered: Vec<(String, usize)> = depths.into_iter().collect();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ordered.into_iter().map(|(g, _)| g).collect()
}

fn strip_inline_comment(line: &str) -> &str {
    // In Ansible INI inventories, `;` only starts a full-line comment, while `#` can start an inline comment.
    if line.trim_start().starts_with(';') {
        return "";
    }
    let mut quote: Option<char> = None;
    for (idx, ch) in line.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '#' => return &line[..idx],
            None => {}
        }
    }
    line
}

fn unquote(s: &str) -> String {
    s.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| {
            s.strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
        })
        .unwrap_or(s)
        .to_string()
}

/// Split an Ansible host line into whitespace-separated tokens while preserving quoted values with spaces.
fn split_host_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                cur.push(ch);
            }
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                cur.push(ch);
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn split_host_port(host: &str) -> (&str, Option<u16>) {
    if let Some(rest) = host.strip_prefix('[')
        && let Some((bracketed, after)) = rest.split_once(']')
    {
        let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        return (bracketed, port);
    }
    if let Some((h, p)) = host.rsplit_once(':')
        && !h.contains(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return (h, Some(port));
    }
    (host, None)
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    PathBuf::from(path)
}

/// Expand a single numeric range like `web-[01:03].local` into `["web-01.local", "web-02.local", "web-03.local"]`.
fn expand_host_range(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('[') else {
        return vec![pattern.to_string()];
    };
    let Some(close_rel) = pattern[open + 1..].find(']') else {
        return vec![pattern.to_string()];
    };
    let close = open + 1 + close_rel;
    let inner = &pattern[open + 1..close];
    let Some((start_s, end_s)) = inner.split_once(':') else {
        return vec![pattern.to_string()];
    };
    let (Ok(start), Ok(end)) = (start_s.parse::<usize>(), end_s.parse::<usize>()) else {
        return vec![pattern.to_string()];
    };
    if start > end || end - start > 500 {
        return vec![pattern.to_string()];
    }

    let width = if start_s.starts_with('0') && start_s.len() > 1 {
        start_s.len()
    } else {
        0
    };
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];

    (start..=end)
        .map(|n| {
            if width > 0 {
                format!("{prefix}{n:0width$}{suffix}")
            } else {
                format!("{prefix}{n}{suffix}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ansible_ini_with_ranges_vars_and_children() {
        let ini = r#"
[web]
web-[01:03].eu ansible_user=deploy
web-canary ansible_host=10.0.1.99 ansible_port=2222

[db]
db-01 ansible_host=10.0.2.10

[prod:children]
web
db

[prod:vars]
ansible_user=ops
ansible_ssh_private_key_file=~/.ssh/id_prod
"#;
        let hosts = AnsibleInventory::parse_str(ini, None).unwrap();
        assert_eq!(hosts.len(), 5);
        assert_eq!(hosts[0].alias, "web-01.eu");
        assert_eq!(hosts[0].user, "deploy"); // host var overrides group var
        assert!(hosts[0].tags.contains(&"web".to_string()));
        assert!(hosts[0].tags.contains(&"prod".to_string()));

        assert_eq!(hosts[3].alias, "web-canary");
        assert_eq!(hosts[3].hostname, "10.0.1.99");
        assert_eq!(hosts[3].port, 2222);

        let db_only = AnsibleInventory::parse_str(ini, Some("db")).unwrap();
        assert_eq!(db_only.len(), 1);
        assert_eq!(db_only[0].alias, "db-01");
        assert_eq!(db_only[0].user, "ops");
    }

    #[test]
    fn ansible_precedence_and_ipv6_literals() {
        let ini = r#"
[app]
app-01 ansible_user=host_user
2001:db8::1
[2001:db8::2]:2222

[app:vars]
ansible_user=child_user

[prod:children]
app

[prod:vars]
ansible_user=parent_user

[extra]
app-01

[extra:vars]
ansible_user=other_group_user
"#;
        let hosts = AnsibleInventory::parse_str(ini, None).unwrap();
        assert_eq!(hosts[0].alias, "app-01");
        assert_eq!(hosts[0].user, "host_user");

        assert_eq!(hosts[1].hostname, "2001:db8::1");
        assert_eq!(hosts[1].port, 22);
        assert_eq!(hosts[1].user, "child_user");

        assert_eq!(hosts[2].hostname, "2001:db8::2");
        assert_eq!(hosts[2].port, 2222);
    }

    #[test]
    fn ansible_resolves_ssh_config_depth_and_builtin_groups() {
        let ini = r#"
; full-line comment
solo-host

[leaf]
web-01 some_var=a;b ansible_port=2200

[mid:children]
leaf

[mid:vars]
ansible_user=mid_user

[top:children]
mid

[top:vars]
ansible_user=top_user
"#;
        let ssh = SshConfig::parse(
            r#"
            Host web-*
                ProxyJump bastion.internal
                User ssh_user
                Port 2222
            "#,
        );
        let all = AnsibleInventory::parse_str_with_ssh_config(ini, Some("all"), &ssh).unwrap();
        assert_eq!(all.len(), 2);

        let ungrouped =
            AnsibleInventory::parse_str_with_ssh_config(ini, Some("ungrouped"), &ssh).unwrap();
        assert_eq!(ungrouped.len(), 1);
        assert_eq!(ungrouped[0].alias, "solo-host");

        let leaf = AnsibleInventory::parse_str_with_ssh_config(ini, Some("leaf"), &ssh).unwrap();
        assert_eq!(leaf.len(), 1);
        assert_eq!(leaf[0].user, "mid_user"); // immediate parent overrides grandparent
        assert_eq!(leaf[0].port, 2200); // mid-line `;` did not strip ansible_port
        assert_eq!(leaf[0].proxy_jump, vec!["bastion.internal"]);
    }

    #[test]
    fn ansible_multi_group_child_overrides_parent_and_mixed_quotes() {
        let ini = r#"
[child]
web-01 note='hello "world" # not a comment' ansible_port=2201 # real comment

[parent]
web-01

[parent:children]
child

[parent:vars]
ansible_user=parent_user

[child:vars]
ansible_user=child_user
"#;
        let hosts =
            AnsibleInventory::parse_str_with_ssh_config(ini, None, &SshConfig::default()).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].user, "child_user");
        assert_eq!(hosts[0].port, 2201);
    }
}
