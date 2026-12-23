pub mod atlas;
mod box_draw;
pub mod config;
mod draw_ui;
mod keymap;
pub mod layout;
mod login_dialog;
pub mod renderer;
mod text_input;
pub mod theme;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fleet_core::{
    BroadcastScope, ConnectionState, FleetManager, LauncherAction, SessionId, TargetFilter,
    ViewMode, ViewportDiffer, query_launcher, row_to_string,
};
use fleet_inventory::SshConfigInventory;
use fleet_transport::{CredentialChallenge, HostKeyChallenge, HostKeyDecision};
use fleet_vt::CellWidth;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::{CursorIcon, Window, WindowId};

use crate::atlas::GlyphAtlas;
use crate::config::AppConfig;
use crate::keymap::encode_key_for_session;
use crate::layout::{FILMSTRIP_ROW_H, FrameLayout, PaneLayout, Rect};
use crate::login_dialog::{LoginAction, LoginDialog};
use crate::renderer::{DrawList, GpuRenderer};
use crate::text_input::TextInput;
use crate::theme::{Theme, ThemeKind};

/// Runtime CLI overrides that apply for the current session without modifying `config.toml`.
#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    pub theme: Option<String>,
    pub max_cols: Option<usize>,
    pub max_rows: Option<usize>,
    pub is_local_mode: bool,
}

/// Questions from connections that the user has to answer in a dialog.
#[derive(Default)]
pub struct Prompts {
    pub host_keys: Option<mpsc::UnboundedReceiver<HostKeyChallenge>>,
    pub credentials: Option<mpsc::UnboundedReceiver<CredentialChallenge>>,
}

/// Pass everything from `rx` on, waking up the UI each time.
fn forward_to_ui<T: Send + 'static>(
    rt: &Runtime,
    mut rx: mpsc::UnboundedReceiver<T>,
    proxy: EventLoopProxy<UserEvent>,
) -> mpsc::UnboundedReceiver<T> {
    let (tx, out_rx) = mpsc::unbounded_channel();
    rt.spawn(async move {
        while let Some(item) = rx.recv().await {
            if tx.send(item).is_err() {
                break;
            }
            let _ = proxy.send_event(UserEvent::Wake);
        }
    });
    out_rx
}

