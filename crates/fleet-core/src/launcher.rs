//! Fuzzy Host & Action Launcher (`Ctrl+Shift+K`) with pure-Rust glob (`web-0[1-9]`) and `@tag` support.

use crate::{FleetManager, SessionId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LauncherAction {
    FocusSession(SessionId),
    TargetSessions(Vec<SessionId>),
    ToggleInlineDiff,
    ToggleNormalize,
    ToggleTheme,
    ReconnectTargets,
    ForceReconnectFocused,
    CloseFocusedPane,
    ConnectNewHost(String),
    ShowHelp,
}

#[derive(Debug, Clone)]
pub struct LauncherItem {
    pub label: String,
    pub detail: String,
    pub score: i32,
    pub action: LauncherAction,
}

/// Word-boundary aware fuzzy scorer (higher is better; `None` if no match).
/// Matches exact, prefix, substring, or word-boundary acronyms/prefixes (so `node` won't
/// spuriously match scattered letters across `"Force Reconnect Focused Host"`).
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Some(10);
    }
    let c = candidate.to_ascii_lowercase();
    if c == q {
        return Some(1000);
    }
    if c.starts_with(&q) {
        return Some(500 - (c.len() as i32));
    }
    if let Some(pos) = c.find(&q) {
        let at_boundary = pos == 0
            || matches!(
                c.as_bytes()[pos - 1],
                b' ' | b'-' | b'_' | b'.' | b'/' | b':' | b'@'
            );
        let base = if at_boundary { 400 } else { 300 };
        return Some(base - (c.len() as i32));
    }

    // Word-boundary subsequence: every new jump must land on a word start (or continue a run)
    let q_chars: Vec<char> = q.chars().collect();
    let c_chars: Vec<char> = c.chars().collect();
    let mut qi = 0usize;
    let mut score = 150i32;
    let mut prev_matched = false;
    for (ci, &ch) in c_chars.iter().enumerate() {
        if qi >= q_chars.len() {
            break;
        }
        let is_boundary =
            ci == 0 || matches!(c_chars[ci - 1], ' ' | '-' | '_' | '.' | '/' | ':' | '@');
        if ch == q_chars[qi] && (prev_matched || is_boundary) {
            qi += 1;
            score += if is_boundary { 20 } else { 15 };
            prev_matched = true;
        } else {
            prev_matched = false;
        }
    }
    (qi == q_chars.len()).then_some(score - (c.len() as i32))
}

/// Pure-Rust O(p·t) glob matcher supporting `*`, `?`, and character classes (`[0-9]`, `[abc]`, `[!0-9]`).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    enum Tok {
        Star,
        Any,
        Char(char),
        Class {
            negated: bool,
            ranges: Vec<(char, char)>,
        },
    }

    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut toks = Vec::with_capacity(p.len());
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '*' => {
                if !matches!(toks.last(), Some(Tok::Star)) {
                    toks.push(Tok::Star);
                }
                i += 1;
            }
            '?' => {
                toks.push(Tok::Any);
                i += 1;
            }
            '[' => {
                if let Some(rel_end) = p[i + 1..].iter().position(|&c| c == ']') {
                    let class = &p[i + 1..i + 1 + rel_end];
                    let (negated, body) = match class.first() {
                        Some('!' | '^') => (true, &class[1..]),
                        _ => (false, class),
                    };
                    let mut ranges = Vec::new();
                    let mut k = 0;
                    while k < body.len() {
                        if k + 2 < body.len() && body[k + 1] == '-' {
                            ranges.push((body[k], body[k + 2]));
                            k += 3;
                        } else {
                            ranges.push((body[k], body[k]));
                            k += 1;
                        }
                    }
                    toks.push(Tok::Class { negated, ranges });
                    i += 2 + rel_end;
                } else {
                    toks.push(Tok::Char('['));
                    i += 1;
                }
            }
            c => {
                toks.push(Tok::Char(c));
                i += 1;
            }
        }
    }

    let mut dp = vec![false; t.len() + 1];
    dp[0] = true;
    for tok in &toks {
        match tok {
            Tok::Star => {
                for j in 1..=t.len() {
                    dp[j] = dp[j] || dp[j - 1];
                }
            }
            _ => {
                for j in (1..=t.len()).rev() {
                    let ch = t[j - 1];
                    let m = match tok {
                        Tok::Any => true,
                        Tok::Char(c) => ch == *c,
                        Tok::Class { negated, ranges } => {
                            let hit = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                            if *negated { !hit } else { hit }
                        }
                        Tok::Star => unreachable!(),
                    };
                    dp[j] = dp[j - 1] && m;
                }
                dp[0] = false;
            }
        }
    }
    dp[t.len()]
}

