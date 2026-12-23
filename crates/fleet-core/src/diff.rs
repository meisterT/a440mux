//! Viewport output normalization and word-level inline diffing across fleet panes.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock};

use fleet_vt::{CellWidth, RenderSnapshot, RenderedRow};
use regex::Regex;

use crate::{FleetManager, SessionId};

static RE_ISO_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b")
        .unwrap()
});
static RE_IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").unwrap());
static RE_PID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:pid[=:\s]+)(\d+)\b").unwrap());
static RE_SHELL_PROMPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[^\s@]+@[^\s:]+:[^\s$#%>]*[$#%>]\s*").unwrap());

/// Extract a rendered terminal row's visible text, skipping wide-char spacer cells.
pub fn row_to_string(row: &RenderedRow) -> String {
    let mut s = String::with_capacity(row.cells.len());
    for cell in &row.cells {
        if cell.width == CellWidth::SpacerTail || cell.width == CellWidth::SpacerHead {
            continue;
        }
        if cell.text.is_empty() {
            s.push(' ');
        } else {
            s.push_str(&cell.text);
        }
    }
    s
}

fn is_host_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Finds host names in lines, looking for all of them at once.
struct HostNameIndex<'a> {
    /// The names by the token they start with, like `web-01` for `web-01.example.org`.
    by_first_token: HashMap<&'a str, Vec<&'a str>>,
    /// Bit `n` is set if there is a first token of length `n` (or more, for the last bit).
    token_lengths: u64,
}

impl<'a> HostNameIndex<'a> {
    fn new(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut index = Self {
            by_first_token: HashMap::new(),
            token_lengths: 0,
        };
        for name in names {
            // Host names and addresses start with a token character, except for things like `::1`.
            let end = name.bytes().take_while(|&b| is_host_token_char(b)).count();
            if !name.is_empty() {
                let same_start = index.by_first_token.entry(&name[..end]).or_default();
                if !same_start.contains(&name) {
                    same_start.push(name);
                    index.token_lengths |= Self::length_bit(end);
                }
            }
        }
        index
    }

    fn length_bit(len: usize) -> u64 {
        1 << len.min(63)
    }

    /// Call `found` for each name in `line` that is not just a part of a longer token. The same
    /// name may come up more than once.
    fn find_in(&self, line: &str, mut found: impl FnMut(&'a str)) {
        let bytes = line.as_bytes();
        let ends_token = |end: usize| end == bytes.len() || !is_host_token_char(bytes[end]);
        let mut pos = 0;
        while pos < bytes.len() {
            let len = bytes[pos..]
                .iter()
                .take_while(|&&b| is_host_token_char(b))
                .count();
            if self.token_lengths & Self::length_bit(len) != 0 && line.is_char_boundary(pos) {
                let names = self.by_first_token.get(&line[pos..pos + len]);
                for name in names.into_iter().flatten() {
                    if line[pos..].starts_with(name) && ends_token(pos + name.len()) {
                        found(name);
                    }
                }
            }
            // A name without a leading token, which is listed under "", can also follow one.
            pos += len.max(1);
        }
    }
}

fn replace_token_bounded(text: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let nlen = needle.len();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search = 0;
    while let Some(rel) = text[search..].find(needle) {
        let idx = search + rel;
        let end = idx + nlen;
        let left_ok = idx == 0 || !is_host_token_char(bytes[idx - 1]);
        let right_ok = end == bytes.len() || !is_host_token_char(bytes[end]);
        if left_ok && right_ok {
            out.push_str(&text[last..idx]);
            out.push_str(replacement);
            last = end;
            search = end;
        } else {
            search = idx + 1;
            while search < bytes.len() && !text.is_char_boundary(search) {
                search += 1;
            }
        }
    }
    out.push_str(&text[last..]);
    out
}

fn strip_host_token(mut s: String, host: &str) -> String {
    if !host.is_empty() {
        s = replace_token_bounded(&s, host, "<HOST>");
    }
    if let Some(short) = host.split('.').next()
        && short.len() >= 3
        && short != host
        && !short.chars().all(|c| c.is_ascii_digit())
    {
        s = replace_token_bounded(&s, short, "<HOST>");
    }
    s
}

/// Normalize per-host noise (shell prompts, IPs, alias & hostname, ISO timestamps, PIDs) before diffing.
pub fn normalize_host_noise(text: &str, alias: &str, hostname: &str) -> String {
    let s = RE_SHELL_PROMPT.replace_all(text, "<PROMPT> ").into_owned();
    let s = RE_ISO_TS.replace_all(&s, "<TS>").into_owned();
    let s = RE_IPV4.replace_all(&s, "<IP>").into_owned();
    let s = strip_host_token(s, alias);
    let s = if hostname != alias {
        strip_host_token(s, hostname)
    } else {
        s
    };
    let s = RE_PID.replace_all(&s, "pid=<PID>");
    s.trim().to_string()
}

/// Convenience wrapper when alias and hostname are identical.
pub fn normalize_output(text: &str, hostname: &str) -> String {
    normalize_host_noise(text, hostname, hostname)
}

/// Tokenize a line into `(start_char_col, end_char_col, token_str)` spans (non-whitespace words).
fn tokenize_with_cols(line: &str) -> Vec<(usize, usize, String)> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    let mut cur = String::new();
    for (col, ch) in line.chars().enumerate() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                tokens.push((s, col, std::mem::take(&mut cur)));
            }
        } else {
            if start.is_none() {
                start = Some(col);
            }
            cur.push(ch);
        }
    }
    if let Some(s) = start {
        let end = s + cur.chars().count();
        tokens.push((s, end, cur));
    }
    tokens
}

