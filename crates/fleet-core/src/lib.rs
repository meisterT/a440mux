pub mod diff;
pub mod launcher;

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleet_inventory::HostEntry;
use fleet_transport::{PtySize, Transport, TransportError, TransportEvent, TransportHandle};
use fleet_vt::{CommandPhase, RenderSnapshot, Terminal};
use thiserror::Error;

pub use diff::{
    PaneDiff, PaneGroup, PaneLines, ViewportDiff, ViewportDiffer, compute_viewport_diff,
    diff_token_columns, group_identical_panes, normalize_host_noise, normalize_output,
    row_to_string, snapshot_lines,
};
pub use launcher::{LauncherAction, LauncherItem, fuzzy_score, glob_match, query_launcher};

#[derive(Debug, Error)]
pub enum FleetError {
    #[error("session {0:?} not found")]
    SessionNotFound(SessionId),
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("terminal error: {0}")]
    Vt(#[from] fleet_vt::VtError),
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub usize);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Idle,
    Streaming,
    WaitingForInput,
    Disconnected(Option<String>),
}

impl ConnectionState {
    pub fn label(&self) -> &'static str {
        match self {
            ConnectionState::Connecting => "Connecting",
            ConnectionState::Idle => "Idle",
            ConnectionState::Streaming => "Streaming",
            ConnectionState::WaitingForInput => "Waiting",
            ConnectionState::Disconnected(_) => "Disconnected",
        }
    }

    pub fn is_connected(&self) -> bool {
        !matches!(
            self,
            ConnectionState::Connecting | ConnectionState::Disconnected(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BroadcastScope {
    Single,
    Subset(BTreeSet<SessionId>),
    All,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ViewMode {
    Grid,
    FocusFilmstrip,
    Merge,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum TargetFilter {
    Failed,
    Outliers,
    Disconnected,
    Waiting,
}

#[derive(Debug, Clone)]
pub struct SearchMatch {
    pub session_id: SessionId,
    pub host_alias: String,
    pub match_count: usize,
    /// Indices of the lines with a match, counted from the top of the scrollback.
    pub matching_lines: Vec<usize>,
}

/// Shared mutable state updated by the background transport reader task.
pub struct SessionInner {
    pub terminal: Terminal,
    pub pty_size: PtySize,
    pub state: ConnectionState,
    pub last_output_at: Instant,
    pub last_exit_code: Option<i32>,
    pub last_osc_exit_seq: u64,
    pub waiting_for_password: bool,
    pub handle: Option<Arc<dyn TransportHandle>>,
    pub generation: u64,
    pub closed: bool,
}

pub struct FleetSession {
    pub id: SessionId,
    pub host: HostEntry,
    pub inner: Arc<Mutex<SessionInner>>,
}

impl FleetSession {
    pub fn transport_handle(&self) -> Option<Arc<dyn TransportHandle>> {
        self.inner.lock().unwrap().handle.clone()
    }

    pub fn connection_state(&self) -> ConnectionState {
        let guard = self.inner.lock().unwrap();
        match &guard.state {
            ConnectionState::Disconnected(r) => ConnectionState::Disconnected(r.clone()),
            ConnectionState::Connecting => ConnectionState::Connecting,
            other => {
                if guard.waiting_for_password {
                    ConnectionState::WaitingForInput
                } else if matches!(other, ConnectionState::Streaming)
                    || guard.last_output_at.elapsed() < Duration::from_millis(350)
                {
                    ConnectionState::Streaming
                } else {
                    ConnectionState::Idle
                }
            }
        }
    }

    pub fn last_exit_code(&self) -> Option<i32> {
        self.inner.lock().unwrap().last_exit_code
    }

    pub fn plain_text(&self, unwrap: bool) -> String {
        self.inner
            .lock()
            .unwrap()
            .terminal
            .plain_text(unwrap)
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> Option<RenderSnapshot> {
        self.inner.lock().unwrap().terminal.snapshot().ok()
    }

    pub fn last_output_at(&self) -> Instant {
        self.inner.lock().unwrap().last_output_at
    }

    pub fn scrollbar(&self) -> fleet_vt::ScrollbarState {
        self.inner.lock().unwrap().terminal.scrollbar()
    }

    pub fn is_scrolled_back(&self) -> bool {
        let sb = self.scrollbar();
        sb.total > sb.offset + sb.len
    }

    pub fn is_alternate_screen(&self) -> bool {
        self.inner.lock().unwrap().terminal.is_alternate_screen()
    }

    pub fn is_bracketed_paste(&self) -> bool {
        self.inner.lock().unwrap().terminal.is_bracketed_paste()
    }
}

fn is_transient_connect_error(err: &TransportError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("connection reset")
        || msg.contains("os error 104")
        || msg.contains("broken pipe")
        || msg.contains("unexpected eof")
        || msg.contains("early eof")
}

async fn connect_with_retries(
    transport: Arc<dyn Transport>,
    spec: &fleet_transport::ConnectionSpec,
    size: PtySize,
) -> Result<fleet_transport::TransportSession, TransportError> {
    let backoffs_ms = [350u64, 800u64];
    let mut attempt = 0usize;
    loop {
        match transport.connect(spec, size).await {
            Ok(session) => return Ok(session),
            Err(e) if attempt < backoffs_ms.len() && is_transient_connect_error(&e) => {
                let delay = backoffs_ms[attempt];
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

pub struct FleetManager {
    pub sessions: Vec<FleetSession>,
    pub focused: Option<SessionId>,
    pub zoomed: Option<SessionId>,
    pub scope: BroadcastScope,
    pub view_mode: ViewMode,
    pub normalize_diff: bool,
    wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    transport: Arc<dyn Transport>,
    initial_size: PtySize,
    max_scrollback: usize,
    next_session_id: usize,
    output_version: Arc<AtomicU64>,
    search_texts: HashMap<SessionId, SearchText>,
}

/// The lowercase text of a session, kept while a search is open.
#[derive(Default)]
struct SearchText {
    revision: u64,
    lower: String,
}

impl FleetManager {
    pub fn new(
        transport: Arc<dyn Transport>,
        hosts: Vec<HostEntry>,
        initial_size: PtySize,
        max_scrollback: usize,
    ) -> Result<Self, FleetError> {
        let mut sessions = Vec::with_capacity(hosts.len());
        for (idx, host) in hosts.into_iter().enumerate() {
            let term = Terminal::new(initial_size.cols, initial_size.rows, max_scrollback)?;
            let inner = Arc::new(Mutex::new(SessionInner {
                terminal: term,
                pty_size: initial_size,
                state: ConnectionState::Connecting,
                last_output_at: Instant::now()
                    .checked_sub(Duration::from_secs(10))
                    .unwrap_or_else(Instant::now),
                last_exit_code: None,
                last_osc_exit_seq: 0,
                waiting_for_password: false,
                handle: None,
                generation: 0,
                closed: false,
            }));
            sessions.push(FleetSession {
                id: SessionId(idx),
                host,
                inner,
            });
        }

        let focused = sessions.first().map(|s| s.id);
        let next_session_id = sessions.len();
        Ok(Self {
            sessions,
            focused,
            zoomed: None,
            scope: BroadcastScope::All,
            view_mode: ViewMode::Grid,
            normalize_diff: true,
            wake_cb: None,
            transport,
            initial_size,
            max_scrollback,
            next_session_id,
            output_version: Arc::new(AtomicU64::new(1)),
            search_texts: HashMap::new(),
        })
    }

    /// Monotonically increasing counter bumped whenever any session receives output, resizes,
    /// connects, disconnects, or is added/closed.
    pub fn output_version(&self) -> u64 {
        self.output_version.load(Ordering::Relaxed)
    }

    /// Register a lightweight callback invoked whenever any session receives output or changes state.
    pub fn set_wake_callback(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.wake_cb = Some(cb);
    }

    pub fn session(&self, id: SessionId) -> Option<&FleetSession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    /// Dynamically add a new host to the live fleet and start connecting in the background.
    pub fn add_and_connect_host(
        &mut self,
        rt: &tokio::runtime::Handle,
        host: HostEntry,
    ) -> Result<SessionId, FleetError> {
        let id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        let term = Terminal::new(
            self.initial_size.cols,
            self.initial_size.rows,
            self.max_scrollback,
        )?;
        let inner = Arc::new(Mutex::new(SessionInner {
            terminal: term,
            pty_size: self.initial_size,
            state: ConnectionState::Connecting,
            last_output_at: Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
            last_exit_code: None,
            last_osc_exit_seq: 0,
            waiting_for_password: false,
            handle: None,
            generation: 0,
            closed: false,
        }));
        let spec = host.to_connection_spec();
        self.sessions.push(FleetSession {
            id,
            host,
            inner: Arc::clone(&inner),
        });
        self.focused = Some(id);

        let transport = Arc::clone(&self.transport);
        let size = self.initial_size;
        let wake = self.wake_cb.clone();
        let output_version = Arc::clone(&self.output_version);
        output_version.fetch_add(1, Ordering::Relaxed);
        rt.spawn(async move {
            let res = connect_with_retries(transport, &spec, size).await;
            Self::attach_session_inner(inner, 0, res, size, wake, output_version);
        });
        Ok(id)
    }

    /// Close and remove a session from the fleet, updating focus, zoom, and subset scope.
    pub fn close_session(&mut self, id: SessionId) -> bool {
        let Some(pos) = self.sessions.iter().position(|s| s.id == id) else {
            return false;
        };
        let removed = self.sessions.remove(pos);
        let handle = {
            let mut guard = removed.inner.lock().unwrap();
            guard.closed = true;
            guard.generation = guard.generation.wrapping_add(1);
            guard.handle.take()
        };
        if let Some(handle) = handle {
            let _ = handle.close();
        }
        if self.zoomed == Some(id) {
            self.zoomed = None;
        }
        if let BroadcastScope::Subset(set) = &mut self.scope {
            set.remove(&id);
        }
        if self.focused == Some(id) {
            self.focused = self
                .sessions
                .get(pos)
                .or_else(|| self.sessions.last())
                .map(|s| s.id);
        }
        self.output_version.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Spawn non-blocking background connection tasks for all sessions (throttled to avoid SSH MaxStartups).
    pub fn spawn_connect_all(&self, rt: &tokio::runtime::Handle) {
        for session in &self.sessions {
            let spec = session.host.to_connection_spec();
            let transport = Arc::clone(&self.transport);
            let inner = Arc::clone(&session.inner);
            let (size, expected_gen) = {
                let guard = session.inner.lock().unwrap();
                (guard.pty_size, guard.generation)
            };
            let wake = self.wake_cb.clone();
            let output_version = Arc::clone(&self.output_version);
            rt.spawn(async move {
                let res = connect_with_retries(transport, &spec, size).await;
                Self::attach_session_inner(inner, expected_gen, res, size, wake, output_version);
            });
        }
    }

    /// Spawn a non-blocking reconnect task for a single session, closing any previous handle
    /// and preserving the current pane `PtySize`.
    pub fn spawn_reconnect_session(&self, rt: &tokio::runtime::Handle, id: SessionId) {
        let Some(session) = self.session(id) else {
            return;
        };
        let (old_handle, size, expected_gen) = {
            let mut guard = session.inner.lock().unwrap();
            guard.generation = guard.generation.wrapping_add(1);
            guard.state = ConnectionState::Connecting;
            guard.waiting_for_password = false;
            guard.last_exit_code = None;
            guard.terminal.prepare_for_reconnect();
            (guard.handle.take(), guard.pty_size, guard.generation)
        };
        if let Some(old) = old_handle {
            let _ = old.close();
        }
        let spec = session.host.to_connection_spec();
        let transport = Arc::clone(&self.transport);
        let inner = Arc::clone(&session.inner);
        let wake = self.wake_cb.clone();
        let output_version = Arc::clone(&self.output_version);
        output_version.fetch_add(1, Ordering::Relaxed);
        rt.spawn(async move {
            let res = connect_with_retries(transport, &spec, size).await;
            Self::attach_session_inner(inner, expected_gen, res, size, wake, output_version);
        });
    }

    /// Connect all sessions concurrently (throttled) and wait for handshakes to finish.
    pub async fn connect_all(&mut self) {
        let mut handles = Vec::with_capacity(self.sessions.len());
        for session in &self.sessions {
            let spec = session.host.to_connection_spec();
            let transport = Arc::clone(&self.transport);
            let inner = Arc::clone(&session.inner);
            let (size, expected_gen) = {
                let guard = session.inner.lock().unwrap();
                (guard.pty_size, guard.generation)
            };
            let wake = self.wake_cb.clone();
            let output_version = Arc::clone(&self.output_version);
            handles.push(tokio::spawn(async move {
                let res = connect_with_retries(transport, &spec, size).await;
                Self::attach_session_inner(inner, expected_gen, res, size, wake, output_version);
            }));
        }
        for jh in handles {
            let _ = jh.await;
        }
    }

    /// Connect or reconnect a single session.
    pub async fn reconnect_session(&mut self, id: SessionId) -> Result<(), FleetError> {
        let session = self.session(id).ok_or(FleetError::SessionNotFound(id))?;
        let spec = session.host.to_connection_spec();
        let inner = Arc::clone(&session.inner);
        let (old_handle, size, expected_gen) = {
            let mut guard = inner.lock().unwrap();
            guard.generation = guard.generation.wrapping_add(1);
            guard.state = ConnectionState::Connecting;
            guard.waiting_for_password = false;
            guard.last_exit_code = None;
            guard.terminal.prepare_for_reconnect();
            (guard.handle.take(), guard.pty_size, guard.generation)
        };
        if let Some(old) = old_handle {
            let _ = old.close();
        }
        self.output_version.fetch_add(1, Ordering::Relaxed);
        let res = self.transport.connect(&spec, size).await;
        Self::attach_session_inner(
            inner,
            expected_gen,
            res,
            size,
            self.wake_cb.clone(),
            Arc::clone(&self.output_version),
        );
        Ok(())
    }

    fn attach_session_inner(
        inner: Arc<Mutex<SessionInner>>,
        expected_gen: u64,
        res: Result<fleet_transport::TransportSession, TransportError>,
        connected_size: PtySize,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
        output_version: Arc<AtomicU64>,
    ) {
        match res {
            Ok(mut ts) => {
                let (stale, resize_needed) = {
                    let mut guard = inner.lock().unwrap();
                    if guard.closed || guard.generation != expected_gen {
                        (true, None)
                    } else {
                        guard.handle = Some(Arc::clone(&ts.handle));
                        guard.state = ConnectionState::Idle;
                        let resize = (guard.pty_size != connected_size)
                            .then_some((Arc::clone(&ts.handle), guard.pty_size));
                        (false, resize)
                    }
                };
                if stale {
                    let _ = ts.handle.close();
                    return;
                }
                output_version.fetch_add(1, Ordering::Relaxed);
                if let Some((h, latest_sz)) = resize_needed {
                    let _ = h.resize(latest_sz);
                }
                if let Some(w) = &wake {
                    w();
                }
                tokio::spawn(async move {
                    let mut saw_disconnect = false;
                    let mut saw_stale = false;
                    while let Some(evt) = ts.events.recv().await {
                        let mut disconnected = false;
                        let mut stale_gen = false;
                        let mut pty_replies: Vec<Vec<u8>> = Vec::new();
                        let mut reply_handle: Option<Arc<dyn TransportHandle>> = None;
                        {
                            let mut guard = inner.lock().unwrap();
                            if guard.closed || guard.generation != expected_gen {
                                stale_gen = true;
                            } else {
                                match evt {
                                    TransportEvent::Data(bytes) => {
                                        guard.terminal.write_bytes(&bytes);
                                        pty_replies = guard.terminal.take_pty_replies();
                                        if !pty_replies.is_empty() {
                                            reply_handle = guard.handle.clone();
                                        }
                                        guard.last_output_at = Instant::now();
                                        let si = guard.terminal.shell_integration().clone();
                                        if si.exit_code_seq != guard.last_osc_exit_seq {
                                            guard.last_osc_exit_seq = si.exit_code_seq;
                                            guard.last_exit_code = si.last_exit_code;
                                        }
                                        guard.waiting_for_password = si.waiting_for_password;
                                        guard.state = if si.waiting_for_password {
                                            ConnectionState::WaitingForInput
                                        } else if si.phase == CommandPhase::Executing {
                                            ConnectionState::Streaming
                                        } else {
                                            ConnectionState::Idle
                                        };
                                    }
                                    TransportEvent::ExitStatus(code) => {
                                        guard.last_exit_code = Some(code as i32);
                                    }
                                    TransportEvent::Disconnected(reason) => {
                                        let msg = match &reason {
                                            Some(r) if !r.trim().is_empty() => {
                                                format!(
                                                    "\r\n\x1b[31m[disconnected: {r} — press Ctrl+Shift+R to reconnect]\x1b[0m\r\n"
                                                )
                                            }
                                            _ => "\r\n\x1b[31m[disconnected — press Ctrl+Shift+R to reconnect]\x1b[0m\r\n"
                                                .to_string(),
                                        };
                                        guard.terminal.write_bytes(msg.as_bytes());
                                        let _ = guard.terminal.take_pty_replies();
                                        guard.waiting_for_password = false;
                                        guard.state = ConnectionState::Disconnected(reason);
                                        guard.handle = None;
                                        disconnected = true;
                                    }
                                }
                            }
                        }
                        if stale_gen {
                            saw_stale = true;
                            let _ = ts.handle.close();
                            break;
                        }
                        output_version.fetch_add(1, Ordering::Relaxed);
                        if let Some(h) = reply_handle {
                            for reply in pty_replies {
                                let _ = h.write(&reply);
                            }
                        }
                        if let Some(w) = &wake {
                            w();
                        }
                        if disconnected {
                            saw_disconnect = true;
                            break;
                        }
                    }
                    // If the transport dropped its event sender without sending Disconnected,
                    // transition cleanly to Disconnected instead of staying stuck in Idle/Streaming.
                    if !saw_disconnect && !saw_stale {
                        let transitioned = {
                            let mut guard = inner.lock().unwrap();
                            if !guard.closed && guard.generation == expected_gen {
                                guard.waiting_for_password = false;
                                guard.state = ConnectionState::Disconnected(None);
                                guard.handle = None;
                                true
                            } else {
                                false
                            }
                        };
                        if transitioned {
                            output_version.fetch_add(1, Ordering::Relaxed);
                            if let Some(w) = &wake {
                                w();
                            }
                        }
                    }
                });
            }
            Err(e) => {
                let stale = {
                    let mut guard = inner.lock().unwrap();
                    if guard.closed || guard.generation != expected_gen {
                        true
                    } else {
                        guard.handle = None;
                        guard.state = ConnectionState::Disconnected(Some(e.to_string()));
                        let msg = format!(
                            "\r\n\x1b[31m[connection error: {e} — press Ctrl+Shift+R to reconnect]\x1b[0m\r\n"
                        );
                        guard.terminal.write_bytes(msg.as_bytes());
                        false
                    }
                };
                if !stale {
                    output_version.fetch_add(1, Ordering::Relaxed);
                    if let Some(w) = &wake {
                        w();
                    }
                }
            }
        }
    }

    pub fn target_session_ids(&self) -> Vec<SessionId> {
        match &self.scope {
            BroadcastScope::Single => self.focused.into_iter().collect(),
            BroadcastScope::Subset(set) => self
                .sessions
                .iter()
                .filter(|s| set.contains(&s.id))
                .map(|s| s.id)
                .collect(),
            BroadcastScope::All => self.sessions.iter().map(|s| s.id).collect(),
        }
    }

    pub fn cycle_broadcast_scope(&mut self) {
        self.scope = match &self.scope {
            BroadcastScope::Single => {
                let mut set = BTreeSet::new();
                if let Some(f) = self.focused {
                    set.insert(f);
                }
                BroadcastScope::Subset(set)
            }
            BroadcastScope::Subset(_) => BroadcastScope::All,
            BroadcastScope::All => BroadcastScope::Single,
        };
    }

    pub fn toggle_subset_member(&mut self, id: SessionId) {
        match &mut self.scope {
            BroadcastScope::Subset(set) => {
                if !set.remove(&id) {
                    set.insert(id);
                } else if set.is_empty() {
                    self.scope = BroadcastScope::Single;
                }
            }
            _ => {
                let mut set = BTreeSet::new();
                if let Some(f) = self.focused {
                    set.insert(f);
                }
                set.insert(id);
                self.scope = BroadcastScope::Subset(set);
            }
        }
    }

    pub fn toggle_zoom(&mut self) {
        if self.zoomed.is_some() {
            self.zoomed = None;
        } else {
            self.zoomed = self.focused;
        }
    }

    /// Narrow broadcast scope to Failed / Outliers / Disconnected hosts.
    pub fn apply_target_filter(&mut self, filter: TargetFilter) -> usize {
        let matched: BTreeSet<SessionId> = match filter {
            TargetFilter::Failed => self
                .sessions
                .iter()
                .filter(|s| matches!(s.last_exit_code(), Some(c) if c != 0))
                .map(|s| s.id)
                .collect(),
            TargetFilter::Outliers => {
                let pane_lines: Vec<PaneLines<'_>> = self
                    .sessions
                    .iter()
                    .filter(|s| s.connection_state().is_connected() && !s.is_scrolled_back())
                    .filter_map(|s| {
                        let snap = s.snapshot()?;
                        Some(PaneLines {
                            session_id: s.id,
                            alias: &s.host.alias,
                            hostname: &s.host.hostname,
                            lines: snapshot_lines(&snap),
                        })
                    })
                    .collect();
                compute_viewport_diff(&pane_lines, self.focused, self.normalize_diff).outlier_ids
            }
            TargetFilter::Disconnected => self
                .sessions
                .iter()
                .filter(|s| matches!(s.connection_state(), ConnectionState::Disconnected(_)))
                .map(|s| s.id)
                .collect(),
            TargetFilter::Waiting => self
                .sessions
                .iter()
                .filter(|s| matches!(s.connection_state(), ConnectionState::WaitingForInput))
                .map(|s| s.id)
                .collect(),
        };

        let count = matched.len();
        if !matched.is_empty() {
            if let Some(&first) = matched.iter().next() {
                self.focused = Some(first);
            }
            self.zoomed = None;
            self.scope = BroadcastScope::Subset(matched);
        }
        count
    }

    pub fn send_raw_bytes_to(&self, id: SessionId, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(handle) = self.session(id).and_then(|s| s.transport_handle()) {
            let _ = handle.write(bytes);
        }
    }

    pub fn send_raw_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        for id in self.target_session_ids() {
            self.send_raw_bytes_to(id, bytes);
        }
    }

    pub fn resize_session(&self, id: SessionId, size: PtySize, cell_w: u32, cell_h: u32) {
        if let Some(session) = self.session(id) {
            let (handle, replies) = {
                let mut guard = session.inner.lock().unwrap();
                guard.pty_size = size;
                let _ = guard.terminal.resize(size.cols, size.rows, cell_w, cell_h);
                // Resizing emits an in-band size report (`CSI 48 ; rows ; cols ; h ; w t`) when the
                // app enabled DEC mode 2048. Apps like Neovim rely on it and ignore SIGWINCH, so it
                // must reach the PTY now rather than waiting for the next output batch.
                let replies = guard.terminal.take_pty_replies();
                (guard.handle.clone(), replies)
            };
            if let Some(handle) = handle {
                let _ = handle.resize(size);
                for reply in replies {
                    let _ = handle.write(&reply);
                }
            }
            self.output_version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Find lines that contain `query`, ignoring case. The text of all sessions stays in memory
    /// until [`end_search`](Self::end_search), so that further searches are quick.
    pub fn search_scrollback(&mut self, query: &str) -> Vec<SearchMatch> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        self.refresh_search_texts();
        let mut results = Vec::new();
        for session in &self.sessions {
            let Some(text) = self.search_texts.get(&session.id) else {
                continue;
            };
            let mut matching_lines = Vec::new();
            let mut match_count = 0usize;
            for (line_idx, line) in text.lower.lines().enumerate() {
                let c = line.matches(&q).count();
                if c > 0 {
                    match_count += c;
                    matching_lines.push(line_idx);
                }
            }
            if match_count > 0 {
                results.push(SearchMatch {
                    session_id: session.id,
                    host_alias: session.host.alias.clone(),
                    match_count,
                    matching_lines,
                });
            }
        }
        results
    }

    /// Free the memory that searching used.
    pub fn end_search(&mut self) {
        self.search_texts = HashMap::new();
    }

    /// Read the sessions with new output again. That is slow for a long scrollback, so do it on
    /// several threads.
    fn refresh_search_texts(&mut self) {
        let sessions = &self.sessions;
        self.search_texts
            .retain(|id, _| sessions.iter().any(|s| s.id == *id));
        let texts = &self.search_texts;
        let outdated: Vec<&FleetSession> = sessions
            .iter()
            .filter(|s| {
                let revision = s.inner.lock().unwrap().terminal.text_revision();
                texts.get(&s.id).is_none_or(|t| t.revision != revision)
            })
            .collect();
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let per_thread = outdated.len().div_ceil(threads).max(1);
        let read = |s: &&FleetSession| {
            let inner = s.inner.lock().unwrap();
            let revision = inner.terminal.text_revision();
            let mut lower = inner.terminal.plain_text(false).unwrap_or_default();
            drop(inner);
            lower.make_ascii_lowercase();
            (s.id, SearchText { revision, lower })
        };
        let fresh: Vec<(SessionId, SearchText)> = std::thread::scope(|scope| {
            let workers: Vec<_> = outdated
                .chunks(per_thread)
                .map(|chunk| scope.spawn(move || chunk.iter().map(read).collect::<Vec<_>>()))
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().expect("search thread panicked"))
                .collect()
        });
        self.search_texts.extend(fresh);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use fleet_transport::{ConnectionSpec, TransportSession};
    use tokio::sync::mpsc;

    type SentLog = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    struct RecordingTransport {
        sent: SentLog,
    }

    struct RecordingHandle {
        alias: String,
        sent: SentLog,
        evt_tx: mpsc::UnboundedSender<TransportEvent>,
    }

    impl TransportHandle for RecordingHandle {
        fn write(&self, data: &[u8]) -> Result<(), TransportError> {
            self.sent
                .lock()
                .unwrap()
                .push((self.alias.clone(), data.to_vec()));
            let _ = self.evt_tx.send(TransportEvent::Data(data.to_vec()));
            Ok(())
        }
        fn resize(&self, _size: PtySize) -> Result<(), TransportError> {
            Ok(())
        }
        fn close(&self) -> Result<(), TransportError> {
            Ok(())
        }
    }

    #[async_trait]
    impl Transport for RecordingTransport {
        async fn connect(
            &self,
            spec: &ConnectionSpec,
            _initial_size: PtySize,
        ) -> Result<TransportSession, TransportError> {
            let (tx, rx) = mpsc::unbounded_channel();
            let handle = Arc::new(RecordingHandle {
                alias: spec.alias.clone(),
                sent: Arc::clone(&self.sent),
                evt_tx: tx,
            });
            Ok(TransportSession { handle, events: rx })
        }
    }

    fn make_hosts() -> Vec<HostEntry> {
        ["web-01", "web-02", "web-03"]
            .into_iter()
            .map(|a| HostEntry {
                alias: a.to_string(),
                hostname: format!("{a}.local"),
                port: 22,
                user: "deploy".to_string(),
                tags: vec!["prod".to_string()],
                identity_files: vec![],
                identities_only: false,
                forward_agent: Default::default(),
                proxy_jump: vec![],
                proxy_command: None,
                user_known_hosts_file: None,
                keepalive_interval_secs: 30,
            })
            .collect()
    }

    #[tokio::test]
    async fn routes_single_subset_and_all() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(RecordingTransport {
            sent: Arc::clone(&sent),
        });
        let mut mgr = FleetManager::new(transport, make_hosts(), PtySize::default(), 500).unwrap();
        assert_eq!(mgr.scope, BroadcastScope::All);
        mgr.connect_all().await;

        mgr.scope = BroadcastScope::Single;
        mgr.send_raw_bytes(b"ls\r");
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(sent.lock().unwrap()[0].0, "web-01");

        sent.lock().unwrap().clear();
        mgr.scope = BroadcastScope::Subset(BTreeSet::from([SessionId(0), SessionId(2)]));
        mgr.send_raw_bytes(b"uptime\r");
        let log = sent.lock().unwrap().clone();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].0, "web-01");
        assert_eq!(log[1].0, "web-03");

        sent.lock().unwrap().clear();
        mgr.scope = BroadcastScope::All;
        mgr.send_raw_bytes(b"date\r");
        assert_eq!(sent.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn resize_sends_in_band_size_report_immediately() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(RecordingTransport {
            sent: Arc::clone(&sent),
        });
        let mut mgr = FleetManager::new(transport, make_hosts(), PtySize::default(), 500).unwrap();
        mgr.connect_all().await;

        // The recording handle loops writes back as output, so this enables DEC mode 2048 the
        // way Neovim does at startup.
        mgr.send_raw_bytes_to(SessionId(0), b"\x1b[?2048h");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        // Sessions start with `last_output_at` 10s in the past, so this waits for the echo.
        while mgr
            .session(SessionId(0))
            .unwrap()
            .last_output_at()
            .elapsed()
            > Duration::from_secs(1)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "mode 2048 never applied"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        sent.lock().unwrap().clear();
        let size = PtySize {
            cols: 120,
            rows: 40,
            pixel_width: 960,
            pixel_height: 640,
        };
        mgr.resize_session(SessionId(0), size, 8, 16);
        let log = sent.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![("web-01".to_string(), b"\x1b[48;40;120;640;960t".to_vec())]
        );
    }

    #[tokio::test]
    async fn targeting_safety_exact_tags_empty_subset_and_utf8_launcher() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(RecordingTransport {
            sent: Arc::clone(&sent),
        });
        let hosts = vec![
            HostEntry {
                alias: "prod-01".into(),
                hostname: "10.0.1.1".into(),
                port: 22,
                user: "deploy".into(),
                tags: vec!["prod".into()],
                identity_files: vec![],
                identities_only: false,
                forward_agent: Default::default(),
                proxy_jump: vec![],
                proxy_command: None,
                user_known_hosts_file: None,
                keepalive_interval_secs: 30,
            },
            HostEntry {
                alias: "nonprod-01".into(),
                hostname: "10.0.2.1".into(),
                port: 22,
                user: "deploy".into(),
                tags: vec!["nonprod".into()],
                identity_files: vec![],
                identities_only: false,
                forward_agent: Default::default(),
                proxy_jump: vec![],
                proxy_command: None,
                user_known_hosts_file: None,
                keepalive_interval_secs: 30,
            },
            HostEntry {
                alias: "preprod-01".into(),
                hostname: "10.0.3.1".into(),
                port: 22,
                user: "deploy".into(),
                tags: vec!["preprod".into()],
                identity_files: vec![],
                identities_only: false,
                forward_agent: Default::default(),
                proxy_jump: vec![],
                proxy_command: None,
                user_known_hosts_file: None,
                keepalive_interval_secs: 30,
            },
        ];
        let mut mgr = FleetManager::new(transport, hosts, PtySize::default(), 500).unwrap();
        mgr.connect_all().await;

        // @prod must match ONLY prod-01 (never nonprod or preprod)
        let items = query_launcher(&mgr, "@prod");
        let target_ids = items.iter().find_map(|item| match &item.action {
            LauncherAction::TargetSessions(ids) => Some(ids.clone()),
            _ => None,
        });
        assert_eq!(target_ids, Some(vec![SessionId(0)]));

        // Non-ASCII launcher queries must never panic
        let _ = query_launcher(&mgr, "日本語");
        let _ = query_launcher(&mgr, "web-ünïx");
        let conn = query_launcher(&mgr, "CONNECT extra-host");
        assert!(conn.iter().any(|i| matches!(
            &i.action,
            LauncherAction::ConnectNewHost(h) if h == "extra-host"
        )));

        // Closing the only host in a Subset must leave Subset empty (not fall back to Single on a neighbor)
        mgr.scope = BroadcastScope::Subset(BTreeSet::from([SessionId(0)]));
        assert!(mgr.close_session(SessionId(0)));
        assert_eq!(mgr.scope, BroadcastScope::Subset(BTreeSet::new()));
        assert!(mgr.target_session_ids().is_empty());
        sent.lock().unwrap().clear();
        mgr.send_raw_bytes(b"rm -rf /tmp/test\r");
        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reconnect_starts_with_clean_terminal_modes() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(RecordingTransport { sent });
        let mut mgr = FleetManager::new(transport, make_hosts(), PtySize::default(), 500).unwrap();
        mgr.connect_all().await;
        let (awaited, spawned) = (SessionId(0), SessionId(1));
        for id in [awaited, spawned] {
            let session = mgr.session(id).unwrap();
            session
                .inner
                .lock()
                .unwrap()
                .terminal
                .write_bytes(b"\x1b[?1049h\x1b[?2004h\x1b[>1u");
            assert!(session.is_alternate_screen() && session.is_bracketed_paste());
        }

        mgr.reconnect_session(awaited).await.unwrap();
        mgr.spawn_reconnect_session(&tokio::runtime::Handle::current(), spawned);

        for id in [awaited, spawned] {
            let session = mgr.session(id).unwrap();
            assert!(!session.is_alternate_screen() && !session.is_bracketed_paste());
        }
    }
}
