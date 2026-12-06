//! Ansible INI inventory parser supporting groups, `[group:vars]`, `[group:children]`,
//! host variables (`ansible_host`, `ansible_user`, `ansible_port`, `ansible_ssh_private_key_file`),
//! and numeric range patterns like `web-[01:04].example.com`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::{HostEntry, InventoryError, default_port, default_user};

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
                    let mut parts = line.split_whitespace();
                    let Some(host_pattern) = parts.next() else {
                        continue;
                    };
                    let mut vars = BTreeMap::new();
                    for token in parts {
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

        // Resolve parent groups for each group via `:children`
        let mut group_ancestors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (parent, children) in &group_children {
            for child in children {
                collect_ancestors(child, parent, &group_children, &mut group_ancestors);
            }
        }

        let all_vars = group_vars.get("all").cloned().unwrap_or_default();

        // Merge hosts by alias (preserving first-seen order).
        // Keep group vars and host-level vars separate so host vars always win across multi-group hosts.
        type MergedHost = (
            BTreeSet<String>,
            BTreeMap<String, String>,
            BTreeMap<String, String>,
        );
        let mut merged_order: Vec<String> = Vec::new();
        let mut merged_hosts: BTreeMap<String, MergedHost> = BTreeMap::new();

        for grp in &group_order {
            let Some(raws) = group_hosts.get(grp) else {
                continue;
            };
            // Ancestors first, then direct group so child group vars override parent group vars.
            let mut ordered_groups: Vec<String> = group_ancestors
                .get(grp)
                .map(|anc| anc.iter().cloned().collect())
                .unwrap_or_default();
            ordered_groups.push(grp.clone());

            for raw in raws {
                if !merged_hosts.contains_key(&raw.alias) {
                    merged_order.push(raw.alias.clone());
                }
                let entry = merged_hosts
                    .entry(raw.alias.clone())
                    .or_insert_with(|| (BTreeSet::new(), all_vars.clone(), BTreeMap::new()));

                for g in &ordered_groups {
                    if let Some(gvars) = group_vars.get(g) {
                        for (k, v) in gvars {
                            entry.1.insert(k.clone(), v.clone());
                        }
                    }
                    if g != "ungrouped" {
                        entry.0.insert(g.clone());
                    }
                }
                for (k, v) in &raw.vars {
                    entry.2.insert(k.clone(), v.clone());
                }
            }
        }

        let mut out = Vec::new();
        for alias in merged_order {
            let Some((groups, mut vars, host_vars)) = merged_hosts.remove(&alias) else {
                continue;
            };
            vars.extend(host_vars);
            if let Some(filter) = group_filter
                && !groups.contains(filter)
            {
                continue;
            }

            let (alias_host, alias_port) = split_host_port(&alias);
            let hostname = vars
                .get("ansible_host")
                .cloned()
                .unwrap_or_else(|| alias_host.to_string());
            let port = vars
                .get("ansible_port")
                .and_then(|p| p.parse::<u16>().ok())
                .or(alias_port)
                .unwrap_or_else(default_port);
            let user = vars
                .get("ansible_user")
                .cloned()
                .unwrap_or_else(default_user);
            let identity_files = vars
                .get("ansible_ssh_private_key_file")
                .map(|p| vec![expand_tilde(p)])
                .unwrap_or_default();

            let tags: Vec<String> = groups.into_iter().collect();

            out.push(HostEntry {
                alias,
                hostname,
                port,
                user,
                tags,
                identity_files,
                proxy_jump: Vec::new(),
                keepalive_interval_secs: 30,
            });
        }

        Ok(out)
    }

    pub fn list_hosts(&self) -> Result<Vec<HostEntry>, InventoryError> {
        let content = std::fs::read_to_string(&self.path)?;
        Self::parse_str(&content, self.group_filter.as_deref())
    }
}

#[derive(Clone)]
struct RawHost {
    alias: String,
    vars: BTreeMap<String, String>,
}

fn collect_ancestors(
    child: &str,
    parent: &str,
    all_children: &BTreeMap<String, Vec<String>>,
    ancestors: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let inserted = ancestors
        .entry(child.to_string())
        .or_default()
        .insert(parent.to_string());
    if !inserted {
        return;
    }
    if let Some(grandchildren) = all_children.get(child) {
        for gc in grandchildren {
            collect_ancestors(gc, parent, all_children, ancestors);
        }
    }
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' | '\'' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote(s: &str) -> String {
    s.trim_matches('"').trim_matches('\'').to_string()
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
}