/// Compute column ranges `[start_col, end_col)` in `candidate` whose tokens differ from `baseline`
/// using word-level LCS (so inserting a longer hostname doesn't shift-highlight the rest of the line).
pub fn diff_token_columns(baseline: &str, candidate: &str) -> Vec<(usize, usize)> {
    let a = tokenize_with_cols(baseline);
    let b = tokenize_with_cols(candidate);
    let m = a.len();
    let n = b.len();
    if n == 0 {
        return Vec::new();
    }
    if m == 0 {
        return b.into_iter().map(|(s, e, _)| (s, e)).collect();
    }

    let mut dp = vec![vec![0u16; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if a[i].2 == b[j].2 {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut matched_b = vec![false; n];
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if a[i].2 == b[j].2 {
            matched_b[j] = true;
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }

    b.into_iter()
        .enumerate()
        .filter_map(|(idx, (s, e, _))| (!matched_b[idx]).then_some((s, e)))
        .collect()
}

/// Input lines for one pane participating in viewport-level majority diffing.
pub struct PaneLines<'a> {
    pub session_id: SessionId,
    pub alias: &'a str,
    pub hostname: &'a str,
    pub lines: Arc<Vec<String>>,
}

/// The visible lines of a snapshot.
pub fn snapshot_lines(snapshot: &RenderSnapshot) -> Arc<Vec<String>> {
    Arc::new(snapshot.rows_data.iter().map(row_to_string).collect())
}

/// Per-pane diff breakdown (number of differing rows + per-row differing column spans).
pub struct PaneDiff {
    pub diff_row_count: usize,
    pub row_spans: Vec<Option<Vec<(usize, usize)>>>,
}

/// Unified viewport diff result shared by inline UI highlighting and Outlier targeting.
#[derive(Default)]
pub struct ViewportDiff {
    pub per_pane: Vec<PaneDiff>,
    pub outlier_ids: BTreeSet<SessionId>,
    pub any_diff_rows: bool,
    pub any_tie_fallback: bool,
}

/// An equivalence class of sessions whose normalized viewport output is identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneGroup {
    /// Representative session rendered in the merged pane (focused member if present, else first).
    pub representative: SessionId,
    /// All sessions in this group, in original fleet order.
    pub members: Vec<SessionId>,
}

/// Pre-normalize each pane's visible lines once. If a pane's alias/hostname appears literally on
/// the same row in another pane with a different alias/hostname (e.g. `grep node-01 /etc/hosts`),
/// treat it as shared content rather than host-specific noise.
fn normalize_pane_lines<'a>(
    panes: &'a [PaneLines<'a>],
    normalize: bool,
) -> Vec<Vec<(&'a str, String)>> {
    if !normalize {
        let unchanged = |l: &'a String| (l.trim_end(), l.trim_end().to_string());
        return panes
            .iter()
            .map(|p| p.lines.iter().map(unchanged).collect())
            .collect();
    }
    let max_r = panes.iter().map(|p| p.lines.len()).max().unwrap_or(0);
    let mut norm_panes: Vec<Vec<(&'a str, String)>> = panes
        .iter()
        .map(|p| Vec::with_capacity(p.lines.len()))
        .collect();
    let index = HostNameIndex::new(panes.iter().flat_map(|p| [p.alias, p.hostname]));
    // Which panes mention a name in the current row.
    let mut mentions: HashMap<&str, Vec<usize>> = HashMap::new();

    for r_idx in 0..max_r {
        mentions.values_mut().for_each(Vec::clear);
        for (p_idx, p) in panes.iter().enumerate() {
            if let Some(raw) = p.lines.get(r_idx) {
                index.find_in(raw, |name| {
                    let by = mentions.entry(name).or_default();
                    if by.last() != Some(&p_idx) {
                        by.push(p_idx);
                    }
                });
            }
        }
        let mentioned_by_other = |name: &str, is_other: &dyn Fn(&PaneLines<'_>) -> bool| {
            let by = mentions.get(name).map_or(&[][..], Vec::as_slice);
            by.iter().any(|&o| is_other(&panes[o]))
        };
        for (p_idx, p) in panes.iter().enumerate() {
            let Some(raw) = p.lines.get(r_idx) else {
                continue;
            };
            let trimmed = raw.trim_end();
            let alias_shared = mentioned_by_other(p.alias, &|other| other.alias != p.alias);
            let host_shared = mentioned_by_other(p.hostname, &|other| other.hostname != p.hostname);
            let eff_alias = if alias_shared { "" } else { p.alias };
            let eff_host = if host_shared { "" } else { p.hostname };
            let norm = normalize_host_noise(trimmed, eff_alias, eff_host);
            norm_panes[p_idx].push((trimmed, norm));
        }
    }
    norm_panes
}

/// Group sessions with identical normalized viewport output into equivalence classes for Merge view.
/// Groups are ordered largest-first (ties broken by earliest fleet order).
pub fn group_identical_panes(
    panes: &[PaneLines<'_>],
    focused: Option<SessionId>,
    normalize: bool,
) -> Vec<PaneGroup> {
    if panes.is_empty() {
        return Vec::new();
    }
    let norm_panes = normalize_pane_lines(panes, normalize);
    let mut sig_to_group: HashMap<Vec<&str>, usize> = HashMap::new();
    let mut groups: Vec<(usize, Vec<SessionId>)> = Vec::new();

    for (p_idx, p) in panes.iter().enumerate() {
        let mut sig: Vec<&str> = norm_panes[p_idx].iter().map(|(_, n)| n.as_str()).collect();
        while sig.last().is_some_and(|l| l.is_empty()) {
            sig.pop();
        }
        if let Some(&g_idx) = sig_to_group.get(&sig) {
            groups[g_idx].1.push(p.session_id);
        } else {
            let g_idx = groups.len();
            sig_to_group.insert(sig, g_idx);
            groups.push((p_idx, vec![p.session_id]));
        }
    }

    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    groups
        .into_iter()
        .map(|(_, members)| {
            let representative = focused
                .filter(|f| members.contains(f))
                .unwrap_or(members[0]);
            PaneGroup {
                representative,
                members,
            }
        })
        .collect()
}

/// What a [`ViewportDiffer`] result was made from.
#[derive(PartialEq, Eq)]
struct DiffInputs {
    /// Each session with its [`fleet_vt::Terminal::view_revision`].
    sessions: Vec<(SessionId, u64)>,
    focused: Option<SessionId>,
    normalize: bool,
}

/// Runs [`compute_viewport_diff`] on live sessions, but only for what changed since last time.
#[derive(Default)]
pub struct ViewportDiffer {
    lines: HashMap<SessionId, (u64, Arc<Vec<String>>)>,
    last: Option<(DiffInputs, Arc<ViewportDiff>)>,
}

impl ViewportDiffer {
    /// Compare the sessions `ids`. For those that are in `snapshots` the snapshot is used, to match
    /// what is on screen. `per_pane` of the result is in the order of `ids`.
    pub fn update(
        &mut self,
        fleet: &FleetManager,
        ids: &[SessionId],
        snapshots: &HashMap<SessionId, &RenderSnapshot>,
    ) -> Arc<ViewportDiff> {
        self.lines.retain(|id, _| ids.contains(id));
        for &id in ids {
            let cached = self.lines.get(&id).map(|(revision, _)| *revision);
            let fresh = match snapshots.get(&id) {
                Some(snap) if cached == Some(snap.view_revision) => continue,
                Some(snap) => Some((snap.view_revision, snapshot_lines(snap))),
                None => fleet.session(id).and_then(|s| {
                    let mut inner = s.inner.lock().unwrap();
                    if cached == Some(inner.terminal.view_revision()) {
                        return None;
                    }
                    let snap = inner.terminal.snapshot().ok()?;
                    drop(inner);
                    Some((snap.view_revision, snapshot_lines(&snap)))
                }),
            };
            if let Some(fresh) = fresh {
                self.lines.insert(id, fresh);
            }
        }

        let revision_of = |id: &SessionId| self.lines.get(id).map_or(0, |(revision, _)| *revision);
        let inputs = DiffInputs {
            sessions: ids.iter().map(|id| (*id, revision_of(id))).collect(),
            focused: fleet.focused,
            normalize: fleet.normalize_diff,
        };
        if let Some((last_inputs, result)) = &self.last
            && *last_inputs == inputs
        {
            return Arc::clone(result);
        }
        let panes: Vec<PaneLines<'_>> = ids
            .iter()
            .map(|&id| {
                let host = fleet.session(id).map(|s| &s.host);
                PaneLines {
                    session_id: id,
                    alias: host.map_or("", |h| h.alias.as_str()),
                    hostname: host.map_or("", |h| h.hostname.as_str()),
                    lines: self
                        .lines
                        .get(&id)
                        .map(|(_, l)| Arc::clone(l))
                        .unwrap_or_default(),
                }
            })
            .collect();
        let result = compute_viewport_diff(&panes, fleet.focused, fleet.normalize_diff);
        let result = Arc::new(result);
        self.last = Some((inputs, Arc::clone(&result)));
        result
    }
}

/// Compare visible terminal rows across panes using per-row majority baseline (with focused-pane
/// tie fallback) and word-level LCS token diffs.
pub fn compute_viewport_diff(
    panes: &[PaneLines<'_>],
    focused: Option<SessionId>,
    normalize: bool,
) -> ViewportDiff {
    if panes.len() <= 1 {
        return ViewportDiff {
            per_pane: panes
                .iter()
                .map(|_| PaneDiff {
                    diff_row_count: 0,
                    row_spans: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
    }

    let max_r = panes.iter().map(|p| p.lines.len()).max().unwrap_or(0);
    let mut any_tie_fallback = false;
    // Each row baseline: Option<(base_norm, base_raw, has_majority)>
    let mut baselines: Vec<Option<(String, String, bool)>> = Vec::with_capacity(max_r);
    let norm_panes = normalize_pane_lines(panes, normalize);

    for r_idx in 0..max_r {
        let mut counts: HashMap<&str, (usize, &str)> = HashMap::new();
        let mut focused_pair: Option<(&str, &str)> = None;

        for (p_idx, p) in panes.iter().enumerate() {
            let (raw, norm) = norm_panes[p_idx]
                .get(r_idx)
                .map(|(r, n)| (*r, n.as_str()))
                .unwrap_or(("", ""));
            if focused == Some(p.session_id) {
                focused_pair = Some((norm, raw));
            }
            counts
                .entry(norm)
                .and_modify(|(c, _)| *c += 1)
                .or_insert((1, raw));
        }

        if counts.len() <= 1 {
            baselines.push(None);
        } else {
            let mut ranked: Vec<(&str, usize, &str)> = counts
                .into_iter()
                .map(|(norm_s, (c, raw_s))| (norm_s, c, raw_s))
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            let top = ranked[0];
            // Pick strict majority (>50% of panes); otherwise fall back to focused REF / deterministic top
            let entry = if top.1 * 2 > panes.len() {
                (top.0.to_string(), top.2.to_string(), true)
            } else {
                any_tie_fallback = true;
                let (n, r) = focused_pair
                    .map(|(n, r)| (n.to_string(), r.to_string()))
                    .unwrap_or_else(|| (top.0.to_string(), top.2.to_string()));
                (n, r, false)
            };
            baselines.push(Some(entry));
        }
    }

    let mut per_pane = Vec::with_capacity(panes.len());
    let mut outlier_ids = BTreeSet::new();
    let mut any_diff_rows = false;

    for (p_idx, p) in panes.iter().enumerate() {
        let mut diff_row_count = 0usize;
        let mut has_majority_outlier = false;
        let mut row_spans = Vec::with_capacity(p.lines.len());
        for (r_idx, (raw_trimmed, norm)) in norm_panes[p_idx].iter().enumerate() {
            if let Some(Some((base_norm, base_raw, has_majority))) = baselines.get(r_idx) {
                if norm != base_norm {
                    diff_row_count += 1;
                    any_diff_rows = true;
                    if *has_majority {
                        has_majority_outlier = true;
                    }
                    row_spans.push(Some(diff_token_columns(base_raw, raw_trimmed)));
                } else {
                    row_spans.push(None);
                }
            } else {
                row_spans.push(None);
            }
        }
        if has_majority_outlier {
            outlier_ids.insert(p.session_id);
        }
        per_pane.push(PaneDiff {
            diff_row_count,
            row_spans,
        });
    }

    ViewportDiff {
        per_pane,
        outlier_ids,
        any_diff_rows,
        any_tie_fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The index must find exactly what searching for each name on its own finds.
    #[test]
    fn host_name_index_agrees_with_plain_search() {
        let plain = |line: &str, name: &str| {
            let is_token = |c: Option<char>| {
                c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            };
            line.match_indices(name).any(|(i, _)| {
                !is_token(line[..i].chars().next_back())
                    && !is_token(line[i + name.len()..].chars().next())
            })
        };
        let names = [
            "web-1",
            "web-10",
            "web-1.example.org",
            "web",
            "10.0.0.1",
            "10.0.0.11",
            "::1",
            "[::1]",
            "bücher",
            "ü",
            "",
        ];
        let index = HostNameIndex::new(names);
        let lines = [
            "web-1 web-10 web-1.example.org",
            "xweb-1 web-1x web-1.example.orgx web-1.example",
            "at 10.0.0.1:22, 10.0.0.11 and 110.0.0.1",
            "listen [::1]:80 ::1 a::1 ::12",
            "bücher.de ü übücher web-ü",
            "",
            "web",
        ];
        for line in lines {
            let mut found = BTreeSet::new();
            index.find_in(line, |n| {
                found.insert(n);
            });
            let expected: BTreeSet<&str> = names
                .into_iter()
                .filter(|n| !n.is_empty() && plain(line, n))
                .collect();
            assert_eq!(found, expected, "{line:?}");
        }
    }

    #[test]
    fn normalizes_shell_prompts_and_short_hostnames() {
        let a = normalize_output("alice@laptop:~$ date", "localhost");
        let b = normalize_output("root@web-01:~# date", "web-01.example.org");
        assert_eq!(a, b);
        assert_eq!(a, "<PROMPT> date");

        let h1 = normalize_output("Linux judge-01 7.0.0", "judge-01.example.org");
        let h2 = normalize_output("Linux judge-09 7.0.0", "judge-09.example.org");
        assert_eq!(h1, h2);
        assert_eq!(h1, "Linux <HOST> 7.0.0");
    }

    #[test]
    fn token_diff_and_viewport_outliers() {
        let base = "Linux web-01 7.3.4 #1 SMP Debian x86_64";
        let cand = "Linux web-02 6.12.118 #1 SMP Debian x86_64";
        let spans = diff_token_columns(base, cand);
        let words: Vec<String> = spans
            .into_iter()
            .map(|(s, e)| cand.chars().skip(s).take(e - s).collect())
            .collect();
        assert_eq!(words, vec!["web-02", "6.12.118"]);

        let panes = vec![
            PaneLines {
                session_id: SessionId(0),
                alias: "web-01",
                hostname: "10.0.0.1",
                lines: Arc::new(vec!["web-01 status=OK 2026-11-27T12:00:01Z".into()]),
            },
            PaneLines {
                session_id: SessionId(1),
                alias: "web-02",
                hostname: "10.0.0.2",
                lines: Arc::new(vec!["web-02 status=OK 2026-11-27T12:00:02Z".into()]),
            },
            PaneLines {
                session_id: SessionId(2),
                alias: "web-03",
                hostname: "10.0.0.3",
                lines: Arc::new(vec!["web-03 status=FAIL 2026-11-27T12:00:03Z".into()]),
            },
        ];
        let diff = compute_viewport_diff(&panes, Some(SessionId(0)), true);
        assert!(diff.any_diff_rows);
        assert_eq!(diff.outlier_ids, BTreeSet::from([SessionId(2)]));

        // Shared alias mentioned across all panes (e.g. `grep web-01 /etc/hosts`) must not flag web-01
        let shared = vec![
            PaneLines {
                session_id: SessionId(0),
                alias: "web-01",
                hostname: "10.0.0.1",
                lines: Arc::new(vec!["user@web-01:~$ grep web-01 /etc/hosts".into()]),
            },
            PaneLines {
                session_id: SessionId(1),
                alias: "web-02",
                hostname: "10.0.0.2",
                lines: Arc::new(vec!["user@web-02:~$ grep web-01 /etc/hosts".into()]),
            },
            PaneLines {
                session_id: SessionId(2),
                alias: "web-03",
                hostname: "10.0.0.3",
                lines: Arc::new(vec!["user@web-03:~$ grep web-01 /etc/hosts".into()]),
            },
        ];
        let shared_diff = compute_viewport_diff(&shared, Some(SessionId(0)), true);
        assert!(!shared_diff.any_diff_rows);
        assert!(shared_diff.outlier_ids.is_empty());

        // Tied row with excluded/None focused pane must fall back to ranked[0], not ""
        let tied = vec![
            PaneLines {
                session_id: SessionId(0),
                alias: "web-01",
                hostname: "10.0.0.1",
                lines: Arc::new(vec!["alpha".into()]),
            },
            PaneLines {
                session_id: SessionId(1),
                alias: "web-02",
                hostname: "10.0.0.2",
                lines: Arc::new(vec!["beta".into()]),
            },
        ];
        let tied_diff = compute_viewport_diff(&tied, None, true);
        assert!(tied_diff.any_tie_fallback);
        let diff_counts: Vec<usize> = tied_diff
            .per_pane
            .iter()
            .map(|p| p.diff_row_count)
            .collect();
        // Exactly one pane matches the fallback baseline (0 diffs), the other has 1 diff
        assert_eq!(diff_counts.iter().filter(|&&c| c == 0).count(), 1);
        assert_eq!(diff_counts.iter().filter(|&&c| c == 1).count(), 1);

        // Word-boundary hostname stripping: `app` must not corrupt `application`,
        // and `web-1` must not be flagged as shared when another pane prints `web-10`.
        assert_eq!(
            normalize_output("application running on app", "app"),
            "application running on <HOST>"
        );
        let fleet10 = vec![
            PaneLines {
                session_id: SessionId(0),
                alias: "web-1",
                hostname: "10.0.0.1",
                lines: Arc::new(vec!["host=web-1 ok".into()]),
            },
            PaneLines {
                session_id: SessionId(1),
                alias: "web-10",
                hostname: "10.0.0.10",
                lines: Arc::new(vec!["host=web-10 ok".into()]),
            },
            PaneLines {
                session_id: SessionId(2),
                alias: "web-11",
                hostname: "10.0.0.11",
                lines: Arc::new(vec!["host=web-11 ok".into()]),
            },
        ];
        let fleet10_diff = compute_viewport_diff(&fleet10, Some(SessionId(0)), true);
        assert!(!fleet10_diff.any_diff_rows);
    }

    #[test]
    fn groups_identical_panes_largest_first_and_respects_focused_rep() {
        let make = |idx: usize, dimms: usize| {
            let mut lines = vec![format!("ops@worker-{idx}:~$ dmidecode")];
            for _ in 0..dimms {
                lines.push("    Speed: 2666 MT/s".into());
            }
            lines.push(format!("ops@worker-{idx}:~$ "));
            PaneLines {
                session_id: SessionId(idx - 1),
                alias: Box::leak(format!("worker-{idx}").into_boxed_str()),
                hostname: "10.0.0.1",
                lines: Arc::new(lines),
            }
        };
        let panes = vec![
            make(1, 3),
            make(2, 2),
            make(3, 4),
            make(4, 4),
            make(5, 3),
            make(6, 2),
            make(7, 4),
        ];
        // Focused on judgehost4 (SessionId(3)) -> should be representative of the 4-DIMM group.
        let groups = group_identical_panes(&panes, Some(SessionId(3)), true);
        assert_eq!(groups.len(), 3);
        assert_eq!(
            groups[0],
            PaneGroup {
                representative: SessionId(3),
                members: vec![SessionId(2), SessionId(3), SessionId(6)],
            }
        );
        assert_eq!(
            groups[1],
            PaneGroup {
                representative: SessionId(0),
                members: vec![SessionId(0), SessionId(4)],
            }
        );
        assert_eq!(
            groups[2],
            PaneGroup {
                representative: SessionId(1),
                members: vec![SessionId(1), SessionId(5)],
            }
        );

        // Without normalization, prompts differ so all 7 stay separate.
        let raw_groups = group_identical_panes(&panes, None, false);
        assert_eq!(raw_groups.len(), 7);
    }
}