/// Build ranked launcher results for the given query against the current `FleetManager`.
pub fn query_launcher(fleet: &FleetManager, raw_query: &str) -> Vec<LauncherItem> {
    let q = raw_query.trim();
    let mut items = Vec::new();

    // 1. `@tag` group targeting (e.g. `@prod`, `@web`) — exact tag match so `@prod` never hits `nonprod`
    if let Some(tag) = q.strip_prefix('@') {
        let tag_lower = tag.to_ascii_lowercase();
        let matched: Vec<SessionId> = fleet
            .sessions
            .iter()
            .filter(|s| {
                tag_lower.is_empty()
                    || s.host
                        .tags
                        .iter()
                        .any(|t| t.eq_ignore_ascii_case(&tag_lower))
            })
            .map(|s| s.id)
            .collect();
        if !matched.is_empty() {
            items.push(LauncherItem {
                label: format!("Target @{tag} ({} host(s))", matched.len()),
                detail: "Subset broadcast scope".to_string(),
                score: 2000,
                action: LauncherAction::TargetSessions(matched),
            });
        }
    }

    // 2. Glob pattern targeting (e.g. `web-0[1-9]`, `node-*`) — case-insensitive
    if q.contains('*') || q.contains('?') || q.contains('[') {
        let q_lower = q.to_ascii_lowercase();
        let matched: Vec<SessionId> = fleet
            .sessions
            .iter()
            .filter(|s| {
                glob_match(&q_lower, &s.host.alias.to_ascii_lowercase())
                    || glob_match(&q_lower, &s.host.hostname.to_ascii_lowercase())
            })
            .map(|s| s.id)
            .collect();
        if !matched.is_empty() {
            items.push(LauncherItem {
                label: format!("Target '{q}' ({} host(s))", matched.len()),
                detail: "Subset broadcast scope".to_string(),
                score: 1900,
                action: LauncherAction::TargetSessions(matched),
            });
        }
    }

    // 3. `connect <host>` (case-insensitive prefix, UTF-8 safe)
    if q.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("connect "))
        && let Some(host_alias) = Some(q[8..].trim()).filter(|h| !h.is_empty())
    {
        items.push(LauncherItem {
            label: format!("Connect '{host_alias}'"),
            detail: "Resolve via ~/.ssh/config".to_string(),
            score: 1800,
            action: LauncherAction::ConnectNewHost(host_alias.to_string()),
        });
    }

    // 4. Active hosts
    for s in &fleet.sessions {
        let hay = format!(
            "{} {} {}",
            s.host.alias,
            s.host.hostname,
            s.host.tags.join(" ")
        );
        if let Some(score) = fuzzy_score(q, &hay) {
            let is_local =
                s.host.hostname == "127.0.0.1" && s.host.tags.iter().any(|t| t == "local");
            let detail = if is_local {
                format!("local shell · {}", s.connection_state().label())
            } else {
                format!(
                    "{}@{}:{} · {}",
                    s.host.user,
                    s.host.hostname,
                    s.host.port,
                    s.connection_state().label()
                )
            };
            items.push(LauncherItem {
                label: s.host.alias.clone(),
                detail,
                score: score + 50,
                action: LauncherAction::FocusSession(s.id),
            });
        }
    }

    // 5. High-value actions (destructive/close actions sorted last)
    let actions = [
        (
            "Keyboard Shortcuts & Help",
            "F1 / Ctrl+Shift+?",
            0,
            LauncherAction::ShowHelp,
        ),
        (
            "Toggle Inline Diff Highlight",
            "Ctrl+Shift+D",
            0,
            LauncherAction::ToggleInlineDiff,
        ),
        (
            "Toggle Diff Normalization",
            "Ctrl+Shift+N",
            0,
            LauncherAction::ToggleNormalize,
        ),
        (
            "Toggle Tokyo Dark / Tokyo Day",
            "Ctrl+Shift+T",
            0,
            LauncherAction::ToggleTheme,
        ),
        (
            "Reconnect Disconnected Hosts",
            "Ctrl+Shift+R",
            0,
            LauncherAction::ReconnectTargets,
        ),
        (
            "Force Reconnect Focused Host",
            "Restart focused shell",
            -15,
            LauncherAction::ForceReconnectFocused,
        ),
        (
            "Close Focused Pane",
            "Ctrl+Shift+W",
            -20,
            LauncherAction::CloseFocusedPane,
        ),
    ];

    for (label, detail, bias, action) in actions {
        if let Some(score) = fuzzy_score(q, &format!("{label} {detail}")) {
            items.push(LauncherItem {
                label: label.to_string(),
                detail: detail.to_string(),
                score: score + if q.is_empty() { bias } else { 0 },
                action,
            });
        }
    }

    items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    if items.is_empty() && !q.is_empty() && !q.starts_with('@') && !q.contains(char::is_whitespace)
    {
        items.push(LauncherItem {
            label: format!("Connect '{q}'"),
            detail: "Open SSH session via ~/.ssh/config".to_string(),
            score: 100,
            action: LauncherAction::ConnectNewHost(q.to_string()),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_character_classes_and_wildcards() {
        assert!(glob_match("web-0[1-9]", "web-04"));
        assert!(!glob_match("web-0[1-9]", "web-10"));
        assert!(glob_match("web-0[!1-3]", "web-04"));
        assert!(glob_match("db-*.eu", "db-primary.eu"));
        assert!(fuzzy_score("node", "node-01").is_some());
        assert!(fuzzy_score("frfh", "Force Reconnect Focused Host").is_some());
        assert!(fuzzy_score("node", "Force Reconnect Focused Host").is_none());
        // Adversarial multi-star pattern must finish in linear/polynomial time without exponential blowup
        assert!(!glob_match(
            "*a*a*a*a*a*a*a*a*a*a*b",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
    }
}