#[derive(Debug, Copy, Clone)]
enum UserEvent {
    Wake,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum InputFocus {
    Terminal,
    SearchBar,
    Launcher,
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct HudButton {
    pub(crate) rect: Rect,
    pub(crate) action: HudAction,
}

#[derive(Debug, Copy, Clone)]
pub(crate) enum HudAction {
    SetView(ViewMode),
    Filter(TargetFilter),
    ToggleInlineDiff,
    CycleScope,
    Unzoom,
    PrevPage,
    NextPage,
    SearchPrev,
    SearchNext,
    SearchClose,
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct SelectionState {
    pub(crate) session_id: SessionId,
    pub(crate) anchor: (u16, u16),
    pub(crate) head: (u16, u16),
    pub(crate) dragging: bool,
    pub(crate) active: bool,
}

impl SelectionState {
    fn normalized_bounds(&self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.head.1, self.head.0) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub(crate) fn contains(&self, col: u16, row: u16) -> bool {
        if !self.active {
            return false;
        }
        let ((sc, sr), (ec, er)) = self.normalized_bounds();
        if row < sr || row > er {
            return false;
        }
        if sr == er {
            col >= sc && col <= ec
        } else if row == sr {
            col >= sc
        } else if row == er {
            col <= ec
        } else {
            true
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':' | '@')
}

pub struct FleetApp {
    rt: Runtime,
    pub(crate) fleet: FleetManager,
    app_cfg: AppConfig,
    pub(crate) max_cols: usize,
    pub(crate) max_rows: usize,
    pub(crate) explicit_cols: bool,
    pub(crate) explicit_rows: bool,
    pub(crate) eff_cols: usize,
    pub(crate) eff_rows: usize,
    is_local_mode: bool,
    pub(crate) grid_page: usize,
    pub(crate) inline_diff: bool,
    pub(crate) theme: Theme,
    clipboard: Option<arboard::Clipboard>,
    window: Option<Arc<Window>>,
    pub(crate) renderer: Option<GpuRenderer>,
    scale_factor: f32,
    scroll_pixel_accum: f32,
    pub(crate) atlas: GlyphAtlas,
    pub(crate) draw_list: DrawList,
    pub(crate) last_layout: Option<FrameLayout>,
    pub(crate) last_pane_dims: HashMap<SessionId, (u16, u16)>,
    modifiers: ModifiersState,
    pub(crate) cursor_pos: (f32, f32),
    pub(crate) selection: Option<SelectionState>,
    pub(crate) input_focus: InputFocus,
    pub(crate) search_input: TextInput,
    pub(crate) search_hits: Vec<(SessionId, usize)>,
    pub(crate) search_host_count: usize,
    pub(crate) search_idx: usize,
    pub(crate) search_jumped: bool,
    pub(crate) launcher_input: TextInput,
    pub(crate) launcher_selected: usize,
    pub(crate) launcher_scroll: usize,
    pub(crate) status_toast: Option<(Instant, String)>,
    last_click: Option<(Instant, SessionId)>,
    content_click: Option<(Instant, SessionId, (u16, u16), u8)>,
    host_key_rx: Option<mpsc::UnboundedReceiver<HostKeyChallenge>>,
    pub(crate) pending_challenges: VecDeque<HostKeyChallenge>,
    pub(crate) challenge_shown_at: Option<Instant>,
    pub(crate) host_key_buttons: Vec<(Rect, Option<HostKeyDecision>)>,
    credential_rx: Option<mpsc::UnboundedReceiver<CredentialChallenge>>,
    pub(crate) login_dialog: Option<LoginDialog>,
    pub(crate) login_buttons: Vec<(Rect, LoginAction)>,
    pub(crate) hud_buttons: Vec<HudButton>,
    pub(crate) launcher_modal_rect: Option<Rect>,
    pub(crate) launcher_row_hits: Vec<(Rect, LauncherAction)>,
    pub(crate) differ: ViewportDiffer,
    pub(crate) visible_outlier_ids: BTreeSet<SessionId>,
    pub(crate) pane_diff_counts: HashMap<SessionId, usize>,
    pub(crate) merged_groups: HashMap<SessionId, Vec<SessionId>>,
    pub(crate) merged_group_order: Vec<SessionId>,
    pub(crate) merge_dirty: bool,
    pub(crate) merge_last_rebuilt: Instant,
    pub(crate) last_merge_sig: (u64, Option<SessionId>, bool),
    pub(crate) sync_page_after_merge: bool,
    pub(crate) filmstrip_scroll: usize,
    pub(crate) last_filmstrip_focused: Option<SessionId>,
    last_cursor_icon: CursorIcon,
    last_hover_sig: u64,
    pub(crate) show_help: bool,
    last_window_title: String,
    needs_redraw: bool,
    streaming_wake_armed: bool,
    challenge_grace_armed: bool,
    quit_confirm_at: Option<Instant>,
    should_quit: bool,
}

impl FleetApp {
    pub fn run(
        rt: Runtime,
        fleet: FleetManager,
        persisted_cfg: AppConfig,
        overrides: CliOverrides,
        prompts: Prompts,
    ) -> anyhow::Result<()> {
        let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
        let proxy = event_loop.create_proxy();

        let mut app = Self::new(rt, fleet, persisted_cfg, overrides);
        app.host_key_rx = prompts
            .host_keys
            .map(|rx| forward_to_ui(&app.rt, rx, proxy.clone()));
        app.credential_rx = prompts
            .credentials
            .map(|rx| forward_to_ui(&app.rt, rx, proxy.clone()));
        app.fleet.set_wake_callback(Arc::new(move || {
            let _ = proxy.send_event(UserEvent::Wake);
        }));

        app.fleet.spawn_connect_all(app.rt.handle());
        event_loop.run_app(&mut app)?;
        Ok(())
    }

    fn new(
        rt: Runtime,
        fleet: FleetManager,
        persisted_cfg: AppConfig,
        overrides: CliOverrides,
    ) -> Self {
        let theme_name = overrides.theme.as_deref().unwrap_or(&persisted_cfg.theme);
        let theme_kind = ThemeKind::from_str_opt(theme_name).unwrap_or(ThemeKind::TokyoDay);
        let theme = Theme::from_kind(theme_kind);
        apply_theme_to_fleet(&fleet, &theme);

        let max_cols = overrides.max_cols.unwrap_or(persisted_cfg.max_cols).max(1);
        let max_rows = overrides.max_rows.unwrap_or(persisted_cfg.max_rows).max(1);
        let inline_diff = persisted_cfg.inline_diff;
        let font_size = persisted_cfg.font_size.clamp(8.0, 28.0);

        let font_family = persisted_cfg.font_family.clone();
        Self {
            rt,
            fleet,
            app_cfg: persisted_cfg,
            max_cols,
            max_rows,
            explicit_cols: overrides.max_cols.is_some(),
            explicit_rows: overrides.max_rows.is_some(),
            eff_cols: max_cols,
            eff_rows: max_rows,
            is_local_mode: overrides.is_local_mode,
            grid_page: 0,
            inline_diff,
            theme,
            clipboard: arboard::Clipboard::new().ok(),
            window: None,
            renderer: None,
            scale_factor: 1.0,
            scroll_pixel_accum: 0.0,
            atlas: GlyphAtlas::new(font_size, 1.0, font_family),
            draw_list: DrawList::new(),
            last_layout: None,
            last_pane_dims: HashMap::new(),
            modifiers: ModifiersState::empty(),
            cursor_pos: (0.0, 0.0),
            selection: None,
            input_focus: InputFocus::Terminal,
            search_input: TextInput::default(),
            search_hits: Vec::new(),
            search_host_count: 0,
            search_idx: 0,
            search_jumped: false,
            launcher_input: TextInput::default(),
            launcher_selected: 0,
            launcher_scroll: 0,
            status_toast: None,
            last_click: None,
            content_click: None,
            host_key_rx: None,
            pending_challenges: VecDeque::new(),
            challenge_shown_at: None,
            host_key_buttons: Vec::new(),
            credential_rx: None,
            login_dialog: None,
            login_buttons: Vec::new(),
            hud_buttons: Vec::new(),
            launcher_modal_rect: None,
            launcher_row_hits: Vec::new(),
            differ: ViewportDiffer::default(),
            visible_outlier_ids: BTreeSet::new(),
            pane_diff_counts: HashMap::new(),
            merged_groups: HashMap::new(),
            merged_group_order: Vec::new(),
            merge_dirty: true,
            merge_last_rebuilt: Instant::now(),
            last_merge_sig: (0, None, false),
            sync_page_after_merge: false,
            filmstrip_scroll: 0,
            last_filmstrip_focused: None,
            last_cursor_icon: CursorIcon::Default,
            last_hover_sig: 0,
            show_help: false,
            last_window_title: String::new(),
            needs_redraw: true,
            streaming_wake_armed: false,
            challenge_grace_armed: false,
            quit_confirm_at: None,
            should_quit: false,
        }
    }

    pub(crate) fn is_modal_open(&self) -> bool {
        !self.pending_challenges.is_empty()
            || self.login_dialog.is_some()
            || self.show_help
            || self.input_focus == InputFocus::Launcher
    }

    pub(crate) fn host_key_grace_active(&self) -> bool {
        self.challenge_shown_at
            .map(|t| t.elapsed() < Duration::from_millis(350))
            .unwrap_or(false)
    }

    fn request_redraw(&mut self) {
        self.needs_redraw = true;
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((Instant::now(), msg.into()));
    }

    fn toggle_theme(&mut self) {
        self.theme = Theme::from_kind(self.theme.kind.toggle());
        apply_theme_to_fleet(&self.fleet, &self.theme);
        self.app_cfg.theme = match self.theme.kind {
            ThemeKind::TokyoDark => "tokyo-dark".to_string(),
            ThemeKind::TokyoDay => "tokyo-day".to_string(),
        };
        let _ = self.app_cfg.save_to(&AppConfig::default_path());
        self.show_toast(format!("Theme: {}", self.theme.kind.name()));
    }

    fn toggle_inline_diff(&mut self) {
        self.inline_diff = !self.inline_diff;
        self.app_cfg.inline_diff = self.inline_diff;
        let _ = self.app_cfg.save_to(&AppConfig::default_path());
        self.show_toast(format!(
            "Inline Diff Highlight: {}",
            if self.inline_diff { "ON" } else { "OFF" }
        ));
    }

    fn toggle_normalize_diff(&mut self) {
        self.fleet.normalize_diff = !self.fleet.normalize_diff;
        self.merge_dirty = true;
        self.app_cfg.normalize_diff = self.fleet.normalize_diff;
        let _ = self.app_cfg.save_to(&AppConfig::default_path());
        self.show_toast(format!(
            "Diff Normalization: {}",
            if self.fleet.normalize_diff {
                "ON"
            } else {
                "OFF"
            }
        ));
    }

    fn set_font_size(&mut self, next: f32) {
        let clamped = next.clamp(8.0, 28.0);
        if (clamped - self.atlas.font_size).abs() < 0.01 {
            return;
        }
        self.atlas = GlyphAtlas::new(clamped, self.scale_factor, self.app_cfg.font_family.clone());
        self.last_pane_dims.clear();
        self.app_cfg.font_size = clamped;
        let _ = self.app_cfg.save_to(&AppConfig::default_path());
    }

    fn rebuild_search_hits(&mut self, reset_cursor: bool) {
        let matches = self.fleet.search_scrollback(&self.search_input.text);
        self.search_host_count = matches.len();
        self.search_hits = matches
            .into_iter()
            .flat_map(|m| {
                let sid = m.session_id;
                m.matching_lines
                    .into_iter()
                    .map(move |line_idx| (sid, line_idx))
            })
            .collect();
        if reset_cursor || self.search_idx >= self.search_hits.len() {
            self.search_idx = 0;
            self.search_jumped = false;
        }
    }

    pub(crate) fn update_window_title(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let focused_alias = self
            .fleet
            .focused
            .and_then(|id| self.fleet.session(id))
            .map(|s| s.host.alias.as_str())
            .unwrap_or("-");
        let total = self.fleet.sessions.len();
        let title = if total == 0 {
            "a440mux — No Sessions".to_string()
        } else {
            match &self.fleet.scope {
                BroadcastScope::Single => format!("a440mux — SINGLE — {focused_alias}"),
                BroadcastScope::Subset(set) => {
                    format!("a440mux — SUBSET ({}/{total}) — {focused_alias}", set.len())
                }
                BroadcastScope::All => format!("a440mux — ALL ({total}) — {focused_alias}"),
            }
        };
        if title != self.last_window_title {
            window.set_title(&title);
            self.last_window_title = title;
        }
    }

    fn poll_background(&mut self) {
        if let Some(rx) = &mut self.host_key_rx {
            let was_empty = self.pending_challenges.is_empty();
            while let Ok(ch) = rx.try_recv() {
                self.pending_challenges.push_back(ch);
            }
            if was_empty && !self.pending_challenges.is_empty() {
                self.challenge_shown_at = Some(Instant::now());
            }
        }
        if self.pending_challenges.is_empty() {
            self.challenge_shown_at = None;
        }
        if self.login_dialog.as_ref().is_some_and(|d| d.is_stale()) {
            self.login_dialog = None;
        }
        if self.login_dialog.is_none()
            && let Some(rx) = &mut self.credential_rx
            && let Ok(challenge) = rx.try_recv()
        {
            self.login_dialog = Some(LoginDialog::new(challenge));
        }
        if self.input_focus != InputFocus::SearchBar {
            self.fleet.end_search();
        }
        if let Some((ts, _)) = &self.status_toast
            && ts.elapsed() >= Duration::from_secs(3)
        {
            self.status_toast = None;
        }
    }

    fn per_page(&self) -> usize {
        if self.fleet.view_mode == ViewMode::Merge {
            (self.eff_cols.clamp(1, 2) * self.eff_rows.clamp(1, 2)).max(1)
        } else {
            (self.eff_cols.max(1) * self.eff_rows.max(1)).max(1)
        }
    }

    pub(crate) fn sync_page_to_focused(&mut self) {
        let Some(fid) = self.fleet.focused else {
            return;
        };
        if self.fleet.view_mode == ViewMode::Merge && !self.merged_group_order.is_empty() {
            if let Some(pos) = self.merged_group_order.iter().position(|&rep| {
                rep == fid
                    || self
                        .merged_groups
                        .get(&rep)
                        .is_some_and(|m| m.contains(&fid))
            }) {
                self.grid_page = pos / self.per_page();
            }
            return;
        }
        if let Some(pos) = self.fleet.sessions.iter().position(|s| s.id == fid) {
            self.grid_page = pos / self.per_page();
        }
    }

    fn sync_focused_to_page(&mut self) {
        if !matches!(self.fleet.view_mode, ViewMode::Grid | ViewMode::Merge)
            || self.fleet.sessions.is_empty()
        {
            return;
        }
        let per_page = self.per_page();
        if self.fleet.view_mode == ViewMode::Merge && !self.merged_group_order.is_empty() {
            let total_pages = self.merged_group_order.len().div_ceil(per_page).max(1);
            self.grid_page = self.grid_page.min(total_pages - 1);
            let start = self.grid_page * per_page;
            let end = (start + per_page).min(self.merged_group_order.len());
            let visible = &self.merged_group_order[start..end];
            if let Some(fid) = self.fleet.focused
                && visible.iter().any(|&rep| {
                    rep == fid
                        || self
                            .merged_groups
                            .get(&rep)
                            .is_some_and(|m| m.contains(&fid))
                })
            {
                return;
            }
            if let Some(&first) = visible.first() {
                self.fleet.focused = Some(first);
            }
            return;
        }
        let total_pages = self.fleet.sessions.len().div_ceil(per_page).max(1);
        self.grid_page = self.grid_page.min(total_pages - 1);
        let start = self.grid_page * per_page;
        let end = (start + per_page).min(self.fleet.sessions.len());
        let visible = &self.fleet.sessions[start..end];
        if let Some(fid) = self.fleet.focused
            && visible.iter().any(|s| s.id == fid)
        {
            return;
        }
        if let Some(first) = visible.first() {
            self.fleet.focused = Some(first.id);
        }
    }

    fn set_view_mode(&mut self, mode: ViewMode) {
        self.fleet.view_mode = mode;
        self.fleet.zoomed = None;
        match mode {
            ViewMode::Grid => self.sync_page_to_focused(),
            ViewMode::FocusFilmstrip => {}
            ViewMode::Merge => {
                self.grid_page = 0;
                self.merge_dirty = true;
            }
        }
    }

    fn toggle_subset_group(&mut self, members: &[SessionId]) {
        match &mut self.fleet.scope {
            BroadcastScope::Subset(set) => {
                let all_present = members.iter().all(|id| set.contains(id));
                if all_present {
                    for id in members {
                        set.remove(id);
                    }
                    if set.is_empty() {
                        self.fleet.scope = BroadcastScope::Single;
                    }
                } else {
                    for &id in members {
                        set.insert(id);
                    }
                }
            }
            _ => {
                let set: BTreeSet<SessionId> = members.iter().copied().collect();
                if self.fleet.focused.is_none_or(|f| !members.contains(&f))
                    && let Some(&first) = members.first()
                {
                    self.fleet.focused = Some(first);
                }
                self.fleet.scope = BroadcastScope::Subset(set);
            }
        }
    }

    fn focus_session_and_sync(&mut self, id: SessionId) {
        self.fleet.focused = Some(id);
        if self.fleet.zoomed.is_some() {
            self.fleet.zoomed = Some(id);
        }
        self.sync_page_to_focused();
        if self.fleet.view_mode == ViewMode::Merge {
            self.sync_page_after_merge = true;
        }
    }

    fn reconnect_disconnected_targets(&mut self) {
        let disconnected: Vec<SessionId> = self
            .fleet
            .target_session_ids()
            .into_iter()
            .filter(|id| {
                self.fleet
                    .session(*id)
                    .map(|s| matches!(s.connection_state(), ConnectionState::Disconnected(_)))
                    .unwrap_or(false)
            })
            .collect();
        if disconnected.is_empty() {
            self.show_toast("All targeted hosts are already connected");
        } else {
            let count = disconnected.len();
            for id in disconnected {
                self.last_pane_dims.remove(&id);
                self.fleet.spawn_reconnect_session(self.rt.handle(), id);
            }
            self.show_toast(format!("Reconnecting {count} disconnected host(s)..."));
        }
    }

    fn apply_filter_with_toast(&mut self, filter: TargetFilter) {
        if filter == TargetFilter::Outliers && !self.visible_outlier_ids.is_empty() {
            let matched = self.visible_outlier_ids.clone();
            let count = matched.len();
            if let Some(&first) = matched.iter().next() {
                self.fleet.focused = Some(first);
            }
            self.fleet.zoomed = None;
            self.fleet.scope = BroadcastScope::Subset(matched);
            self.sync_page_to_focused();
            if self.fleet.view_mode == ViewMode::Merge {
                self.sync_page_after_merge = true;
            }
            self.show_toast(format!("Targeted {count} outlier host(s)"));
            return;
        }
        let count = self.fleet.apply_target_filter(filter);
        let label = match filter {
            TargetFilter::Failed => "failed",
            TargetFilter::Outliers => "outlier",
            TargetFilter::Disconnected => "disconnected",
            TargetFilter::Waiting => "waiting-for-input",
        };
        if count > 0 {
            self.sync_page_to_focused();
            self.show_toast(format!("Targeted {count} {label} host(s)"));
        } else {
            self.show_toast(format!("No {label} hosts to target"));
        }
    }

    pub(crate) fn scope_accent(&self) -> [f32; 4] {
        match &self.fleet.scope {
            BroadcastScope::Single => self.theme.scope_single,
            BroadcastScope::Subset(_) => self.theme.scope_subset,
            BroadcastScope::All => self.theme.scope_all,
        }
    }

    /// Resolve the current host-key challenge (`None` = Trust & Save all queued challenges).
    fn resolve_host_key_decision(&mut self, decision: Option<HostKeyDecision>) {
        if self.pending_challenges.is_empty() {
            return;
        }
        if self.host_key_grace_active() {
            return;
        }
        match decision {
            None => {
                let mut count = 0usize;
                while let Some(ch) = self.pending_challenges.pop_front() {
                    let _ = ch.reply.send(HostKeyDecision::TrustAndSave);
                    count += 1;
                }
                self.challenge_shown_at = None;
                self.show_toast(format!("Trusted & saved {count} host key(s)"));
            }
            Some(d) => {
                if let Some(ch) = self.pending_challenges.pop_front() {
                    let decided_key = (ch.host.clone(), ch.port, ch.fingerprint.clone());
                    let _ = ch.reply.send(d);
                    let mut remaining = VecDeque::with_capacity(self.pending_challenges.len());
                    while let Some(other) = self.pending_challenges.pop_front() {
                        if other.host == decided_key.0
                            && other.port == decided_key.1
                            && other.fingerprint == decided_key.2
                        {
                            let _ = other.reply.send(d);
                        } else {
                            remaining.push_back(other);
                        }
                    }
                    self.pending_challenges = remaining;
                }
                self.challenge_shown_at = if self.pending_challenges.is_empty() {
                    None
                } else {
                    Some(Instant::now())
                };
            }
        }
    }

    fn resolve_login(&mut self, action: LoginAction) {
        if action == LoginAction::Paste {
            if let Some(text) = self.read_clipboard_raw()
                && let Some(dialog) = &mut self.login_dialog
            {
                dialog.paste(&text);
            }
        } else if let Some(dialog) = self.login_dialog.take() {
            dialog.finish(action);
        }
    }

    fn paste_text_to_targets(&mut self, targets: &[SessionId], text: &str) {
        let sanitized = text.replace('\x1b', "");
        if sanitized.is_empty() {
            return;
        }
        for &id in targets {
            let Some(s) = self.fleet.session(id) else {
                continue;
            };
            let bracketed = s.is_bracketed_paste();
            s.inner
                .lock()
                .unwrap()
                .terminal
                .scroll_viewport(fleet_vt::ScrollAction::Bottom);
            let payload = if bracketed {
                let mut p = Vec::with_capacity(sanitized.len() + 12);
                p.extend_from_slice(b"\x1b[200~");
                p.extend_from_slice(sanitized.as_bytes());
                p.extend_from_slice(b"\x1b[201~");
                p
            } else {
                sanitized
                    .replace("\r\n", "\r")
                    .replace('\n', "\r")
                    .into_bytes()
            };
            self.fleet.send_raw_bytes_to(id, &payload);
        }
        self.selection = None;
    }

    fn paste_clipboard_to_targets(&mut self, targets: &[SessionId], prefer_primary: bool) {
        let text = if prefer_primary {
            self.read_primary_or_clipboard()
        } else {
            self.read_clipboard_raw()
        };
        if let Some(t) = text {
            self.paste_text_to_targets(targets, &t);
        }
    }

    fn read_clipboard_raw(&mut self) -> Option<String> {
        match &mut self.clipboard {
            Some(cb) => match cb.get_text() {
                Ok(t) => Some(t),
                Err(e) => {
                    self.show_toast(format!("Paste failed: {e}"));
                    None
                }
            },
            None => {
                self.show_toast("Clipboard unavailable");
                None
            }
        }
    }

    fn read_primary_or_clipboard(&mut self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            use arboard::{GetExtLinux, LinuxClipboardKind};
            if let Some(cb) = &mut self.clipboard
                && let Ok(t) = cb.get().clipboard(LinuxClipboardKind::Primary).text()
                && !t.is_empty()
            {
                return Some(t);
            }
        }
        self.read_clipboard_raw()
    }

    fn sync_selection_to_primary(&mut self) {
        #[cfg(target_os = "linux")]
        {
            use arboard::{LinuxClipboardKind, SetExtLinux};
            if let Some(sel) = self.selection
                && let Some(text) = self.extract_selection_text(sel)
                && let Some(cb) = &mut self.clipboard
            {
                let _ = cb.set().clipboard(LinuxClipboardKind::Primary).text(text);
            }
        }
    }

    fn handle_key(
        &mut self,
        key: &Key,
        unshifted_key: Option<&Key>,
        text: Option<&str>,
        repeat: bool,
    ) {
        // 1. Unknown host key modal
        if !self.pending_challenges.is_empty() {
            if repeat {
                return;
            }
            match key {
                Key::Character(c) if c.eq_ignore_ascii_case("a") => {
                    self.resolve_host_key_decision(None)
                }
                Key::Character(c) if c.eq_ignore_ascii_case("y") => {
                    self.resolve_host_key_decision(Some(HostKeyDecision::TrustAndSave))
                }
                Key::Character(c) if c.eq_ignore_ascii_case("o") => {
                    self.resolve_host_key_decision(Some(HostKeyDecision::TrustOnce))
                }
                Key::Character(c) if c.eq_ignore_ascii_case("n") => {
                    self.resolve_host_key_decision(Some(HostKeyDecision::Reject))
                }
                Key::Named(NamedKey::Escape) => {
                    self.resolve_host_key_decision(Some(HostKeyDecision::Reject))
                }
                _ => {}
            }
            return;
        }

        let ctrl = self.modifiers.control_key() || self.modifiers.super_key();
        let shift = self.modifiers.shift_key();
        let alt = self.modifiers.alt_key();

        // 2. Login dialog
        if let Some(dialog) = &mut self.login_dialog {
            if let Some(action) = dialog.handle_key(key, ctrl, shift, text, repeat) {
                self.resolve_login(action);
            }
            return;
        }

        // 3. Help overlay (matches draw_modals priority: HostKey > Login > Help > Launcher)
        if self.show_help {
            if !repeat
                && (matches!(key, Key::Named(NamedKey::Escape | NamedKey::F1))
                    || matches!(key, Key::Character(c) if c == "?" || c == "/"))
            {
                self.show_help = false;
            }
            return;
        }
        if !repeat && matches!(key, Key::Named(NamedKey::F1)) {
            self.show_help = true;
            return;
        }

        // 4. Fuzzy Launcher modal
        if self.input_focus == InputFocus::Launcher {
            if ctrl
                && shift
                && !repeat
                && matches!(key, Key::Character(c) if c.eq_ignore_ascii_case("v"))
            {
                if let Some(pasted) = self.read_clipboard_single_line() {
                    self.launcher_input.insert(&pasted);
                    self.launcher_selected = 0;
                    self.launcher_scroll = 0;
                }
                return;
            }
            let items = query_launcher(&self.fleet, &self.launcher_input.text);
            match key {
                Key::Named(NamedKey::Escape) => self.input_focus = InputFocus::Terminal,
                Key::Named(NamedKey::ArrowDown) if !items.is_empty() => {
                    self.launcher_selected = (self.launcher_selected + 1) % items.len();
                }
                Key::Named(NamedKey::ArrowUp) if !items.is_empty() => {
                    let n = items.len();
                    self.launcher_selected = (self.launcher_selected + n - 1) % n;
                }
                Key::Named(NamedKey::Enter) if !repeat => {
                    let sel = self.launcher_selected.min(items.len().saturating_sub(1));
                    if let Some(item) = items.get(sel) {
                        self.execute_launcher_action(item.action.clone());
                    }
                    if self.input_focus == InputFocus::Launcher {
                        self.input_focus = InputFocus::Terminal;
                    }
                }
                _ => {
                    if self.launcher_input.handle_key(key, ctrl, text) == Some(true) {
                        self.launcher_selected = 0;
                        self.launcher_scroll = 0;
                    }
                }
            }
            return;
        }

        // 5. Alt+Arrows spatial focus & Alt+1/2 view switching
        if alt && !ctrl && self.input_focus == InputFocus::Terminal {
            match key {
                Key::Named(NamedKey::ArrowLeft) => {
                    self.move_focus_direction(-1.0, 0.0);
                    return;
                }
                Key::Named(NamedKey::ArrowRight) => {
                    self.move_focus_direction(1.0, 0.0);
                    return;
                }
                Key::Named(NamedKey::ArrowUp) => {
                    self.move_focus_direction(0.0, -1.0);
                    return;
                }
                Key::Named(NamedKey::ArrowDown) => {
                    self.move_focus_direction(0.0, 1.0);
                    return;
                }
                Key::Character(c) if c == "1" => {
                    if !repeat {
                        self.set_view_mode(ViewMode::Grid);
                    }
                    return;
                }
                Key::Character(c) if c == "2" => {
                    if !repeat {
                        self.set_view_mode(ViewMode::FocusFilmstrip);
                    }
                    return;
                }
                Key::Character(c) if c == "3" => {
                    if !repeat {
                        self.set_view_mode(ViewMode::Merge);
                    }
                    return;
                }
                _ => {}
            }
        }

        // 6. Global App Shortcuts (Ctrl+Alt, Ctrl+zoom/page, Ctrl+Shift)
        if ctrl && self.handle_global_shortcut(key, shift, alt, repeat) {
            return;
        }

        // 7. Search Bar editing
        if self.input_focus == InputFocus::SearchBar {
            match key {
                Key::Named(NamedKey::Escape) => self.input_focus = InputFocus::Terminal,
                Key::Named(NamedKey::Enter) => self.jump_search_result(shift),
                _ => {
                    if self.search_input.handle_key(key, ctrl, text) == Some(true) {
                        self.rebuild_search_hits(true);
                    }
                }
            }
            return;
        }

        // 8. Per-target raw keystroke forwarding
        let mut any_sent = false;
        for id in self.fleet.target_session_ids() {
            let bytes = encode_key_for_session(
                &self.fleet,
                id,
                key,
                unshifted_key,
                self.modifiers,
                text,
                repeat,
            );
            if !bytes.is_empty() {
                any_sent = true;
                if let Some(s) = self.fleet.session(id) {
                    s.inner
                        .lock()
                        .unwrap()
                        .terminal
                        .scroll_viewport(fleet_vt::ScrollAction::Bottom);
                }
                self.fleet.send_raw_bytes_to(id, &bytes);
            }
        }
        if any_sent {
            self.selection = None;
        }
    }

    fn handle_global_shortcut(&mut self, key: &Key, shift: bool, alt: bool, repeat: bool) -> bool {
        if alt {
            match key {
                Key::Character(c) if c.eq_ignore_ascii_case("f") => {
                    if !repeat {
                        self.apply_filter_with_toast(TargetFilter::Failed);
                    }
                    return true;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("o") => {
                    if !repeat {
                        self.apply_filter_with_toast(TargetFilter::Outliers);
                    }
                    return true;
                }
                Key::Character(c) if c.eq_ignore_ascii_case("d") => {
                    if !repeat {
                        self.apply_filter_with_toast(TargetFilter::Disconnected);
                    }
                    return true;
                }
                _ => {}
            }
        }

        let page_item_count = if self.fleet.view_mode == ViewMode::Merge {
            self.merged_group_order.len()
        } else {
            self.fleet.sessions.len()
        };
        let multi_page_grid = matches!(self.fleet.view_mode, ViewMode::Grid | ViewMode::Merge)
            && self.fleet.zoomed.is_none()
            && page_item_count > self.per_page();

        match key {
            Key::Character(c) if c == "=" || c == "+" => {
                self.set_font_size(self.atlas.font_size + 1.5);
                return true;
            }
            Key::Character(c) if c == "-" && !shift => {
                self.set_font_size(self.atlas.font_size - 1.5);
                return true;
            }
            Key::Character(c) if c == "0" && !shift => {
                if !repeat {
                    self.set_font_size(AppConfig::default().font_size);
                }
                return true;
            }
            Key::Named(NamedKey::PageUp) if multi_page_grid => {
                self.grid_page = self.grid_page.saturating_sub(1);
                self.sync_focused_to_page();
                return true;
            }
            Key::Named(NamedKey::PageDown) if multi_page_grid => {
                self.grid_page = self.grid_page.saturating_add(1);
                self.sync_focused_to_page();
                return true;
            }
            _ => {}
        }

        if !shift {
            return false;
        }
        enum CtrlShiftCmd {
            Help,
            Launcher,
            CycleScope,
            Search,
            Theme,
            InlineDiff,
            NormalizeDiff,
            Reconnect,
            ClosePane,
            Quit,
            Copy,
            Paste,
            View(ViewMode),
            ToggleZoom,
        }
        let cmd = match key {
            Key::Character(c) if c == "?" || c == "/" => Some(CtrlShiftCmd::Help),
            Key::Character(c) if c.eq_ignore_ascii_case("k") => Some(CtrlShiftCmd::Launcher),
            Key::Character(c) if c.eq_ignore_ascii_case("b") => Some(CtrlShiftCmd::CycleScope),
            Key::Character(c) if c.eq_ignore_ascii_case("f") => Some(CtrlShiftCmd::Search),
            Key::Character(c) if c.eq_ignore_ascii_case("t") => Some(CtrlShiftCmd::Theme),
            Key::Character(c) if c.eq_ignore_ascii_case("d") => Some(CtrlShiftCmd::InlineDiff),
            Key::Character(c) if c.eq_ignore_ascii_case("n") => Some(CtrlShiftCmd::NormalizeDiff),
            Key::Character(c) if c.eq_ignore_ascii_case("r") => Some(CtrlShiftCmd::Reconnect),
            Key::Character(c) if c.eq_ignore_ascii_case("w") => Some(CtrlShiftCmd::ClosePane),
            Key::Character(c) if c.eq_ignore_ascii_case("q") => Some(CtrlShiftCmd::Quit),
            Key::Character(c) if c.eq_ignore_ascii_case("c") => Some(CtrlShiftCmd::Copy),
            Key::Character(c) if c.eq_ignore_ascii_case("v") => Some(CtrlShiftCmd::Paste),
            Key::Character(c) if c == "!" || c == "1" => Some(CtrlShiftCmd::View(ViewMode::Grid)),
            Key::Character(c) if c == "@" || c == "2" => {
                Some(CtrlShiftCmd::View(ViewMode::FocusFilmstrip))
            }
            Key::Character(c) if c == "#" || c == "3" => Some(CtrlShiftCmd::View(ViewMode::Merge)),
            Key::Named(NamedKey::Enter) => Some(CtrlShiftCmd::ToggleZoom),
            _ => None,
        };
        let Some(cmd) = cmd else {
            return false;
        };
        if repeat {
            // Swallow held repeats on bound Ctrl+Shift shortcuts so holding Ctrl+Shift+W/Q/T never cascades
            return true;
        }

        match cmd {
            CtrlShiftCmd::Help => self.show_help = !self.show_help,
            CtrlShiftCmd::Launcher => {
                self.launcher_input.clear();
                self.launcher_selected = 0;
                self.launcher_scroll = 0;
                self.input_focus = InputFocus::Launcher;
            }
            CtrlShiftCmd::CycleScope => self.fleet.cycle_broadcast_scope(),
            CtrlShiftCmd::Search => {
                self.input_focus = if self.input_focus == InputFocus::SearchBar {
                    InputFocus::Terminal
                } else {
                    self.search_input.move_end();
                    self.rebuild_search_hits(true);
                    InputFocus::SearchBar
                };
            }
            CtrlShiftCmd::Theme => self.toggle_theme(),
            CtrlShiftCmd::InlineDiff => self.toggle_inline_diff(),
            CtrlShiftCmd::NormalizeDiff => self.toggle_normalize_diff(),
            CtrlShiftCmd::Reconnect => self.reconnect_disconnected_targets(),
            CtrlShiftCmd::ClosePane => self.close_focused_pane(),
            CtrlShiftCmd::Quit => {
                if self.fleet.sessions.is_empty()
                    || self
                        .quit_confirm_at
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(2500))
                {
                    self.should_quit = true;
                } else {
                    self.quit_confirm_at = Some(Instant::now());
                    let n = self.fleet.sessions.len();
                    let noun = if n == 1 { "pane" } else { "panes" };
                    self.show_toast(format!(
                        "Press Ctrl+Shift+Q again to quit ({n} {noun} open)"
                    ));
                }
            }
            CtrlShiftCmd::Copy => self.copy_selection_or_pane(),
            CtrlShiftCmd::Paste => {
                if self.input_focus == InputFocus::Terminal {
                    let targets = self.fleet.target_session_ids();
                    self.paste_clipboard_to_targets(&targets, false);
                } else if self.input_focus == InputFocus::SearchBar
                    && let Some(pasted) = self.read_clipboard_single_line()
                {
                    self.search_input.insert(&pasted);
                    self.rebuild_search_hits(true);
                }
            }
            CtrlShiftCmd::View(mode) => self.set_view_mode(mode),
            CtrlShiftCmd::ToggleZoom => {
                self.fleet.toggle_zoom();
                if self.fleet.zoomed.is_none() {
                    self.sync_page_to_focused();
                    if self.fleet.view_mode == ViewMode::Merge {
                        self.sync_page_after_merge = true;
                    }
                }
            }
        }
        true
    }

    fn read_clipboard_single_line(&mut self) -> Option<String> {
        self.read_clipboard_raw()
            .map(|t| t.replace(['\r', '\n'], " "))
    }

    fn copy_selection_or_pane(&mut self) {
        if let Some(sel) = self.selection
            && self
                .last_layout
                .as_ref()
                .is_some_and(|l| l.panes.iter().any(|p| p.session_id == sel.session_id))
            && let Some(selected_text) = self.extract_selection_text(sel)
        {
            self.write_clipboard(selected_text, "Copied selection to clipboard");
            return;
        }
        if let Some(id) = self.fleet.focused
            && let Some(s) = self.fleet.session(id)
            && let Some(snap) = s.snapshot()
        {
            let screen = snap
                .rows_data
                .iter()
                .map(|r| row_to_string(r).trim_end().to_string())
                .collect::<Vec<_>>()
                .join("\n")
                .trim_end_matches('\n')
                .to_string();
            let alias = s.host.alias.clone();
            self.write_clipboard(screen, format!("Copied '{alias}' screen to clipboard"));
        }
    }

    fn write_clipboard(&mut self, text: String, ok_msg: impl Into<String>) {
        match &mut self.clipboard {
            Some(cb) => match cb.set_text(text) {
                Ok(()) => self.show_toast(ok_msg),
                Err(e) => self.show_toast(format!("Copy failed: {e}")),
            },
            None => self.show_toast("Clipboard unavailable"),
        }
    }

    fn jump_search_result(&mut self, backwards: bool) {
        self.rebuild_search_hits(false);
        if self.search_hits.is_empty() {
            return;
        }
        let len = self.search_hits.len();
        let cur = self.search_idx.min(len - 1);
        let idx = if !self.search_jumped {
            if backwards { len - 1 } else { 0 }
        } else if backwards {
            (cur + len - 1) % len
        } else {
            (cur + 1) % len
        };
        let (sid, line_idx) = self.search_hits[idx];
        self.focus_session_and_sync(sid);
        if let Some(s) = self.fleet.session(sid) {
            let mut guard = s.inner.lock().unwrap();
            let rows = guard.terminal.rows() as usize;
            let scroll_row = line_idx.saturating_sub(rows / 3);
            guard
                .terminal
                .scroll_viewport(fleet_vt::ScrollAction::Row(scroll_row));
        }
        if self.selection.map(|s| s.session_id) == Some(sid) {
            self.selection = None;
        }
        self.search_idx = idx;
        self.search_jumped = true;
    }

    fn close_focused_pane(&mut self) {
        if let Some(id) = self.fleet.focused {
            let alias = self
                .fleet
                .session(id)
                .map(|s| s.host.alias.clone())
                .unwrap_or_default();
            if self.fleet.close_session(id) {
                self.last_pane_dims.remove(&id);
                if self.selection.map(|s| s.session_id) == Some(id) {
                    self.selection = None;
                }
                if self.input_focus == InputFocus::SearchBar {
                    self.rebuild_search_hits(false);
                }
                self.sync_page_to_focused();
                self.show_toast(format!("Closed pane '{alias}'"));
            }
        }
    }

    fn move_focus_direction(&mut self, dx: f32, dy: f32) {
        if self.fleet.zoomed.is_some() {
            return;
        }
        let Some(layout) = &self.last_layout else {
            return;
        };
        let Some(cur_id) = self.fleet.focused else {
            return;
        };

        if self.fleet.view_mode == ViewMode::FocusFilmstrip {
            if let Some(pos) = self.fleet.sessions.iter().position(|s| s.id == cur_id) {
                let delta = if dy < 0.0 || dx < 0.0 {
                    -1isize
                } else {
                    1isize
                };
                let len = self.fleet.sessions.len() as isize;
                if len > 0 {
                    let next = ((pos as isize + delta).rem_euclid(len)) as usize;
                    self.fleet.focused = Some(self.fleet.sessions[next].id);
                }
            }
            return;
        }

        let Some(cur_pane) = layout.panes.iter().find(|p| {
            p.session_id == cur_id
                || self
                    .merged_groups
                    .get(&p.session_id)
                    .is_some_and(|m| m.contains(&cur_id))
        }) else {
            return;
        };
        let cx = cur_pane.outer.x + cur_pane.outer.w * 0.5;
        let cy = cur_pane.outer.y + cur_pane.outer.h * 0.5;

        let mut best: Option<(SessionId, f32)> = None;
        for pane in &layout.panes {
            if pane.session_id == cur_pane.session_id {
                continue;
            }
            let vx = (pane.outer.x + pane.outer.w * 0.5) - cx;
            let vy = (pane.outer.y + pane.outer.h * 0.5) - cy;
            let proj = vx * dx + vy * dy;
            if proj <= 1.0 {
                continue;
            }
            let score = proj + (vx * (-dy) + vy * dx).abs() * 2.5;
            if best.map(|(_, b)| score < b).unwrap_or(true) {
                best = Some((pane.session_id, score));
            }
        }
        if let Some((next_id, _)) = best {
            self.fleet.focused = Some(next_id);
        }
    }

    fn pixel_to_cell(&self, pane: &PaneLayout, px: f32, py: f32) -> (u16, u16) {
        let cw = self.atlas.cell_width.max(1.0);
        let ch = self.atlas.cell_height.max(1.0);
        let raw_col = ((px - pane.content.x).max(0.0) / cw).floor() as u16;
        let raw_row = ((py - pane.content.y).max(0.0) / ch).floor() as u16;
        if let Some(&(cols, rows)) = self.last_pane_dims.get(&pane.session_id) {
            (
                raw_col.min(cols.saturating_sub(1)),
                raw_row.min(rows.saturating_sub(1)),
            )
        } else {
            (raw_col, raw_row)
        }
    }

    fn select_word_or_line(&mut self, id: SessionId, cell: (u16, u16), streak: u8) {
        let Some(snap) = self.fleet.session(id).and_then(|s| s.snapshot()) else {
            return;
        };
        let Some(row) = snap.rows_data.get(cell.1 as usize) else {
            return;
        };
        if row.cells.is_empty() {
            return;
        }
        let max_c = (row.cells.len() - 1) as u16;
        if streak >= 3 {
            self.selection = Some(SelectionState {
                session_id: id,
                anchor: (0, cell.1),
                head: (max_c, cell.1),
                dragging: false,
                active: true,
            });
            self.sync_selection_to_primary();
            return;
        }
        let mut col = (cell.0 as usize).min(row.cells.len() - 1);
        if row.cells[col].width == CellWidth::SpacerTail && col > 0 {
            col -= 1;
        }
        let cell_is_word = |i: usize| -> bool {
            let Some(c) = row.cells.get(i) else {
                return false;
            };
            if c.width == CellWidth::SpacerTail {
                return i > 0
                    && row
                        .cells
                        .get(i - 1)
                        .and_then(|p| p.text.chars().next())
                        .map(is_word_char)
                        .unwrap_or(false);
            }
            c.text.chars().next().map(is_word_char).unwrap_or(false)
        };
        if !cell_is_word(col) {
            let end_col = if row.cells[col].width == CellWidth::Wide && col + 1 < row.cells.len() {
                col + 1
            } else {
                col
            };
            self.selection = Some(SelectionState {
                session_id: id,
                anchor: (col as u16, cell.1),
                head: (end_col as u16, cell.1),
                dragging: false,
                active: true,
            });
            self.sync_selection_to_primary();
            return;
        }
        let mut start = col;
        while start > 0 && cell_is_word(start - 1) {
            start -= 1;
        }
        if row.cells[start].width == CellWidth::SpacerTail && start > 0 {
            start -= 1;
        }
        let mut end = col;
        while end + 1 < row.cells.len() && cell_is_word(end + 1) {
            end += 1;
        }
        if row.cells[end].width == CellWidth::Wide && end + 1 < row.cells.len() {
            end += 1;
        }
        self.selection = Some(SelectionState {
            session_id: id,
            anchor: (start as u16, cell.1),
            head: (end as u16, cell.1),
            dragging: false,
            active: true,
        });
        self.sync_selection_to_primary();
    }

    fn update_hover_and_cursor(&mut self) {
        let (mx, my) = self.cursor_pos;
        let mut icon = CursorIcon::Default;
        let mut sig: u64 = 0;

        if !self.pending_challenges.is_empty() {
            for (i, (r, _)) in self.host_key_buttons.iter().enumerate() {
                if r.contains(mx, my) {
                    icon = CursorIcon::Pointer;
                    sig = 100 + i as u64;
                    break;
                }
            }
        } else if self.login_dialog.is_some() {
            for (i, (r, _)) in self.login_buttons.iter().enumerate() {
                if r.contains(mx, my) {
                    icon = CursorIcon::Pointer;
                    sig = 150 + i as u64;
                    break;
                }
            }
        } else if self.show_help {
            icon = CursorIcon::Pointer;
        } else if self.input_focus == InputFocus::Launcher {
            for (i, (r, _)) in self.launcher_row_hits.iter().enumerate() {
                if r.contains(mx, my) {
                    icon = CursorIcon::Pointer;
                    sig = 200 + i as u64;
                    break;
                }
            }
        } else {
            for (i, btn) in self.hud_buttons.iter().enumerate() {
                if btn.rect.contains(mx, my) {
                    icon = CursorIcon::Pointer;
                    sig = 300 + i as u64;
                    break;
                }
            }
            if sig == 0
                && let Some(layout) = &self.last_layout
            {
                if let Some(strip) = layout.filmstrip
                    && strip.contains(mx, my)
                    && my >= strip.y + 6.0
                {
                    let visible_rows =
                        ((strip.h - 12.0) / FILMSTRIP_ROW_H).floor().max(1.0) as usize;
                    let rel = ((my - strip.y - 6.0) / FILMSTRIP_ROW_H).floor() as usize;
                    if rel < visible_rows && self.filmstrip_scroll + rel < self.fleet.sessions.len()
                    {
                        icon = CursorIcon::Pointer;
                        sig = 400 + rel as u64;
                    }
                }
                if sig == 0 {
                    for pane in &layout.panes {
                        if pane.header.contains(mx, my) {
                            icon = CursorIcon::Pointer;
                            break;
                        } else if pane.content.contains(mx, my) {
                            icon = CursorIcon::Text;
                            break;
                        }
                    }
                }
            }
        }

        if icon != self.last_cursor_icon {
            self.last_cursor_icon = icon;
            if let Some(w) = &self.window {
                w.set_cursor(icon);
            }
        }
        if sig != self.last_hover_sig {
            self.last_hover_sig = sig;
            self.request_redraw();
        }
    }

    fn extract_selection_text(&self, sel: SelectionState) -> Option<String> {
        if !sel.active {
            return None;
        }
        let snap = self.fleet.session(sel.session_id)?.snapshot()?;
        let ((sc, sr), (ec, er)) = sel.normalized_bounds();
        let mut lines = Vec::new();
        for r in sr..=er {
            let Some(row) = snap.rows_data.get(r as usize) else {
                continue;
            };
            let mut start_c = if r == sr { sc as usize } else { 0 };
            if start_c > 0
                && row
                    .cells
                    .get(start_c)
                    .map(|c| c.width == CellWidth::SpacerTail)
                    .unwrap_or(false)
            {
                start_c -= 1;
            }
            let end_c = if r == er {
                (ec as usize + 1).min(row.cells.len())
            } else {
                row.cells.len()
            };
            let mut line = String::new();
            for cell in row
                .cells
                .iter()
                .skip(start_c)
                .take(end_c.saturating_sub(start_c))
            {
                if cell.width == CellWidth::SpacerTail || cell.width == CellWidth::SpacerHead {
                    continue;
                }
                if cell.text.is_empty() {
                    line.push(' ');
                } else {
                    line.push_str(&cell.text);
                }
            }
            lines.push(line.trim_end().to_string());
        }
        let joined = lines.join("\n");
        (!joined.is_empty()).then_some(joined)
    }

    fn execute_launcher_action(&mut self, action: LauncherAction) {
        match action {
            LauncherAction::FocusSession(id) => self.focus_session_and_sync(id),
            LauncherAction::TargetSessions(ids) => {
                if let Some(&first) = ids.first() {
                    self.fleet.focused = Some(first);
                }
                self.fleet.zoomed = None;
                let count = ids.len();
                self.fleet.scope = BroadcastScope::Subset(ids.into_iter().collect());
                self.sync_page_to_focused();
                self.show_toast(format!("Targeted {count} host(s)"));
            }
            LauncherAction::ToggleNormalize => self.toggle_normalize_diff(),
            LauncherAction::ToggleInlineDiff => self.toggle_inline_diff(),
            LauncherAction::ToggleTheme => self.toggle_theme(),
            LauncherAction::ReconnectTargets => self.reconnect_disconnected_targets(),
            LauncherAction::ForceReconnectFocused => {
                if let Some(id) = self.fleet.focused {
                    let alias = self
                        .fleet
                        .session(id)
                        .map(|s| s.host.alias.clone())
                        .unwrap_or_default();
                    self.last_pane_dims.remove(&id);
                    self.fleet.spawn_reconnect_session(self.rt.handle(), id);
                    self.show_toast(format!("Reconnecting '{alias}'..."));
                }
            }
            LauncherAction::CloseFocusedPane => self.close_focused_pane(),
            LauncherAction::ShowHelp => self.show_help = true,
            LauncherAction::ConnectNewHost(alias) => {
                if self.is_local_mode {
                    self.show_toast("SSH connect is unavailable in --local mode");
                    return;
                }
                let entry = SshConfigInventory::load_default().resolve_host(&alias);
                match self.fleet.add_and_connect_host(self.rt.handle(), entry) {
                    Ok(id) => {
                        if let Some(s) = self.fleet.session(id) {
                            let mut guard = s.inner.lock().unwrap();
                            let _ = guard.terminal.set_default_colors(
                                self.theme.term_fg,
                                self.theme.term_bg,
                                self.theme.term_cursor,
                            );
                            let _ = guard.terminal.set_ansi_palette_16(self.theme.ansi16);
                        }
                        self.focus_session_and_sync(id);
                        self.show_toast(format!("Connecting to '{alias}'..."));
                    }
                    Err(e) => self.show_toast(format!("Failed to add '{alias}': {e}")),
                }
            }
        }
    }

    fn handle_click(&mut self) {
        let (mx, my) = self.cursor_pos;
        if !self.pending_challenges.is_empty() {
            for (rect, dec) in self.host_key_buttons.clone() {
                if rect.contains(mx, my) {
                    self.resolve_host_key_decision(dec);
                    return;
                }
            }
            return;
        }
        if self.login_dialog.is_some() {
            let hit = self.login_buttons.iter().find(|(r, _)| r.contains(mx, my));
            if let Some(&(_, action)) = hit {
                self.resolve_login(action);
            }
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.input_focus == InputFocus::Launcher {
            for (rect, action) in self.launcher_row_hits.clone() {
                if rect.contains(mx, my) {
                    self.execute_launcher_action(action);
                    if self.input_focus == InputFocus::Launcher {
                        self.input_focus = InputFocus::Terminal;
                    }
                    return;
                }
            }
            if self
                .launcher_modal_rect
                .map(|r| !r.contains(mx, my))
                .unwrap_or(true)
            {
                self.input_focus = InputFocus::Terminal;
            }
            return;
        }

        for btn in self.hud_buttons.clone() {
            if btn.rect.contains(mx, my) {
                match btn.action {
                    HudAction::SetView(v) => self.set_view_mode(v),
                    HudAction::Filter(f) => self.apply_filter_with_toast(f),
                    HudAction::ToggleInlineDiff => self.toggle_inline_diff(),
                    HudAction::CycleScope => self.fleet.cycle_broadcast_scope(),
                    HudAction::Unzoom => {
                        self.fleet.zoomed = None;
                        self.sync_page_to_focused();
                        if self.fleet.view_mode == ViewMode::Merge {
                            self.sync_page_after_merge = true;
                        }
                    }
                    HudAction::PrevPage => {
                        self.grid_page = self.grid_page.saturating_sub(1);
                        self.sync_focused_to_page();
                    }
                    HudAction::NextPage => {
                        self.grid_page = self.grid_page.saturating_add(1);
                        self.sync_focused_to_page();
                    }
                    HudAction::SearchPrev => self.jump_search_result(true),
                    HudAction::SearchNext => self.jump_search_result(false),
                    HudAction::SearchClose => self.input_focus = InputFocus::Terminal,
                }
                return;
            }
        }

        let Some(layout) = self.last_layout.clone() else {
            return;
        };
        if layout
            .bottom_bar
            .map(|b| b.contains(mx, my))
            .unwrap_or(false)
        {
            return;
        }

        if let Some(strip) = layout.filmstrip
            && strip.contains(mx, my)
            && my >= strip.y + 6.0
        {
            let visible_rows = ((strip.h - 12.0) / FILMSTRIP_ROW_H).floor().max(1.0) as usize;
            let rel_idx = ((my - strip.y - 6.0) / FILMSTRIP_ROW_H).floor() as usize;
            if rel_idx < visible_rows
                && let Some(s) = self.fleet.sessions.get(self.filmstrip_scroll + rel_idx)
            {
                let id = s.id;
                if self.modifiers.control_key() {
                    self.fleet.toggle_subset_member(id);
                } else {
                    self.fleet.focused = Some(id);
                }
                self.input_focus = InputFocus::Terminal;
            }
            return;
        }

        for pane in &layout.panes {
            if pane.outer.contains(mx, my) {
                let id = pane.session_id;
                if self.modifiers.control_key() {
                    if let Some(members) = self.merged_groups.get(&id).cloned()
                        && members.len() > 1
                    {
                        self.toggle_subset_group(&members);
                    } else {
                        self.fleet.toggle_subset_member(id);
                    }
                } else {
                    self.fleet.focused = Some(id);
                    if pane.header.contains(mx, my) {
                        let now = Instant::now();
                        if let Some((prev_t, prev_id)) = self.last_click
                            && prev_id == id
                            && now.duration_since(prev_t) < Duration::from_millis(350)
                        {
                            self.fleet.toggle_zoom();
                            if self.fleet.zoomed.is_none() {
                                self.sync_page_to_focused();
                                if self.fleet.view_mode == ViewMode::Merge {
                                    self.sync_page_after_merge = true;
                                }
                            }
                            self.last_click = None;
                            return;
                        }
                        self.last_click = Some((now, id));
                    } else if pane.content.contains(mx, my) {
                        let cell = self.pixel_to_cell(pane, mx, my);
                        let now = Instant::now();
                        let streak = match self.content_click {
                            Some((prev_t, prev_id, prev_cell, prev_n))
                                if prev_id == id
                                    && prev_cell == cell
                                    && now.duration_since(prev_t) < Duration::from_millis(350) =>
                            {
                                (prev_n % 3) + 1
                            }
                            _ => 1,
                        };
                        self.content_click = Some((now, id, cell, streak));
                        if streak >= 2 {
                            self.select_word_or_line(id, cell, streak);
                        } else {
                            self.selection = Some(SelectionState {
                                session_id: id,
                                anchor: cell,
                                head: cell,
                                dragging: true,
                                active: false,
                            });
                        }
                    }
                }
                self.input_focus = InputFocus::Terminal;
                return;
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for FleetApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let attrs = Window::default_attributes()
                .with_title("a440mux — Fleet Terminal")
                .with_inner_size(winit::dpi::LogicalSize::new(1440.0, 900.0));
            let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
            let scale = (window.scale_factor() as f32).clamp(1.0, 4.0);
            self.scale_factor = scale;
            self.atlas = GlyphAtlas::new(
                self.atlas.font_size,
                scale,
                self.app_cfg.font_family.clone(),
            );
            let renderer = GpuRenderer::new(Arc::clone(&window)).expect("init wgpu renderer");
            self.window = Some(window);
            self.renderer = Some(renderer);
            self.request_redraw();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: UserEvent) {
        self.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(new_size) => {
                if let Some(r) = &mut self.renderer {
                    r.resize(new_size.width, new_size.height);
                }
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let s = (scale_factor as f32).clamp(1.0, 4.0);
                self.scale_factor = s;
                if let Some(r) = &mut self.renderer {
                    r.set_scale_factor(s);
                }
                self.atlas =
                    GlyphAtlas::new(self.atlas.font_size, s, self.app_cfg.font_family.clone());
                self.last_pane_dims.clear();
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                let inv = 1.0 / self.scale_factor.max(1.0);
                self.cursor_pos = (position.x as f32 * inv, position.y as f32 * inv);
                if let Some(sel) = self.selection
                    && sel.dragging
                    && let Some(layout) = &self.last_layout
                    && let Some(pane) = layout.panes.iter().find(|p| p.session_id == sel.session_id)
                {
                    let cell = self.pixel_to_cell(pane, self.cursor_pos.0, self.cursor_pos.1);
                    if let Some(s) = &mut self.selection {
                        s.head = cell;
                        if s.head != s.anchor {
                            s.active = true;
                        }
                    }
                    self.request_redraw();
                }
                self.update_hover_and_cursor();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.handle_click();
                self.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Middle,
                ..
            } => {
                if !self.is_modal_open() && self.input_focus == InputFocus::Terminal {
                    let (mx, my) = self.cursor_pos;
                    if let Some(id) = self.last_layout.as_ref().and_then(|l| {
                        l.panes
                            .iter()
                            .find(|p| p.content.contains(mx, my))
                            .map(|p| p.session_id)
                    }) {
                        self.fleet.focused = Some(id);
                        self.paste_clipboard_to_targets(&[id], true);
                        self.request_redraw();
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                if let Some(sel) = &mut self.selection
                    && sel.dragging
                {
                    sel.dragging = false;
                    if !sel.active {
                        self.selection = None;
                    } else {
                        self.sync_selection_to_primary();
                    }
                    self.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines: isize = match delta {
                    MouseScrollDelta::LineDelta(_, y) => {
                        self.scroll_pixel_accum = 0.0;
                        -(y.round() as isize) * 3
                    }
                    MouseScrollDelta::PixelDelta(p) => {
                        self.scroll_pixel_accum += p.y as f32 / self.scale_factor.max(1.0);
                        let step = 12.0;
                        let ticks = (self.scroll_pixel_accum / step).trunc() as isize;
                        self.scroll_pixel_accum -= ticks as f32 * step;
                        -ticks
                    }
                };
                if lines == 0 {
                    return;
                }
                let (mx, my) = self.cursor_pos;
                if !self.pending_challenges.is_empty()
                    || self.login_dialog.is_some()
                    || self.show_help
                {
                    return;
                }
                if self.input_focus == InputFocus::Launcher {
                    if self
                        .launcher_modal_rect
                        .map(|r| r.contains(mx, my))
                        .unwrap_or(false)
                    {
                        let items_len =
                            query_launcher(&self.fleet, &self.launcher_input.text).len();
                        if items_len > 0 {
                            let step = lines.unsigned_abs().min(3);
                            self.launcher_selected = if lines < 0 {
                                self.launcher_selected.saturating_sub(step)
                            } else {
                                (self.launcher_selected + step).min(items_len - 1)
                            };
                            self.request_redraw();
                        }
                    }
                    return;
                }
                if let Some(strip) = self.last_layout.as_ref().and_then(|l| l.filmstrip)
                    && strip.contains(mx, my)
                {
                    let visible_rows =
                        ((strip.h - 12.0) / FILMSTRIP_ROW_H).floor().max(1.0) as usize;
                    let max_scroll = self.fleet.sessions.len().saturating_sub(visible_rows);
                    self.filmstrip_scroll = if lines < 0 {
                        self.filmstrip_scroll.saturating_sub(lines.unsigned_abs())
                    } else {
                        (self.filmstrip_scroll + lines as usize).min(max_scroll)
                    };
                    self.request_redraw();
                    return;
                }
                // Shift+Wheel scrolls all targeted non-alt-screen panes together
                if self.modifiers.shift_key() {
                    let targets = self.fleet.target_session_ids();
                    for id in targets {
                        if let Some(s) = self.fleet.session(id)
                            && !s.is_alternate_screen()
                        {
                            if self.selection.map(|sel| sel.session_id) == Some(id) {
                                self.selection = None;
                            }
                            s.inner
                                .lock()
                                .unwrap()
                                .terminal
                                .scroll_viewport(fleet_vt::ScrollAction::Delta(lines));
                        }
                    }
                    self.request_redraw();
                    return;
                }
                let hovered_id = self.last_layout.as_ref().and_then(|l| {
                    l.panes
                        .iter()
                        .find(|p| p.outer.contains(mx, my))
                        .map(|p| p.session_id)
                });
                if let Some(id) = hovered_id.or(self.fleet.focused)
                    && let Some(s) = self.fleet.session(id)
                {
                    if s.is_alternate_screen() {
                        let arrow = if lines < 0 {
                            Key::Named(NamedKey::ArrowUp)
                        } else {
                            Key::Named(NamedKey::ArrowDown)
                        };
                        let bytes = encode_key_for_session(
                            &self.fleet,
                            id,
                            &arrow,
                            None,
                            self.modifiers,
                            None,
                            false,
                        );
                        for _ in 0..lines.unsigned_abs().min(5) {
                            self.fleet.send_raw_bytes_to(id, &bytes);
                        }
                    } else {
                        if self.selection.map(|sel| sel.session_id) == Some(id) {
                            self.selection = None;
                        }
                        s.inner
                            .lock()
                            .unwrap()
                            .terminal
                            .scroll_viewport(fleet_vt::ScrollAction::Delta(lines));
                        if self.fleet.view_mode == ViewMode::Merge {
                            self.merge_dirty = true;
                            self.sync_page_after_merge = true;
                        }
                    }
                }
                self.request_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let unshifted = event.key_without_modifiers();
                let is_modifier_key = matches!(
                    event.logical_key,
                    Key::Named(
                        NamedKey::Control | NamedKey::Shift | NamedKey::Alt | NamedKey::Super
                    )
                );
                let is_quit_chord = (self.modifiers.control_key() || self.modifiers.super_key())
                    && self.modifiers.shift_key()
                    && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("q"));
                if !is_quit_chord && !is_modifier_key {
                    self.quit_confirm_at = None;
                }
                self.handle_key(
                    &event.logical_key,
                    Some(&unshifted),
                    event.text.as_deref(),
                    event.repeat,
                );
                if self.should_quit {
                    event_loop.exit();
                    return;
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.needs_redraw = false;
                if self.window.as_ref().is_some_and(|w| {
                    let s = w.inner_size();
                    s.width == 0 || s.height == 0
                }) {
                    return;
                }
                self.poll_background();
                self.build_frame();
                if self.atlas.take_evicted() {
                    self.build_frame();
                    let _ = self.atlas.take_evicted();
                }
                let clear = self.theme.clear_rgba;
                if let Some(renderer) = &mut self.renderer {
                    match renderer.render(&mut self.atlas, &self.draw_list, clear) {
                        Ok(()) => {}
                        Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                            if let Some(win) = &self.window {
                                let phys = win.inner_size();
                                if phys.width > 0 && phys.height > 0 {
                                    renderer.resize(phys.width, phys.height);
                                    self.request_redraw();
                                }
                            }
                        }
                        Err(wgpu::SurfaceError::OutOfMemory) => event_loop.exit(),
                        Err(_) => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.needs_redraw
            && let Some(w) = &self.window
        {
            w.request_redraw();
        }
        let now = Instant::now();
        let mut next_wake: Option<Instant> = None;

        // Wake when host-key 350ms grace period finishes so dimmed trust buttons brighten automatically
        let mut grace_pending = false;
        if let Some(shown) = self.challenge_shown_at {
            let ready_at = shown + Duration::from_millis(355);
            if ready_at > now {
                grace_pending = true;
                next_wake = Some(next_wake.map_or(ready_at, |cur| cur.min(ready_at)));
            }
        }
        if grace_pending {
            self.challenge_grace_armed = true;
        } else if self.challenge_grace_armed {
            self.challenge_grace_armed = false;
            self.request_redraw();
        }

        let mut any_streaming = false;
        for s in &self.fleet.sessions {
            let idle_at = s.last_output_at() + Duration::from_millis(360);
            if idle_at > now {
                any_streaming = true;
                next_wake = Some(next_wake.map_or(idle_at, |cur| cur.min(idle_at)));
            }
        }
        if any_streaming {
            self.streaming_wake_armed = true;
            // In Merge view, ensure a chatty host (tail -f / btop) never starves group updates >2.5s.
            if self.fleet.view_mode == ViewMode::Merge && self.fleet.zoomed.is_none() {
                let merge_due = self.merge_last_rebuilt + Duration::from_millis(2500);
                if merge_due <= now {
                    self.request_redraw();
                } else {
                    next_wake = Some(next_wake.map_or(merge_due, |cur| cur.min(merge_due)));
                }
            }
        } else if self.streaming_wake_armed {
            self.streaming_wake_armed = false;
            self.request_redraw();
        }

        if let Some((ts, _)) = &self.status_toast {
            let expiry = *ts + Duration::from_secs(3);
            if now >= expiry {
                self.status_toast = None;
                self.request_redraw();
            } else {
                next_wake = Some(next_wake.map_or(expiry, |cur| cur.min(expiry)));
            }
        }

        if let Some(wake_at) = next_wake {
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake_at));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

fn apply_theme_to_fleet(fleet: &FleetManager, theme: &Theme) {
    for session in &fleet.sessions {
        let mut guard = session.inner.lock().unwrap();
        let _ = guard
            .terminal
            .set_default_colors(theme.term_fg, theme.term_bg, theme.term_cursor);
        let _ = guard.terminal.set_ansi_palette_16(theme.ansi16);
    }
}
