//! Frame building and UI rendering helpers (HUD, 2-line Filmstrip, Terminal Panes, Search Bar, Modals).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use fleet_core::{
    BroadcastScope, ConnectionState, LauncherAction, PaneDiff, PaneLines, SessionId, TargetFilter,
    ViewMode, ViewportDiff, group_identical_panes, query_launcher, row_to_string, snapshot_lines,
};
use fleet_transport::{HostKeyDecision, PtySize};
use fleet_vt::{CellWidth, CursorStyle, RenderSnapshot};

use crate::atlas::GlyphAtlas;
use crate::layout::{
    BOTTOM_BAR_HEIGHT, FILMSTRIP_ROW_H, FrameLayout, PaneLayout, Rect, compute_layout,
    effective_grid_limits, grid_cell_content_size,
};
use crate::login_dialog::{LoginAction, LoginDialog};
use crate::renderer::DrawList;
use crate::theme::{Theme, ThemeKind};
use crate::{FleetApp, HudAction, HudButton, InputFocus};

const FONT_SM: f32 = 11.5;
const FONT_MD: f32 = 12.5;
const FONT_LG: f32 = 14.5;
const R_CTRL: f32 = 6.0;
const R_CARD: f32 = 10.0;

struct ModalButton {
    label: &'static str,
    bg: [f32; 4],
    fg: [f32; 4],
    border: bool,
    /// Drawn dimmed, because it does not react yet.
    blocked: bool,
}

impl FleetApp {
    fn resize_sessions_to(
        &mut self,
        ids: &[SessionId],
        content_w: f32,
        content_h: f32,
        cw: f32,
        ch: f32,
    ) -> bool {
        let cols = (content_w / cw).floor().max(8.0) as u16;
        let rows = (content_h / ch).floor().max(2.0) as u16;
        let sz = PtySize {
            cols,
            rows,
            pixel_width: content_w as u16,
            pixel_height: content_h as u16,
        };
        let mut changed = false;
        for &sid in ids {
            if self.last_pane_dims.get(&sid).copied() != Some((cols, rows)) {
                self.last_pane_dims.insert(sid, (cols, rows));
                if self.selection.map(|s| s.session_id) == Some(sid) {
                    self.selection = None;
                }
                self.fleet.resize_session(sid, sz, cw as u32, ch as u32);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn build_frame(&mut self) {
        let Some(renderer) = &self.renderer else {
            return;
        };
        let (w, h) = renderer.size();
        let cw = self.atlas.cell_width.max(1.0);
        let ch = self.atlas.cell_height.max(1.0);

        let (eff_cols, eff_rows) = effective_grid_limits(
            w,
            h,
            cw,
            ch,
            self.max_cols,
            self.max_rows,
            self.explicit_cols,
            self.explicit_rows,
        );
        if (eff_cols, eff_rows) != (self.eff_cols, self.eff_rows) {
            self.eff_cols = eff_cols;
            self.eff_rows = eff_rows;
            if matches!(self.fleet.view_mode, ViewMode::Grid | ViewMode::Merge)
                && self.fleet.zoomed.is_none()
            {
                self.sync_page_to_focused();
            }
        }

        let ids: Vec<SessionId> = self.fleet.sessions.iter().map(|s| s.id).collect();
        let show_bottom_bar = self.input_focus == InputFocus::SearchBar;

        // Cap Merge layout at 2×2 per page to match its stable 2×2 PTY dimensions so >4 groups
        // paginate cleanly instead of clipping the prompt at the bottom of smaller cells.
        let (layout_cols, layout_rows) = if self.fleet.view_mode == ViewMode::Merge {
            (eff_cols.clamp(1, 2), eff_rows.clamp(1, 2))
        } else {
            (eff_cols, eff_rows)
        };

        // In Merge view (when not zoomed), resize all PTYs to the stable 2×2 cell geometry *before*
        // grouping so equivalence classes compare the actual 2×2 viewport and merging/splitting
        // never triggers SIGWINCH reflow storms.
        let mut any_resized = false;
        if self.fleet.view_mode == ViewMode::Merge && self.fleet.zoomed.is_none() {
            let (mw, mh) = grid_cell_content_size(w, h, layout_cols, layout_rows, show_bottom_bar);
            if self.resize_sessions_to(&ids, mw, mh, cw, ch) {
                any_resized = true;
                self.merge_dirty = true;
            }
        }

        // In Merge view, group all connected, non-scrolled sessions with identical normalized output
        // into equivalence classes (largest cluster first), keeping disconnected/scrolled hosts standalone.
        // Debounce merging while hosts are actively streaming (<300ms since last byte), but always
        // rebuild immediately if a merged member disconnects/scrolls back, and at least every 2.5s so
        // a single chatty host (`tail -f` / `btop`) can never freeze grouping or hide outliers.
        let mut pre_snaps: HashMap<SessionId, RenderSnapshot> = HashMap::new();
        let display_ids: Vec<SessionId> =
            if self.fleet.view_mode == ViewMode::Merge && self.fleet.zoomed.is_none() {
                let active_set: BTreeSet<SessionId> = ids.iter().copied().collect();
                let membership_changed = self.merged_group_order.is_empty()
                    || self
                        .merged_groups
                        .values()
                        .flatten()
                        .copied()
                        .collect::<BTreeSet<_>>()
                        != active_set;
                let any_merged_member_invalid = self.merged_groups.values().any(|members| {
                    members.len() > 1
                        && members.iter().any(|&sid| {
                            self.fleet.session(sid).is_none_or(|s| {
                                !s.connection_state().is_connected() || s.is_scrolled_back()
                            })
                        })
                });
                let merge_sig = (
                    self.fleet.output_version(),
                    self.fleet.focused,
                    self.fleet.normalize_diff,
                );
                let data_changed = merge_sig != self.last_merge_sig;
                let any_recent_output = data_changed
                    && self.fleet.sessions.iter().any(|s| {
                        s.last_output_at().elapsed() < std::time::Duration::from_millis(300)
                    });
                let max_debounce_elapsed = data_changed
                    && self.merge_last_rebuilt.elapsed() >= std::time::Duration::from_millis(2500);

                if self.merge_dirty
                    || membership_changed
                    || any_merged_member_invalid
                    || (data_changed && (!any_recent_output || max_debounce_elapsed))
                {
                    self.merged_groups.clear();
                    self.merged_group_order.clear();
                    let mut groupable_ids = Vec::new();
                    let mut standalone_ids = Vec::new();
                    for s in &self.fleet.sessions {
                        if s.connection_state().is_connected()
                            && !s.is_scrolled_back()
                            && let Some(snap) = s.snapshot()
                        {
                            pre_snaps.insert(s.id, snap);
                            groupable_ids.push(s.id);
                        } else {
                            standalone_ids.push(s.id);
                        }
                    }
                    let lines_input: Vec<PaneLines<'_>> = groupable_ids
                        .iter()
                        .filter_map(|&sid| {
                            let s = self.fleet.session(sid)?;
                            let snap = pre_snaps.get(&sid)?;
                            Some(PaneLines {
                                session_id: sid,
                                alias: s.host.alias.as_str(),
                                hostname: s.host.hostname.as_str(),
                                lines: snapshot_lines(snap),
                            })
                        })
                        .collect();
                    let groups = group_identical_panes(
                        &lines_input,
                        self.fleet.focused,
                        self.fleet.normalize_diff,
                    );
                    let mut reps = Vec::with_capacity(groups.len() + standalone_ids.len());
                    for g in groups {
                        reps.push(g.representative);
                        self.merged_groups.insert(g.representative, g.members);
                    }
                    for sid in standalone_ids {
                        reps.push(sid);
                        self.merged_groups.insert(sid, vec![sid]);
                    }
                    self.merged_group_order = reps;
                    self.merge_dirty = false;
                    self.merge_last_rebuilt = std::time::Instant::now();
                    self.last_merge_sig = merge_sig;
                    if std::mem::take(&mut self.sync_page_after_merge) {
                        self.sync_page_to_focused();
                    }
                }
                self.merged_group_order.clone()
            } else {
                self.merged_groups.clear();
                self.merged_group_order.clear();
                ids.clone()
            };

        let layout = compute_layout(
            w,
            h,
            self.fleet.view_mode,
            &display_ids,
            self.fleet.focused,
            self.fleet.zoomed,
            layout_cols,
            layout_rows,
            self.grid_page,
            show_bottom_bar,
        );
        if matches!(self.fleet.view_mode, ViewMode::Grid | ViewMode::Merge)
            && self.fleet.zoomed.is_none()
        {
            self.grid_page = layout.current_page;
        }

        // Sync terminal dimensions synchronously for non-Merge modes (and zoomed Merge).
        if !(self.fleet.view_mode == ViewMode::Merge && self.fleet.zoomed.is_none()) {
            if self.fleet.zoomed.is_none() {
                if let Some(primary) = layout.panes.first() {
                    any_resized |=
                        self.resize_sessions_to(&ids, primary.content.w, primary.content.h, cw, ch);
                }
            } else {
                for pane in &layout.panes {
                    any_resized |= self.resize_sessions_to(
                        &[pane.session_id],
                        pane.content.w,
                        pane.content.h,
                        cw,
                        ch,
                    );
                }
            }
            if any_resized {
                pre_snaps.clear();
            }
        }

        // Snapshot visible panes once (reusing Merge pre-snapshots when dimensions didn't change)
        let pane_snaps: Vec<(PaneLayout, Option<RenderSnapshot>)> = layout
            .panes
            .iter()
            .map(|&pane| {
                let snap = pre_snaps.remove(&pane.session_id).or_else(|| {
                    self.fleet
                        .session(pane.session_id)
                        .and_then(|s| s.snapshot())
                });
                (pane, snap)
            })
            .collect();

        // Unified fleet-wide viewport diff across connected, non-scrolled sessions (up to 64)
        let mut diff: Arc<ViewportDiff> = Arc::default();
        // Where to find a session in `diff.per_pane`.
        let mut diff_pos: HashMap<SessionId, usize> = HashMap::new();
        self.visible_outlier_ids.clear();
        self.pane_diff_counts.clear();

        if self.inline_diff && self.fleet.sessions.len() > 1 && self.fleet.zoomed.is_none() {
            let visible_snaps: HashMap<SessionId, &RenderSnapshot> = pane_snaps
                .iter()
                .filter_map(|(p, s)| s.as_ref().map(|sn| (p.session_id, sn)))
                .collect();
            let mut diff_ids = Vec::new();

            // Prioritize visible panes first so later grid pages always participate in the 64-pane diff cap
            let mut seen_diff = std::collections::HashSet::new();
            for (pane, _) in &pane_snaps {
                if diff_ids.len() >= 64 {
                    break;
                }
                if let Some(s) = self.fleet.session(pane.session_id)
                    && s.connection_state().is_connected()
                    && !s.is_scrolled_back()
                    && visible_snaps.contains_key(&s.id)
                    && seen_diff.insert(s.id)
                {
                    diff_ids.push(s.id);
                }
            }
            for s in &self.fleet.sessions {
                if diff_ids.len() >= 64 {
                    break;
                }
                if !seen_diff.insert(s.id)
                    || !s.connection_state().is_connected()
                    || s.is_scrolled_back()
                {
                    continue;
                }
                diff_ids.push(s.id);
            }

            if diff_ids.len() > 1 {
                diff = self.differ.update(&self.fleet, &diff_ids, &visible_snaps);
                self.visible_outlier_ids = diff.outlier_ids.clone();
                for (i, (&sid, pd)) in diff_ids.iter().zip(&diff.per_pane).enumerate() {
                    if pd.diff_row_count > 0 {
                        self.pane_diff_counts.insert(sid, pd.diff_row_count);
                    }
                    diff_pos.insert(sid, i);
                }
            }
        }

        self.update_window_title();

        let targets = self.fleet.target_session_ids();
        let modal_open = self.is_modal_open();
        let hover_delta = if self.theme.kind == ThemeKind::TokyoDark {
            0.08
        } else {
            -0.07
        };

        self.draw_list.clear();
        self.hud_buttons.clear();
        self.host_key_buttons.clear();
        self.login_buttons.clear();
        self.launcher_row_hits.clear();
        self.launcher_modal_rect = None;

        self.draw_hud(&layout, w, &targets, &diff, modal_open, hover_delta);
        if let Some(strip) = layout.filmstrip {
            self.draw_filmstrip(strip, &targets, modal_open, hover_delta);
        }
        if self.fleet.sessions.is_empty() {
            self.draw_empty_state(w, h);
        }
        let empty_diff = PaneDiff {
            diff_row_count: 0,
            row_spans: Vec::new(),
        };
        for (pane, snap_opt) in &pane_snaps {
            let pdiff = diff_pos
                .get(&pane.session_id)
                .and_then(|&i| diff.per_pane.get(i))
                .unwrap_or(&empty_diff);
            self.draw_pane(
                *pane,
                snap_opt.as_ref(),
                pdiff,
                &targets,
                diff.any_diff_rows,
                diff.any_tie_fallback,
                cw,
                ch,
            );
        }
        if let Some(bottom_bar) = layout.bottom_bar {
            self.draw_search_bar(bottom_bar, w, modal_open, hover_delta);
        }
        if !modal_open {
            self.draw_floating_toast(w, h, layout.bottom_bar.is_some());
        }
        self.draw_modals(w, h, hover_delta);

        self.last_layout = Some(layout);
    }

    fn draw_hud(
        &mut self,
        layout: &FrameLayout,
        w: f32,
        targets: &[SessionId],
        vp_diff: &ViewportDiff,
        modal_open: bool,
        hover_delta: f32,
    ) {
        let t = self.theme;
        let scope_color = self.scope_accent();
        let (mx, my) = self.cursor_pos;

        self.draw_list.rect(layout.hud, t.bar_bg);
        self.draw_list.rect(
            Rect {
                x: 0.0,
                y: layout.hud.h - 2.0,
                w,
                h: 2.0,
            },
            scope_color,
        );

        let mut pill_x = 10.0f32;

        // Grid | Focus | Merge segmented control (22 px height, R_CTRL radius)
        if self.fleet.sessions.len() > 1 {
            let grid_w = self.atlas.measure_text("Grid", true, true, FONT_MD) + 20.0;
            let focus_w = self.atlas.measure_text("Focus", true, true, FONT_MD) + 20.0;
            let merge_w = self.atlas.measure_text("Merge", true, true, FONT_MD) + 20.0;
            let seg_bg = Rect {
                x: pill_x,
                y: 6.0,
                w: grid_w + focus_w + merge_w + 6.0,
                h: 22.0,
            };
            self.draw_list.rounded_rect(seg_bg, R_CTRL, t.pill_bg);
            let mut tx = pill_x + 2.0;
            for (label, mode, tw) in [
                ("Grid", ViewMode::Grid, grid_w),
                ("Focus", ViewMode::FocusFilmstrip, focus_w),
                ("Merge", ViewMode::Merge, merge_w),
            ] {
                let r = Rect {
                    x: tx,
                    y: 8.0,
                    w: tw,
                    h: 18.0,
                };
                let active = self.fleet.view_mode == mode;
                let hovered = !modal_open && r.contains(mx, my);
                if active {
                    self.draw_list.rounded_rect(r, 4.0, t.pill_active_bg);
                } else if hovered {
                    self.draw_list
                        .rounded_rect(r, 4.0, brighten(t.pill_bg, hover_delta));
                }
                let text_w = self.atlas.measure_text(label, active, true, FONT_MD);
                let text_x = r.x + ((r.w - text_w) * 0.5).max(4.0);
                self.draw_list.ui_text(
                    &mut self.atlas,
                    text_x,
                    r.y + 1.0,
                    r.x + r.w - 2.0,
                    label,
                    if active {
                        t.pill_active_fg
                    } else {
                        t.text_secondary
                    },
                    active,
                    FONT_MD,
                );
                self.hud_buttons.push(HudButton {
                    rect: r,
                    action: HudAction::SetView(mode),
                });
                tx += tw + 1.0;
            }
            pill_x = seg_bg.x + seg_bg.w + 10.0;
        }

        // Right-aligned Broadcast Scope pill (calm sentence case)
        let total = self.fleet.sessions.len();
        let mut visible_ids: BTreeSet<SessionId> = BTreeSet::new();
        for p in &layout.panes {
            visible_ids.insert(p.session_id);
            if let Some(members) = self.merged_groups.get(&p.session_id) {
                for &m in members {
                    visible_ids.insert(m);
                }
            }
        }
        let off_screen = targets
            .iter()
            .filter(|id| !visible_ids.contains(id))
            .count();
        let off_note = if off_screen > 0 {
            format!(" · {off_screen} off-screen")
        } else {
            String::new()
        };
        let pill_text = if total == 0 {
            "No sessions".to_string()
        } else {
            match &self.fleet.scope {
                BroadcastScope::Single => {
                    let host = self
                        .fleet
                        .focused
                        .and_then(|id| self.fleet.session(id))
                        .map(|s| s.host.alias.as_str())
                        .unwrap_or("-");
                    format!("Single · {host}")
                }
                BroadcastScope::Subset(_) => {
                    format!("Subset · {} of {total}{off_note}", targets.len())
                }
                BroadcastScope::All => {
                    format!("Broadcasting · all {total}{off_note}")
                }
            }
        };
        let raw_pill_w = self.atlas.measure_text(&pill_text, true, true, FONT_MD) + 22.0;
        let max_pill_w = (w - pill_x - 20.0).max(60.0);
        let pill_w = raw_pill_w.min(max_pill_w);
        let pill_rect = Rect {
            x: (w - pill_w - 10.0).max(pill_x + 10.0),
            y: 6.0,
            w: pill_w,
            h: 22.0,
        };
        let left_limit_x = (pill_rect.x - 10.0).max(pill_x);

        // Left action pills (alerts first so narrow windows keep Auth/Fail/Disc visible)
        let failed_count = self
            .fleet
            .sessions
            .iter()
            .filter(|s| matches!(s.last_exit_code(), Some(c) if c != 0))
            .count();
        let disc_count = self
            .fleet
            .sessions
            .iter()
            .filter(|s| matches!(s.connection_state(), ConnectionState::Disconnected(_)))
            .count();
        let waiting_count = self
            .fleet
            .sessions
            .iter()
            .filter(|s| matches!(s.connection_state(), ConnectionState::WaitingForInput))
            .count();

        let mut hud_pills: Vec<(String, [f32; 4], [f32; 4], HudAction)> = Vec::new();
        if self.fleet.zoomed.is_some() {
            hud_pills.push((
                "Zoomed ×".to_string(),
                t.pill_active_bg,
                t.pill_active_fg,
                HudAction::Unzoom,
            ));
        }
        if waiting_count > 0 {
            hud_pills.push((
                format!("{waiting_count} auth"),
                t.status_waiting,
                t.badge_fg,
                HudAction::Filter(TargetFilter::Waiting),
            ));
        }
        if failed_count > 0 {
            hud_pills.push((
                format!("{failed_count} failed"),
                t.badge_err_bg,
                t.badge_fg,
                HudAction::Filter(TargetFilter::Failed),
            ));
        }
        if disc_count > 0 {
            hud_pills.push((
                format!("{disc_count} disconnected"),
                t.badge_err_bg,
                t.badge_fg,
                HudAction::Filter(TargetFilter::Disconnected),
            ));
        }
        if total > 1 {
            hud_pills.push((
                "Diff".to_string(),
                if self.inline_diff {
                    t.diff_badge_bg
                } else {
                    t.pill_bg
                },
                if self.inline_diff {
                    t.badge_fg
                } else {
                    t.text_secondary
                },
                HudAction::ToggleInlineDiff,
            ));
            let outlier_count = vp_diff.outlier_ids.len();
            if outlier_count > 0 {
                let lbl = if outlier_count == 1 {
                    "1 outlier".to_string()
                } else {
                    format!("{outlier_count} outliers")
                };
                hud_pills.push((
                    lbl,
                    t.pill_bg,
                    t.text_primary,
                    HudAction::Filter(TargetFilter::Outliers),
                ));
            }
        }

        for (label, bg, fg, action) in hud_pills {
            let pw = self.atlas.measure_text(&label, true, true, FONT_MD) + 18.0;
            if pill_x + pw <= left_limit_x {
                let r = Rect {
                    x: pill_x,
                    y: 6.0,
                    w: pw,
                    h: 22.0,
                };
                self.draw_hud_button(
                    r,
                    R_CTRL,
                    &label,
                    bg,
                    fg,
                    2.5,
                    FONT_MD,
                    action,
                    modal_open,
                    hover_delta,
                );
                pill_x += pw + 6.0;
            }
        }

        // Honest indicator when diffs exist across panes but no row has a majority/plurality
        if total > 1
            && self.inline_diff
            && vp_diff.outlier_ids.is_empty()
            && vp_diff.any_diff_rows
            && vp_diff.any_tie_fallback
        {
            let lbl = "No majority";
            let pw = self.atlas.measure_text(lbl, false, true, FONT_SM) + 16.0;
            if pill_x + pw <= left_limit_x {
                let r = Rect {
                    x: pill_x,
                    y: 6.0,
                    w: pw,
                    h: 22.0,
                };
                self.draw_list.rounded_rect(r, R_CTRL, t.pill_bg);
                let tw = self.atlas.measure_text(lbl, false, true, FONT_SM);
                let tx = r.x + ((r.w - tw) * 0.5).max(4.0);
                self.draw_list.ui_text(
                    &mut self.atlas,
                    tx,
                    r.y + 3.5,
                    r.x + r.w,
                    lbl,
                    t.text_muted,
                    false,
                    FONT_SM,
                );
                pill_x += pw + 6.0;
            }
        }

        // Clickable `< Page X of Y >` pagination controls
        if layout.total_pages > 1 {
            let pg = format!("Page {}/{}", layout.current_page + 1, layout.total_pages);
            let pg_w = self.atlas.measure_text(&pg, true, true, FONT_SM) + 10.0;
            let btn_w = 22.0;
            let total_pg_w = btn_w + 4.0 + pg_w + 4.0 + btn_w;
            if pill_x + total_pg_w <= left_limit_x {
                let prev_r = Rect {
                    x: pill_x,
                    y: 6.0,
                    w: btn_w,
                    h: 22.0,
                };
                self.draw_hud_button(
                    prev_r,
                    R_CTRL,
                    "‹",
                    t.pill_bg,
                    t.text_primary,
                    2.0,
                    FONT_MD,
                    HudAction::PrevPage,
                    modal_open,
                    hover_delta,
                );
                pill_x += btn_w + 4.0;

                self.draw_list.ui_text(
                    &mut self.atlas,
                    pill_x + 4.0,
                    9.5,
                    left_limit_x,
                    &pg,
                    t.text_muted,
                    true,
                    FONT_SM,
                );
                pill_x += pg_w + 4.0;

                let next_r = Rect {
                    x: pill_x,
                    y: 6.0,
                    w: btn_w,
                    h: 22.0,
                };
                self.draw_hud_button(
                    next_r,
                    R_CTRL,
                    "›",
                    t.pill_bg,
                    t.text_primary,
                    2.0,
                    FONT_MD,
                    HudAction::NextPage,
                    modal_open,
                    hover_delta,
                );
            }
        }

        self.draw_hud_button(
            pill_rect,
            R_CTRL,
            &pill_text,
            scope_color,
            t.scope_pill_fg,
            2.5,
            FONT_MD,
            HudAction::CycleScope,
            modal_open,
            hover_delta,
        );
    }

    fn draw_floating_toast(&mut self, w: f32, h: f32, has_bottom_bar: bool) {
        let Some((_, msg)) = self.status_toast.clone() else {
            return;
        };
        let t = self.theme;
        let pad_x = 14.0;
        let max_w = (w - 40.0).max(120.0);
        let tw = (self.atlas.measure_text(&msg, false, true, FONT_MD) + pad_x * 2.0).min(max_w);
        let bottom_offset = if has_bottom_bar {
            BOTTOM_BAR_HEIGHT + 38.0
        } else {
            42.0
        };
        let tr = Rect {
            x: (w - tw) * 0.5,
            y: (h - bottom_offset).max(48.0),
            w: tw,
            h: 28.0,
        };
        self.draw_list.rounded_rect(
            Rect {
                x: tr.x + 2.0,
                y: tr.y + 4.0,
                w: tr.w,
                h: tr.h,
            },
            R_CARD,
            t.modal_shadow,
        );
        self.draw_list.rounded_rect(tr, R_CARD, t.modal_bg);
        self.draw_list
            .rounded_border(tr, R_CARD, 1.2, t.border_focused);
        self.draw_list.ui_text_ellipsis(
            &mut self.atlas,
            tr.x + pad_x,
            tr.y + 5.5,
            tr.x + tr.w - pad_x + 1.0,
            &msg,
            t.text_primary,
            false,
            FONT_MD,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_hud_button(
        &mut self,
        rect: Rect,
        radius: f32,
        label: &str,
        bg: [f32; 4],
        fg: [f32; 4],
        pad_y: f32,
        font_size: f32,
        action: HudAction,
        modal_open: bool,
        hover_delta: f32,
    ) {
        let (mx, my) = self.cursor_pos;
        let fill = if !modal_open && rect.contains(mx, my) {
            brighten(bg, hover_delta)
        } else {
            bg
        };
        self.draw_list.rounded_rect(rect, radius, fill);
        let text_w = self.atlas.measure_text(label, true, true, font_size);
        let text_x = rect.x + ((rect.w - text_w) * 0.5).max(4.0);
        self.draw_list.ui_text(
            &mut self.atlas,
            text_x,
            rect.y + pad_y,
            rect.x + rect.w,
            label,
            fg,
            true,
            font_size,
        );
        self.hud_buttons.push(HudButton { rect, action });
    }

    fn draw_filmstrip(
        &mut self,
        strip: Rect,
        targets: &[SessionId],
        modal_open: bool,
        hover_delta: f32,
    ) {
        let t = self.theme;
        let scope_color = self.scope_accent();
        let (mx, my) = self.cursor_pos;

        self.draw_list.rounded_rect(strip, R_CARD, t.pane_bg);
        self.draw_list
            .rounded_border(strip, R_CARD, 1.0, t.border_subtle);

        let row_h = FILMSTRIP_ROW_H;
        let visible_rows = ((strip.h - 12.0) / row_h).floor().max(1.0) as usize;
        let total_sessions = self.fleet.sessions.len();
        let max_scroll = total_sessions.saturating_sub(visible_rows);

        if self.fleet.focused != self.last_filmstrip_focused {
            self.last_filmstrip_focused = self.fleet.focused;
            if let Some(fid) = self.fleet.focused
                && let Some(fpos) = self.fleet.sessions.iter().position(|s| s.id == fid)
            {
                if fpos < self.filmstrip_scroll {
                    self.filmstrip_scroll = fpos;
                } else if fpos >= self.filmstrip_scroll + visible_rows {
                    self.filmstrip_scroll = fpos + 1 - visible_rows;
                }
            }
        }
        self.filmstrip_scroll = self.filmstrip_scroll.min(max_scroll);

        for (vis_i, session) in self
            .fleet
            .sessions
            .iter()
            .skip(self.filmstrip_scroll)
            .take(visible_rows)
            .enumerate()
        {
            let y = strip.y + 6.0 + vis_i as f32 * row_h;
            if y + row_h > strip.y + strip.h {
                break;
            }
            let row_rect = Rect {
                x: strip.x + 6.0,
                y,
                w: strip.w - 14.0,
                h: row_h - 4.0,
            };
            let is_focused = self.fleet.focused == Some(session.id);
            let is_targeted = targets.contains(&session.id);
            let is_hovered = !modal_open && row_rect.contains(mx, my);
            if is_focused || is_hovered {
                let bg = if is_focused {
                    t.header_focused_bg
                } else {
                    brighten(t.header_bg, hover_delta)
                };
                self.draw_list.rounded_rect(row_rect, R_CTRL, bg);
            }
            if is_targeted && matches!(self.fleet.scope, BroadcastScope::Subset(_)) {
                self.draw_list.rounded_rect(
                    Rect {
                        x: row_rect.x,
                        y: row_rect.y + 5.0,
                        w: 3.0,
                        h: row_rect.h - 10.0,
                    },
                    1.5,
                    scope_color,
                );
            }

            let conn_state = session.connection_state();
            let dot_color = quiet_status_color(&t, &conn_state);
            self.draw_list
                .circle(strip.x + 17.0, y + 13.0, 7.0, dot_color);

            // Right-aligned exit code & ΔN badges on line 1
            let mut right_x = row_rect.x + row_rect.w - 4.0;
            if let Some(ec) = session.last_exit_code() {
                let ec_str = format!("{ec}");
                let ec_w = self.atlas.measure_text(&ec_str, true, true, FONT_SM);
                right_x -= ec_w;
                let ec_col = if ec == 0 {
                    t.status_idle
                } else {
                    t.status_disconnected
                };
                self.draw_list.ui_text(
                    &mut self.atlas,
                    right_x,
                    y + 5.0,
                    row_rect.x + row_rect.w,
                    &ec_str,
                    ec_col,
                    true,
                    FONT_SM,
                );
                right_x -= 6.0;
            }
            if let Some(&dc) = self.pane_diff_counts.get(&session.id) {
                let d_str = format!("Δ{dc}");
                let dw = self.atlas.measure_text(&d_str, true, true, FONT_SM) + 10.0;
                right_x -= dw;
                let dr = Rect {
                    x: right_x,
                    y: y + 4.0,
                    w: dw,
                    h: 18.0,
                };
                let mut bg = t.diff_badge_bg;
                let mut fg = t.badge_fg;
                if self.fleet.scope != BroadcastScope::All && !is_targeted && !is_focused {
                    bg[3] *= 0.50;
                    fg[3] *= 0.50;
                }
                self.draw_list.rounded_rect(dr, R_CTRL, bg);
                let tw = self.atlas.measure_text(&d_str, true, true, FONT_SM);
                let tx = dr.x + ((dr.w - tw) * 0.5).max(3.0);
                self.draw_list.ui_text(
                    &mut self.atlas,
                    tx,
                    dr.y + 1.5,
                    dr.x + dr.w,
                    &d_str,
                    fg,
                    true,
                    FONT_SM,
                );
                right_x -= 4.0;
            }

            let mut alias_col = if is_focused {
                t.text_primary
            } else {
                t.text_secondary
            };
            if self.fleet.scope != BroadcastScope::All && !is_targeted && !is_focused {
                alias_col[3] *= 0.60;
            }
            // Line 1: monospace hostname
            self.draw_list.text_ellipsis(
                &mut self.atlas,
                strip.x + 28.0,
                y + 5.0,
                right_x.max(strip.x + 48.0),
                &session.host.alias,
                alias_col,
                is_focused,
                FONT_MD,
            );

            // Line 2: last non-empty terminal line preview (muted monospace)
            let preview = session
                .snapshot()
                .and_then(|snap| {
                    snap.rows_data
                        .iter()
                        .rev()
                        .map(|r| row_to_string(r).trim().to_string())
                        .find(|l| !l.is_empty())
                })
                .unwrap_or_else(|| conn_state.label().to_string());
            let mut prev_col = t.text_muted;
            prev_col[3] *= if self.fleet.scope != BroadcastScope::All && !is_targeted && !is_focused
            {
                0.50
            } else {
                0.82
            };
            self.draw_list.text_ellipsis(
                &mut self.atlas,
                strip.x + 28.0,
                y + 23.0,
                row_rect.x + row_rect.w - 6.0,
                &preview,
                prev_col,
                false,
                FONT_SM,
            );
        }

        if total_sessions > visible_rows {
            let track_h = (strip.h - 12.0).max(16.0);
            let thumb_h =
                ((visible_rows as f32 / total_sessions as f32) * track_h).clamp(20.0, track_h);
            let frac = self.filmstrip_scroll as f32 / max_scroll.max(1) as f32;
            let thumb_y = strip.y + 6.0 + frac * (track_h - thumb_h);
            let mut tc = t.text_muted;
            tc[3] = 0.55;
            self.draw_list.rounded_rect(
                Rect {
                    x: strip.x + strip.w - 6.0,
                    y: thumb_y,
                    w: 4.0,
                    h: thumb_h,
                },
                2.0,
                tc,
            );
        }
    }

    fn draw_empty_state(&mut self, w: f32, h: f32) {
        let t = self.theme;
        let card = centered_rect(w, h, 520.0, 114.0);
        self.draw_list.rounded_rect(card, R_CARD, t.pane_bg);
        self.draw_list
            .rounded_border(card, R_CARD, 1.2, t.border_subtle);
        self.draw_list.ui_text(
            &mut self.atlas,
            card.x + 24.0,
            card.y + 22.0,
            card.x + card.w - 24.0,
            "No active sessions",
            t.text_primary,
            true,
            FONT_LG,
        );
        self.draw_list.ui_text(
            &mut self.atlas,
            card.x + 24.0,
            card.y + 52.0,
            card.x + card.w - 24.0,
            "Press Ctrl+Shift+K and type a host name to open an SSH shell.",
            t.text_secondary,
            false,
            FONT_MD,
        );
        self.draw_list.ui_text(
            &mut self.atlas,
            card.x + 24.0,
            card.y + 76.0,
            card.x + card.w - 24.0,
            "Press F1 or Ctrl+Shift+? anytime for keyboard shortcuts.",
            t.text_muted,
            false,
            FONT_SM,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_pane(
        &mut self,
        pane: PaneLayout,
        snap_opt: Option<&RenderSnapshot>,
        pdiff: &PaneDiff,
        targets: &[SessionId],
        any_diff_rows: bool,
        any_tie_fallback: bool,
        cw: f32,
        ch: f32,
    ) {
        let Some(session) = self.fleet.session(pane.session_id) else {
            return;
        };
        let t = self.theme;
        let scope_color = self.scope_accent();
        let group_members: Vec<SessionId> = self
            .merged_groups
            .get(&pane.session_id)
            .filter(|m| m.len() > 1)
            .cloned()
            .unwrap_or_default();
        let is_merged = group_members.len() > 1;
        let is_focused = if is_merged {
            self.fleet
                .focused
                .is_some_and(|f| group_members.contains(&f))
        } else {
            self.fleet.focused == Some(pane.session_id)
        };
        let targeted_in_group = if is_merged {
            group_members
                .iter()
                .filter(|id| targets.contains(id))
                .count()
        } else {
            usize::from(targets.contains(&pane.session_id))
        };
        let is_targeted = targeted_in_group > 0;
        let dimmed = self.fleet.scope != BroadcastScope::All && !is_targeted;
        let conn_state = session.connection_state();
        let last_exit = session.last_exit_code();
        let sb = session.scrollbar();
        let alias = session.host.alias.clone();
        let scrolled_lines = sb.total.saturating_sub(sb.offset + sb.len);

        // Subtle stacked-card shadow underneath merged groups
        if is_merged {
            self.draw_list.rounded_rect(
                Rect {
                    x: pane.outer.x + 4.0,
                    y: pane.outer.y + 3.0,
                    w: (pane.outer.w - 8.0).max(1.0),
                    h: pane.outer.h,
                },
                R_CARD,
                t.header_divider,
            );
        }

        // Pane card
        self.draw_list.rounded_rect(pane.outer, R_CARD, t.pane_bg);

        // Extend edge-cell backgrounds into pane padding (window-padding-color = extend)
        if let Some(snap) = snap_opt {
            self.extend_pane_edge_backgrounds(pane, snap, cw, ch);
        }

        // Pane header chrome
        let header_bg = if is_focused {
            t.header_focused_bg
        } else {
            t.header_bg
        };
        self.draw_list.rounded_rect(pane.header, R_CARD, header_bg);
        self.draw_list.rect(
            Rect {
                x: pane.header.x,
                y: pane.header.y + pane.header.h - R_CARD,
                w: pane.header.w,
                h: R_CARD,
            },
            header_bg,
        );
        self.draw_list.rect(
            Rect {
                x: pane.header.x + 1.0,
                y: pane.header.y + pane.header.h - 1.0,
                w: pane.header.w - 2.0,
                h: 1.0,
            },
            t.header_divider,
        );

        // Single focused accent: only add left scope stripe in Subset mode when focused+targeted
        let has_header_stripe =
            is_focused && is_targeted && matches!(self.fleet.scope, BroadcastScope::Subset(_));
        if has_header_stripe {
            self.draw_list.rounded_rect(
                Rect {
                    x: pane.header.x + 5.0,
                    y: pane.header.y + 5.0,
                    w: 3.0,
                    h: (pane.header.h - 10.0).max(4.0),
                },
                1.5,
                scope_color,
            );
        }
        let dot_x = pane.header.x + if has_header_stripe { 17.0 } else { 14.0 };
        let mut dot_col = quiet_status_color(&t, &conn_state);
        if dimmed {
            dot_col[3] *= 0.60;
        }
        self.draw_list
            .circle(dot_x, pane.header.y + pane.header.h * 0.5, 7.0, dot_col);

        // Right-aligned header badges (dimmed on non-targeted panes)
        let badge_alpha = if dimmed { 0.50 } else { 1.0 };
        let mut right_badge_x = pane.header.x + pane.header.w - 8.0;
        if let Some(ec) = last_exit {
            let mut bg = if ec == 0 {
                t.badge_ok_bg
            } else {
                t.badge_err_bg
            };
            let mut fg = t.badge_fg;
            bg[3] *= badge_alpha;
            fg[3] *= badge_alpha;
            let label = format!("{ec}");
            let bw = (self.atlas.measure_text(&label, true, true, FONT_SM) + 12.0).max(24.0);
            right_badge_x =
                self.draw_header_badge(right_badge_x, pane.header.y, bw, &label, bg, fg);
        }
        if pdiff.diff_row_count > 0 {
            let mut bg = t.diff_badge_bg;
            let mut fg = t.badge_fg;
            bg[3] *= badge_alpha;
            fg[3] *= badge_alpha;
            let label = format!("Δ{}", pdiff.diff_row_count);
            let bw = self.atlas.measure_text(&label, true, true, FONT_SM) + 12.0;
            right_badge_x =
                self.draw_header_badge(right_badge_x, pane.header.y, bw, &label, bg, fg);
        } else if any_tie_fallback
            && any_diff_rows
            && is_focused
            && conn_state.is_connected()
            && scrolled_lines == 0
        {
            let bw = self.atlas.measure_text("Ref", true, true, FONT_SM) + 12.0;
            right_badge_x = self.draw_header_badge(
                right_badge_x,
                pane.header.y,
                bw,
                "Ref",
                t.pill_active_bg,
                t.pill_active_fg,
            );
        }
        if scrolled_lines > 0 {
            let mut bg = t.pill_active_bg;
            let mut fg = t.pill_active_fg;
            bg[3] *= badge_alpha;
            fg[3] *= badge_alpha;
            let label = format!("↑{scrolled_lines}");
            let bw = self.atlas.measure_text(&label, true, true, FONT_SM) + 12.0;
            right_badge_x =
                self.draw_header_badge(right_badge_x, pane.header.y, bw, &label, bg, fg);
        }

        // Omit `· Idle` AND `· Streaming` text so header never flickers under btop / tail -f
        let mut title_x = dot_x + 11.0;
        let mut title = if is_merged {
            let count_lbl = if self.fleet.scope != BroadcastScope::All
                && targeted_in_group > 0
                && targeted_in_group < group_members.len()
            {
                format!("{targeted_in_group}/{}", group_members.len())
            } else {
                format!("×{}", group_members.len())
            };
            let bw = self.atlas.measure_text(&count_lbl, true, true, FONT_SM) + 12.0;
            let mut bg = if is_targeted {
                t.pill_active_bg
            } else {
                t.pill_bg
            };
            let mut fg = if is_targeted {
                t.pill_active_fg
            } else {
                t.text_secondary
            };
            bg[3] *= badge_alpha;
            fg[3] *= badge_alpha;
            let br = Rect {
                x: title_x,
                y: pane.header.y + 5.0,
                w: bw,
                h: 18.0,
            };
            self.draw_list.rounded_rect(br, 5.0, bg);
            let tw = self.atlas.measure_text(&count_lbl, true, true, FONT_SM);
            self.draw_list.ui_text(
                &mut self.atlas,
                br.x + ((br.w - tw) * 0.5).max(4.0),
                br.y + 1.5,
                br.x + br.w,
                &count_lbl,
                fg,
                true,
                FONT_SM,
            );
            title_x = br.x + br.w + 6.0;
            group_members
                .iter()
                .filter_map(|&mid| self.fleet.session(mid).map(|s| s.host.alias.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            alias
        };
        if !is_merged
            && matches!(
                conn_state,
                ConnectionState::Connecting
                    | ConnectionState::WaitingForInput
                    | ConnectionState::Disconnected(_)
            )
        {
            title.push_str(&format!(" · {}", conn_state.label()));
        }
        let mut title_col = if is_focused {
            t.text_primary
        } else {
            t.text_secondary
        };
        if dimmed {
            title_col[3] *= 0.60;
        }
        self.draw_list.text_ellipsis(
            &mut self.atlas,
            title_x,
            pane.header.y + 6.0,
            (right_badge_x - 2.0).max(title_x + 16.0),
            &title,
            title_col,
            is_focused,
            FONT_MD,
        );

        // Terminal cells + highlights + cursor
        if let Some(snap) = snap_opt {
            self.draw_pane_cells(
                pane,
                snap,
                pdiff,
                sb.offset as usize,
                is_focused,
                dimmed,
                cw,
                ch,
            );
        }

        // Scrollbar thumb
        if sb.total > sb.len && sb.total > 0 {
            let track_h = pane.content.h;
            let thumb_h = ((sb.len as f32 / sb.total as f32) * track_h).clamp(18.0, track_h);
            let max_off = (sb.total - sb.len) as f32;
            let frac = (sb.offset as f32 / max_off.max(1.0)).clamp(0.0, 1.0);
            let thumb_y = pane.content.y + frac * (track_h - thumb_h);
            let mut thumb_col = if scrolled_lines > 0 {
                t.border_focused
            } else {
                t.text_muted
            };
            thumb_col[3] = if scrolled_lines > 0 { 0.75 } else { 0.40 };
            self.draw_list.rounded_rect(
                Rect {
                    x: pane.outer.x + pane.outer.w - 7.0,
                    y: thumb_y,
                    w: 4.0,
                    h: thumb_h,
                },
                2.0,
                thumb_col,
            );
        }

        // Calmer border discipline:
        // - Focused: crisp blue focus ring (2.2px)
        // - Subset targeted: vivid amber border (1.6px)
        // - All targeted: subtle rose tint (1.2px, 0.35 alpha) — calm, still communicates broadcast
        // - Untargeted: subtle neutral border (1.0px)
        let (border_thick, border_col) = if is_focused {
            (2.2, t.border_focused)
        } else if is_targeted && matches!(self.fleet.scope, BroadcastScope::Subset(_)) {
            (1.6, scope_color)
        } else if is_targeted && matches!(self.fleet.scope, BroadcastScope::All) {
            let mut soft = scope_color;
            soft[3] = 0.35;
            (1.2, soft)
        } else {
            (1.0, t.border_subtle)
        };
        self.draw_list
            .rounded_border(pane.outer, R_CARD, border_thick, border_col);
    }

    fn extend_pane_edge_backgrounds(
        &mut self,
        pane: PaneLayout,
        snap: &RenderSnapshot,
        cw: f32,
        ch: f32,
    ) {
        if snap.rows_data.is_empty() {
            return;
        }
        let body_top = pane.header.y + pane.header.h;
        let body_bot = pane.outer.y + pane.outer.h;
        let body_left = pane.outer.x + 1.0;
        let body_right = pane.outer.x + pane.outer.w - 1.0;

        // If the outer corners and mid-row share one uniform non-default bg (e.g. btop/vim),
        // fill the whole body cleanly without mistaking a top+bottom status bar for a full-screen bg.
        let top_row = snap.rows_data.first();
        let top_bg = top_row
            .and_then(|r| r.cells.first())
            .map(|c| c.bg)
            .unwrap_or(snap.default_bg);
        let top_right_bg = top_row
            .and_then(|r| r.cells.last())
            .map(|c| c.bg)
            .unwrap_or(snap.default_bg);
        let bot_row_idx = snap
            .rows_data
            .len()
            .min(((pane.content.h + 2.0) / ch).floor() as usize)
            .saturating_sub(1);
        let bot_row = snap.rows_data.get(bot_row_idx);
        let bot_bg = bot_row
            .and_then(|r| r.cells.first())
            .map(|c| c.bg)
            .unwrap_or(snap.default_bg);
        let bot_right_bg = bot_row
            .and_then(|r| r.cells.last())
            .map(|c| c.bg)
            .unwrap_or(snap.default_bg);
        let mid_row = snap.rows_data.get(bot_row_idx / 2);
        let mid_left_bg = mid_row
            .and_then(|r| r.cells.first())
            .map(|c| c.bg)
            .unwrap_or(snap.default_bg);

        if top_bg != snap.default_bg
            && top_bg == top_right_bg
            && top_bg == bot_bg
            && top_bg == bot_right_bg
            && top_bg == mid_left_bg
        {
            let rgba = top_bg.to_f32_rgba(1.0);
            self.draw_list.rounded_rect(
                Rect {
                    x: pane.outer.x + 1.0,
                    y: body_top,
                    w: (pane.outer.w - 2.0).max(0.0),
                    h: (body_bot - body_top - 1.0).max(0.0),
                },
                R_CARD - 1.0,
                rgba,
            );
            self.draw_list.rect(
                Rect {
                    x: pane.outer.x + 1.0,
                    y: body_top,
                    w: (pane.outer.w - 2.0).max(0.0),
                    h: R_CARD,
                },
                rgba,
            );
            return;
        }

        // Otherwise extend individual left/right/top edge cells into adjacent padding strips
        let left_pad = (pane.content.x - body_left).max(0.0);
        let top_pad = (pane.content.y - body_top).max(0.0);
        if top_pad > 0.0 && top_bg != snap.default_bg {
            self.draw_list.rect(
                Rect {
                    x: body_left,
                    y: body_top,
                    w: (body_right - body_left).max(0.0),
                    h: top_pad,
                },
                top_bg.to_f32_rgba(1.0),
            );
        }
        for (r_idx, row) in snap.rows_data.iter().enumerate() {
            let cell_y = pane.content.y + r_idx as f32 * ch;
            if cell_y + ch > pane.content.y + pane.content.h + 2.0 {
                break;
            }
            if let Some(first) = row.cells.first()
                && first.bg != snap.default_bg
                && left_pad > 0.0
            {
                self.draw_list.rect(
                    Rect {
                        x: body_left,
                        y: cell_y,
                        w: left_pad,
                        h: ch,
                    },
                    first.bg.to_f32_rgba(1.0),
                );
            }
            let vis_cols = (pane.content.w / cw).floor() as usize;
            if let Some(last) = row
                .cells
                .get(vis_cols.saturating_sub(1))
                .or_else(|| row.cells.last())
                && last.bg != snap.default_bg
            {
                let rx = pane.content.x + (vis_cols.min(row.cells.len()) as f32) * cw;
                let rw = (body_right - rx).max(0.0);
                if rw > 0.0 {
                    self.draw_list.rect(
                        Rect {
                            x: rx,
                            y: cell_y,
                            w: rw,
                            h: ch,
                        },
                        last.bg.to_f32_rgba(1.0),
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_header_badge(
        &mut self,
        right_x: f32,
        header_y: f32,
        w: f32,
        label: &str,
        bg: [f32; 4],
        fg: [f32; 4],
    ) -> f32 {
        let x = right_x - w;
        let rect = Rect {
            x,
            y: header_y + 5.0,
            w,
            h: 18.0,
        };
        self.draw_list.rounded_rect(rect, R_CTRL, bg);
        let text_w = self.atlas.measure_text(label, true, true, FONT_SM);
        let text_x = rect.x + ((rect.w - text_w) * 0.5).max(4.0);
        self.draw_list.ui_text(
            &mut self.atlas,
            text_x,
            rect.y + 1.5,
            rect.x + rect.w,
            label,
            fg,
            true,
            FONT_SM,
        );
        x - 6.0
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_pane_cells(
        &mut self,
        pane: PaneLayout,
        snap: &RenderSnapshot,
        pdiff: &PaneDiff,
        sb_offset: usize,
        is_focused: bool,
        dimmed: bool,
        cw: f32,
        ch: f32,
    ) {
        let t = self.theme;
        let font_size = self.atlas.font_size;
        let active_search = if self.input_focus == InputFocus::SearchBar
            && !self.search_input.text.trim().is_empty()
        {
            Some(self.search_input.text.trim().to_ascii_lowercase())
        } else {
            None
        };
        let active_search_hit = if self.input_focus == InputFocus::SearchBar && self.search_jumped {
            self.search_hits.get(self.search_idx).copied()
        } else {
            None
        };
        let block_cursor = snap.cursor.visible && matches!(snap.cursor.style, CursorStyle::Block);
        let cur_color = if is_focused {
            t.cursor_focused
        } else {
            t.cursor_unfocused
        };
        let dim_mult = if dimmed { 0.56 } else { 1.0 };

        for (r_idx, row) in snap.rows_data.iter().enumerate() {
            let cell_y = pane.content.y + r_idx as f32 * ch;
            if cell_y + ch > pane.content.y + pane.content.h + 2.0 {
                break;
            }

            // Collect search match spans (no full-row blue wash; active hit gets distinct amber pill)
            let mut search_spans: Vec<(usize, usize)> = Vec::new();
            let is_current_hit_row = active_search_hit
                .map(|(sid, line)| {
                    let same_pane = sid == pane.session_id
                        || self
                            .merged_groups
                            .get(&pane.session_id)
                            .is_some_and(|m| m.contains(&sid));
                    same_pane && sb_offset + r_idx == line
                })
                .unwrap_or(false);
            if let Some(q) = &active_search {
                let line_lower = row_to_string(row).to_ascii_lowercase();
                if line_lower.contains(q.as_str()) {
                    let q_chars = q.chars().count();
                    let mut byte_off = 0usize;
                    while let Some(rel) = line_lower[byte_off..].find(q.as_str()) {
                        let match_byte = byte_off + rel;
                        let start_c = line_lower[..match_byte].chars().count();
                        search_spans.push((start_c, start_c + q_chars));
                        byte_off = match_byte + q.len().max(1);
                    }
                }
            }

            let diff_spans = pdiff.row_spans.get(r_idx).and_then(|o| o.as_ref());
            if diff_spans.is_some() {
                let mut gutter = t.diff_gutter;
                gutter[3] *= dim_mult;
                self.draw_list.rounded_rect(
                    Rect {
                        x: pane.outer.x + 3.0,
                        y: cell_y + 1.0,
                        w: 2.5,
                        h: ch - 2.0,
                    },
                    1.25,
                    gutter,
                );
                let mut row_bg = t.diff_row_bg;
                row_bg[3] *= dim_mult;
                self.draw_list.rect(
                    Rect {
                        x: pane.content.x - 3.0,
                        y: cell_y,
                        w: pane.content.w + 5.0,
                        h: ch,
                    },
                    row_bg,
                );
            }

            // Draw continuous word-level highlight pills (no beaded per-character notches)
            let max_cell_x = pane.content.x + pane.content.w + 2.0;
            let draw_word_spans =
                |draw_list: &mut DrawList, spans: &[(usize, usize)], color: [f32; 4]| {
                    for &(span_s, span_e) in spans {
                        if span_s >= span_e {
                            continue;
                        }
                        let mut x0: Option<f32> = None;
                        let mut x1: f32 = 0.0;
                        let mut cc = 0usize;
                        for (ci, cell) in row.cells.iter().enumerate() {
                            if cell.width == CellWidth::SpacerTail
                                || cell.width == CellWidth::SpacerHead
                            {
                                continue;
                            }
                            let c_len = cell.text.chars().count().max(1);
                            let cur = cc;
                            cc += c_len;
                            let cx = pane.content.x + ci as f32 * cw;
                            if cx + cw > max_cell_x {
                                break;
                            }
                            if cur >= span_s && cur < span_e {
                                let wm = if cell.width == CellWidth::Wide {
                                    2.0
                                } else {
                                    1.0
                                };
                                if x0.is_none() {
                                    x0 = Some(cx);
                                }
                                x1 = cx + cw * wm;
                            }
                        }
                        if let Some(sx) = x0 {
                            draw_list.rounded_rect(
                                Rect {
                                    x: sx - 1.0,
                                    y: cell_y + 1.0,
                                    w: (x1 - sx + 2.0).max(2.0),
                                    h: ch - 2.0,
                                },
                                3.0,
                                color,
                            );
                        }
                    }
                };
            for (c_idx, cell) in row.cells.iter().enumerate() {
                if cell.width == CellWidth::SpacerTail || cell.width == CellWidth::SpacerHead {
                    continue;
                }
                let cell_x = pane.content.x + c_idx as f32 * cw;
                if cell_x + cw > max_cell_x {
                    break;
                }
                if cell.bg != snap.default_bg {
                    let w_mult = if cell.width == CellWidth::Wide {
                        2.0
                    } else {
                        1.0
                    };
                    self.draw_list.rect(
                        Rect {
                            x: cell_x,
                            y: cell_y,
                            w: cw * w_mult,
                            h: ch,
                        },
                        cell.bg.to_f32_rgba(1.0),
                    );
                }
            }
            if let Some(spans) = diff_spans {
                let mut dt = t.diff_token_bg;
                dt[3] *= dim_mult;
                draw_word_spans(&mut self.draw_list, spans, dt);
            }
            if !search_spans.is_empty() {
                let mut shl = if is_current_hit_row {
                    t.diff_badge_bg
                } else {
                    t.border_focused
                };
                shl[3] = if is_current_hit_row { 0.52 } else { 0.28 };
                draw_word_spans(&mut self.draw_list, &search_spans, shl);
            }

            for (c_idx, cell) in row.cells.iter().enumerate() {
                if cell.width == CellWidth::SpacerTail || cell.width == CellWidth::SpacerHead {
                    continue;
                }
                let cell_x = pane.content.x + c_idx as f32 * cw;
                if cell_x + cw > max_cell_x {
                    break;
                }
                let is_wide = cell.width == CellWidth::Wide;
                let w_mult = if is_wide { 2.0 } else { 1.0 };

                if let Some(sel) = self.selection
                    && sel.session_id == pane.session_id
                    && (sel.contains(c_idx as u16, r_idx as u16)
                        || (is_wide && sel.contains((c_idx + 1) as u16, r_idx as u16)))
                {
                    let mut sel_col = t.border_focused;
                    sel_col[3] = 0.30;
                    self.draw_list.rect(
                        Rect {
                            x: cell_x,
                            y: cell_y,
                            w: cw * w_mult,
                            h: ch,
                        },
                        sel_col,
                    );
                }

                let under_block_cursor = block_cursor
                    && c_idx == snap.cursor.x as usize
                    && r_idx == snap.cursor.y as usize;
                if under_block_cursor {
                    self.draw_list.rounded_rect(
                        Rect {
                            x: cell_x,
                            y: cell_y,
                            w: cw * w_mult,
                            h: ch,
                        },
                        2.0,
                        cur_color,
                    );
                }

                let fg_rgba = if under_block_cursor && is_focused {
                    t.pane_bg
                } else {
                    let base_a = if cell.faint { 0.55 } else { 1.0 };
                    cell.fg.to_f32_rgba(base_a * dim_mult)
                };
                if !cell.invisible
                    && let Some(first_ch) = cell.text.chars().next()
                {
                    if !is_wide && self.atlas.is_fitted_icon(first_ch, cell.bold, cell.italic) {
                        // Like kitty and Ghostty: an icon followed by a blank cell may use both.
                        let next_blank = row.cells.get(c_idx + 1).is_some_and(|n| {
                            n.width == CellWidth::Narrow
                                && n.text.trim().is_empty()
                                && n.bg == cell.bg
                        });
                        let cells = if next_blank && cell_x + 2.0 * cw <= max_cell_x {
                            2
                        } else {
                            1
                        };
                        self.draw_list.icon_at(
                            &mut self.atlas,
                            cell_x,
                            cell_y,
                            first_ch,
                            cells,
                            fg_rgba,
                            font_size,
                        );
                    } else {
                        self.draw_list.glyph_at(
                            &mut self.atlas,
                            cell_x,
                            cell_y,
                            cw,
                            ch,
                            is_wide,
                            first_ch,
                            fg_rgba,
                            cell.bold,
                            cell.italic,
                            font_size,
                        );
                    }
                }
                if cell.underline {
                    self.draw_list.rect(
                        Rect {
                            x: cell_x,
                            y: cell_y + ch - 2.0,
                            w: cw * w_mult,
                            h: 1.0,
                        },
                        fg_rgba,
                    );
                }
                if cell.strikethrough {
                    self.draw_list.rect(
                        Rect {
                            x: cell_x,
                            y: cell_y + ch * 0.5,
                            w: cw * w_mult,
                            h: 1.0,
                        },
                        fg_rgba,
                    );
                }
            }
        }

        if snap.cursor.visible {
            let cx = pane.content.x + snap.cursor.x as f32 * cw;
            let cy = pane.content.y + snap.cursor.y as f32 * ch;
            let in_bounds = cx >= pane.content.x
                && cx + cw <= pane.content.x + pane.content.w + 2.0
                && cy >= pane.content.y
                && cy + ch <= pane.content.y + pane.content.h + 2.0;
            if in_bounds {
                match snap.cursor.style {
                    CursorStyle::Bar => self.draw_list.rounded_rect(
                        Rect {
                            x: cx,
                            y: cy + 1.0,
                            w: 2.0,
                            h: ch - 2.0,
                        },
                        1.0,
                        cur_color,
                    ),
                    CursorStyle::Underline => self.draw_list.rect(
                        Rect {
                            x: cx,
                            y: cy + ch - 2.0,
                            w: cw,
                            h: 2.0,
                        },
                        cur_color,
                    ),
                    CursorStyle::BlockHollow => self.draw_list.rounded_border(
                        Rect {
                            x: cx,
                            y: cy,
                            w: cw,
                            h: ch,
                        },
                        2.0,
                        1.5,
                        cur_color,
                    ),
                    CursorStyle::Block => {
                        let drawn_in_cell = snap
                            .rows_data
                            .get(snap.cursor.y as usize)
                            .and_then(|r| r.cells.get(snap.cursor.x as usize))
                            .is_some();
                        if !drawn_in_cell {
                            self.draw_list.rounded_rect(
                                Rect {
                                    x: cx,
                                    y: cy,
                                    w: cw,
                                    h: ch,
                                },
                                2.0,
                                cur_color,
                            );
                        }
                    }
                }
            }
        }
    }

    fn draw_search_bar(&mut self, bottom_bar: Rect, w: f32, modal_open: bool, hover_delta: f32) {
        let t = self.theme;
        self.draw_list.rect(bottom_bar, t.bar_bg);
        let bar_inner = Rect {
            x: 8.0,
            y: bottom_bar.y + 4.0,
            w: (w - 16.0).max(20.0),
            h: (bottom_bar.h - 8.0).max(16.0),
        };
        self.draw_list.rounded_rect(bar_inner, R_CTRL, t.pane_bg);
        self.draw_list
            .rounded_border(bar_inner, R_CTRL, 1.2, t.border_focused);

        // Left: proportional "Search" label + monospace query input
        let lbl = "Search";
        let lbl_w = self.atlas.measure_text(lbl, true, true, FONT_MD);
        self.draw_list.ui_text(
            &mut self.atlas,
            bar_inner.x + 10.0,
            bar_inner.y + 6.5,
            bar_inner.x + 10.0 + lbl_w + 4.0,
            lbl,
            t.text_muted,
            true,
            FONT_MD,
        );
        let input_x = bar_inner.x + 10.0 + lbl_w + 10.0;

        // Right: Esc chip + ▼ / ▲ buttons + "1 of 18 · 9 hosts" counter
        let mut right_x = bar_inner.x + bar_inner.w - 6.0;
        let esc_w = self.atlas.measure_text("Esc", true, true, FONT_SM) + 12.0;
        right_x -= esc_w;
        let esc_r = Rect {
            x: right_x,
            y: bar_inner.y + 4.0,
            w: esc_w,
            h: 22.0,
        };
        self.draw_hud_button(
            esc_r,
            R_CTRL,
            "Esc",
            t.pill_bg,
            t.text_secondary,
            3.0,
            FONT_SM,
            HudAction::SearchClose,
            modal_open,
            hover_delta,
        );
        right_x -= 6.0;

        let total_hits = self.search_hits.len();
        if total_hits > 0 {
            let nav_w = 22.0;
            right_x -= nav_w;
            let next_r = Rect {
                x: right_x,
                y: bar_inner.y + 4.0,
                w: nav_w,
                h: 22.0,
            };
            self.draw_hud_button(
                next_r,
                R_CTRL,
                "↓",
                t.pill_bg,
                t.text_primary,
                2.0,
                FONT_MD,
                HudAction::SearchNext,
                modal_open,
                hover_delta,
            );
            right_x -= nav_w + 4.0;
            let prev_r = Rect {
                x: right_x,
                y: bar_inner.y + 4.0,
                w: nav_w,
                h: 22.0,
            };
            self.draw_hud_button(
                prev_r,
                R_CTRL,
                "↑",
                t.pill_bg,
                t.text_primary,
                2.0,
                FONT_MD,
                HudAction::SearchPrev,
                modal_open,
                hover_delta,
            );
            right_x -= 10.0;
        }

        let counter = if self.search_input.text.trim().is_empty() {
            String::new()
        } else if total_hits == 0 {
            "No matches".to_string()
        } else {
            let hosts_word = if self.search_host_count == 1 {
                "host"
            } else {
                "hosts"
            };
            format!(
                "{} of {total_hits} · {} {hosts_word}",
                self.search_idx + 1,
                self.search_host_count
            )
        };
        if !counter.is_empty() {
            let cw_txt = self.atlas.measure_text(&counter, false, true, FONT_SM);
            right_x -= cw_txt;
            if right_x > input_x + 40.0 {
                self.draw_list.ui_text(
                    &mut self.atlas,
                    right_x,
                    bar_inner.y + 7.0,
                    right_x + cw_txt + 2.0,
                    &counter,
                    t.text_muted,
                    false,
                    FONT_SM,
                );
            }
            right_x -= 10.0;
        }

        let input_w = (right_x - input_x).max(40.0);
        let max_chars = ((input_w / (FONT_MD * 0.6).ceil()).floor() as usize).max(8);
        let query_str = self.search_input.format_windowed("", "", max_chars);
        self.draw_list.text(
            &mut self.atlas,
            input_x,
            bar_inner.y + 6.5,
            right_x.max(input_x + 20.0),
            &query_str,
            t.text_primary,
            false,
            FONT_MD,
        );
    }

    fn draw_modal_buttons(
        &mut self,
        modal: Rect,
        y: f32,
        buttons: &[ModalButton],
        hover_delta: f32,
    ) -> Vec<Rect> {
        let (mx, my) = self.cursor_pos;
        let mut rects = Vec::with_capacity(buttons.len());
        let mut bx = modal.x + 20.0;
        let mut by = y;
        for button in buttons {
            let (mut bg, mut fg) = (button.bg, button.fg);
            let text_w = self.atlas.measure_text(button.label, true, true, FONT_MD);
            let bw = text_w + 20.0;
            if bx > modal.x + 20.0 && bx + bw > modal.x + modal.w - 20.0 {
                bx = modal.x + 20.0;
                by += 34.0;
            }
            let br = Rect {
                x: bx,
                y: by,
                w: bw,
                h: 26.0,
            };
            if button.blocked {
                bg[3] *= 0.45;
                fg[3] *= 0.55;
            } else if br.contains(mx, my) {
                bg = brighten(bg, hover_delta);
            }
            self.draw_list.rounded_rect(br, R_CTRL, bg);
            if button.border {
                let mut border = self.theme.border_subtle;
                if button.blocked {
                    border[3] *= 0.45;
                }
                self.draw_list.rounded_border(br, R_CTRL, 1.2, border);
            }
            self.draw_list.ui_text(
                &mut self.atlas,
                br.x + ((br.w - text_w) * 0.5).max(4.0),
                br.y + 4.5,
                br.x + br.w,
                button.label,
                fg,
                true,
                FONT_MD,
            );
            rects.push(br);
            bx += bw + 8.0;
        }
        rects
    }

    fn draw_login_dialog(&mut self, dialog: &LoginDialog, w: f32, h: f32, hover_delta: f32) {
        const LINE_H: f32 = 24.0;
        const FIELD_H: f32 = 54.0;
        let t = self.theme;
        let request = dialog.request();

        let host = format!(
            "Host: {} ({}:{})",
            request.alias, request.hostname, request.port
        );
        let mut lines = vec![(host, t.text_primary)];
        if !request.instructions.is_empty() {
            let text = format!("Server says: {}", request.instructions);
            lines.push((text, t.text_secondary));
        }
        if let Some(note) = dialog.note() {
            lines.push((note.to_string(), t.text_muted));
        }
        if request.retry {
            let text = "That was not accepted. Please try again.".to_string();
            lines.push((text, t.badge_err_bg));
        }

        let buttons = dialog.buttons();
        let button_rows = modal_button_rows(&mut self.atlas, w, buttons.iter().map(|b| b.0));
        let fields_y = 48.0 + lines.len() as f32 * LINE_H + 4.0;
        let buttons_y = fields_y + dialog.inputs.len() as f32 * FIELD_H + 8.0;
        let modal = centered_rect(w, h, 640.0, buttons_y + button_rows as f32 * 34.0 + 8.0);
        let (left, right) = (modal.x + 20.0, modal.x + modal.w - 20.0);
        draw_modal_backdrop(&mut self.draw_list, w, h, t.modal_backdrop);
        draw_modal_card(
            &mut self.draw_list,
            modal,
            t.modal_bg,
            t.border_focused,
            t.modal_shadow,
        );
        self.draw_list.ui_text_ellipsis(
            &mut self.atlas,
            left,
            modal.y + 18.0,
            right,
            &dialog.title(),
            t.text_primary,
            true,
            FONT_LG,
        );
        for (i, (text, color)) in lines.iter().enumerate() {
            let y = modal.y + 48.0 + i as f32 * LINE_H;
            self.draw_list.ui_text_ellipsis(
                &mut self.atlas,
                left,
                y,
                right,
                text,
                *color,
                false,
                FONT_MD,
            );
        }
        for (i, field) in request.fields.iter().enumerate() {
            let y = modal.y + fields_y + i as f32 * FIELD_H;
            self.draw_list.ui_text_ellipsis(
                &mut self.atlas,
                left,
                y,
                right,
                &field.label,
                t.text_secondary,
                false,
                FONT_SM,
            );
            let input_box = Rect {
                x: left,
                y: y + 17.0,
                w: right - left,
                h: 30.0,
            };
            let border = if i == dialog.active {
                t.border_focused
            } else {
                t.border_subtle
            };
            self.draw_list.rounded_rect(input_box, R_CTRL, t.input_bg);
            self.draw_list
                .rounded_border(input_box, R_CTRL, 1.0, border);
            let char_w = (FONT_MD * 0.6).ceil();
            let max_chars = (((input_box.w - 20.0) / char_w).floor() as usize).max(16);
            self.draw_list.text(
                &mut self.atlas,
                input_box.x + 10.0,
                input_box.y + 7.0,
                input_box.x + input_box.w - 10.0,
                &dialog.field_text(i, max_chars),
                t.text_primary,
                true,
                FONT_MD,
            );
        }
        let styled: Vec<ModalButton> = buttons
            .iter()
            .map(|&(label, action)| {
                let (bg, fg) = match action {
                    LoginAction::Submit { reuse: false } => (t.badge_ok_bg, t.badge_fg),
                    LoginAction::Submit { reuse: true } => (t.pill_active_bg, t.pill_active_fg),
                    _ => (t.header_focused_bg, t.text_primary),
                };
                ModalButton {
                    label,
                    bg,
                    fg,
                    border: matches!(action, LoginAction::Skip { .. }),
                    blocked: false,
                }
            })
            .collect();
        let rects = self.draw_modal_buttons(modal, modal.y + buttons_y, &styled, hover_delta);
        let actions = buttons.into_iter().map(|(_, action)| action);
        self.login_buttons = rects.into_iter().zip(actions).collect();
    }

    fn draw_modals(&mut self, w: f32, h: f32, hover_delta: f32) {
        let t = self.theme;
        let (mx, my) = self.cursor_pos;

        // Priority matches handle_key(): HostKey > Login > Help > Launcher
        if let Some(challenge) = self.pending_challenges.front() {
            draw_modal_backdrop(&mut self.draw_list, w, h, t.modal_backdrop);
            let extra_hosts: Vec<String> = self
                .pending_challenges
                .iter()
                .skip(1)
                .take(4)
                .map(|c| format!("{}:{}", c.host, c.port))
                .collect();

            let hk_btns = [
                (
                    "Reject (N / Esc)",
                    t.badge_err_bg,
                    t.badge_fg,
                    Some(HostKeyDecision::Reject),
                    false,
                ),
                (
                    "Trust & save (Y)",
                    t.badge_ok_bg,
                    t.badge_fg,
                    Some(HostKeyDecision::TrustAndSave),
                    true,
                ),
                (
                    "Trust once (O)",
                    t.header_focused_bg,
                    t.text_primary,
                    Some(HostKeyDecision::TrustOnce),
                    true,
                ),
                (
                    "Trust queued (A)",
                    t.pill_active_bg,
                    t.pill_active_fg,
                    None,
                    true,
                ),
            ];
            let rows_needed = modal_button_rows(&mut self.atlas, w, hk_btns.map(|b| b.0));
            let base_h = if extra_hosts.is_empty() { 130.0 } else { 154.0 };
            let modal_h = base_h + (rows_needed as f32) * 34.0;
            let modal = centered_rect(w, h, 640.0, modal_h);
            draw_modal_card(
                &mut self.draw_list,
                modal,
                t.modal_bg,
                t.status_waiting,
                t.modal_shadow,
            );

            let pending_note = if self.pending_challenges.len() > 1 {
                format!(" ({} queued)", self.pending_challenges.len())
            } else {
                String::new()
            };
            self.draw_list.ui_text(
                &mut self.atlas,
                modal.x + 20.0,
                modal.y + 18.0,
                modal.x + modal.w - 20.0,
                &format!("Unknown SSH host key{pending_note}"),
                t.status_waiting,
                true,
                FONT_LG,
            );
            self.draw_list.text_ellipsis(
                &mut self.atlas,
                modal.x + 20.0,
                modal.y + 48.0,
                modal.x + modal.w - 20.0,
                &format!("Host: {}:{}", challenge.host, challenge.port),
                t.text_primary,
                false,
                FONT_MD,
            );
            self.draw_list.text_ellipsis(
                &mut self.atlas,
                modal.x + 20.0,
                modal.y + 72.0,
                modal.x + modal.w - 20.0,
                &format!("Fingerprint: {}", challenge.fingerprint),
                t.text_secondary,
                false,
                FONT_MD,
            );
            if !extra_hosts.is_empty() {
                let all_same_fp = self
                    .pending_challenges
                    .iter()
                    .skip(1)
                    .all(|c| c.fingerprint == challenge.fingerprint);
                let more = self
                    .pending_challenges
                    .len()
                    .saturating_sub(1 + extra_hosts.len());
                let suffix = if more > 0 {
                    format!(" (+{more} more)")
                } else {
                    String::new()
                };
                let fp_note = if all_same_fp {
                    " (same fingerprint)"
                } else {
                    ""
                };
                self.draw_list.ui_text_ellipsis(
                    &mut self.atlas,
                    modal.x + 20.0,
                    modal.y + 96.0,
                    modal.x + modal.w - 20.0,
                    &format!("Also queued{fp_note}: {}{suffix}", extra_hosts.join(", ")),
                    t.text_muted,
                    false,
                    FONT_SM,
                );
            }

            let grace_active = self.host_key_grace_active();
            let buttons = hk_btns.map(|(label, bg, fg, dec, is_trust)| ModalButton {
                label,
                bg,
                fg,
                border: matches!(dec, Some(HostKeyDecision::TrustOnce)),
                blocked: grace_active && is_trust,
            });
            let rects =
                self.draw_modal_buttons(modal, modal.y + base_h - 14.0, &buttons, hover_delta);
            let decisions = hk_btns.into_iter().map(|(_, _, _, dec, _)| dec);
            self.host_key_buttons = rects.into_iter().zip(decisions).collect();
        } else if let Some(dialog) = self.login_dialog.take() {
            self.draw_login_dialog(&dialog, w, h, hover_delta);
            self.login_dialog = Some(dialog);
        } else if self.show_help {
            draw_modal_backdrop(&mut self.draw_list, w, h, t.modal_backdrop);
            let left_groups: &[(&str, &[(&str, &str)])] = &[
                (
                    "Broadcast & focus",
                    &[
                        ("Ctrl+Shift+B", "Cycle All / Single / Subset"),
                        ("Ctrl+Click", "Toggle pane in Subset"),
                        ("Alt+Arrows", "Move focus across panes"),
                        ("Ctrl+Shift+K", "Launcher (hosts, @tag, globs)"),
                    ],
                ),
                (
                    "Diff & search",
                    &[
                        ("Ctrl+Shift+D", "Toggle inline diff"),
                        ("Ctrl+Shift+N", "Toggle diff normalization"),
                        ("Ctrl+Alt+F/O/D", "Target failed / outliers / disc."),
                        ("Ctrl+Shift+F", "Search scrollback (Enter / Shift)"),
                    ],
                ),
                (
                    "Programs using the mouse",
                    &[("Shift+Drag", "Select text here instead")],
                ),
            ];
            let right_groups: &[(&str, &[(&str, &str)])] = &[
                (
                    "View & sessions",
                    &[
                        ("Alt+1 / 2 / 3", "Grid / Focus / Merge equal"),
                        ("Ctrl+Shift+Enter", "Zoom pane (or dbl-click header)"),
                        ("Ctrl+PgUp/PgDn", "Previous / next grid page"),
                        ("Ctrl+Shift+R", "Reconnect disconnected hosts"),
                        ("Ctrl+Shift+W", "Close focused pane"),
                        ("Ctrl+Shift+Q", "Quit (press twice if open)"),
                        ("Ctrl+Shift+T", "Toggle light / dark theme"),
                    ],
                ),
                (
                    "Clipboard & zoom",
                    &[
                        ("Ctrl+Shift+C / V", "Copy screen / paste to targets"),
                        ("Dbl / Triple-click", "Select word / full line"),
                        ("Middle-click", "Paste PRIMARY to clicked pane"),
                        ("Shift+Wheel", "Scroll all targeted panes"),
                        ("Ctrl+= / - / 0", "Font size up / down / reset"),
                    ],
                ),
            ];
            let modal = centered_rect(w, h, 760.0, 392.0);
            draw_modal_card(
                &mut self.draw_list,
                modal,
                t.modal_bg,
                t.border_focused,
                t.modal_shadow,
            );

            self.draw_list.ui_text(
                &mut self.atlas,
                modal.x + 22.0,
                modal.y + 18.0,
                modal.x + modal.w - 140.0,
                "Keyboard shortcuts",
                t.text_primary,
                true,
                FONT_LG,
            );
            let hint = "Esc or click to close";
            let hw = self.atlas.measure_text(hint, false, true, FONT_SM);
            self.draw_list.ui_text(
                &mut self.atlas,
                modal.x + modal.w - hw - 22.0,
                modal.y + 21.0,
                modal.x + modal.w - 16.0,
                hint,
                t.text_muted,
                false,
                FONT_SM,
            );

            let col_w = (modal.w - 56.0) * 0.5;
            for (col_idx, groups) in [left_groups, right_groups].into_iter().enumerate() {
                let col_x = modal.x + 22.0 + (col_idx as f32) * (col_w + 16.0);
                let mut y = modal.y + 52.0;
                for (heading, rows) in groups {
                    self.draw_list.ui_text(
                        &mut self.atlas,
                        col_x,
                        y,
                        col_x + col_w,
                        heading,
                        t.border_focused,
                        true,
                        FONT_SM,
                    );
                    y += 22.0;
                    for (keys, desc) in *rows {
                        let kw = self.atlas.measure_text(keys, true, false, FONT_SM) + 10.0;
                        let chip = Rect {
                            x: col_x,
                            y: y - 2.0,
                            w: kw,
                            h: 19.0,
                        };
                        self.draw_list.rounded_rect(chip, 4.0, t.pill_bg);
                        self.draw_list.text(
                            &mut self.atlas,
                            chip.x + 5.0,
                            chip.y + 2.0,
                            chip.x + chip.w,
                            keys,
                            t.text_primary,
                            true,
                            FONT_SM,
                        );
                        self.draw_list.ui_text_ellipsis(
                            &mut self.atlas,
                            col_x + kw + 8.0,
                            y,
                            col_x + col_w,
                            desc,
                            t.text_secondary,
                            false,
                            FONT_SM,
                        );
                        y += 24.0;
                    }
                    y += 10.0;
                }
            }
        } else if self.input_focus == InputFocus::Launcher {
            draw_modal_backdrop(&mut self.draw_list, w, h, t.modal_backdrop);
            let items = query_launcher(&self.fleet, &self.launcher_input.text);
            let visible = items.len().min(8);
            let hidden_more = items.len().saturating_sub(visible);
            let footer_h = if hidden_more > 0 || items.is_empty() {
                24.0
            } else {
                0.0
            };
            // Symmetric top (14px) and bottom (12px) padding
            let modal_h = 72.0 + (visible as f32) * 32.0 + footer_h + 12.0;
            let modal = centered_rect(w, h, 640.0, modal_h.max(120.0));
            self.launcher_modal_rect = Some(modal);
            draw_modal_card(
                &mut self.draw_list,
                modal,
                t.modal_bg,
                t.border_focused,
                t.modal_shadow,
            );

            self.draw_list.ui_text(
                &mut self.atlas,
                modal.x + 16.0,
                modal.y + 12.0,
                modal.x + modal.w - 16.0,
                "Launcher — host, @tag, glob (web-0[1-9]), or connect <host>",
                t.text_muted,
                false,
                FONT_SM,
            );
            let input_box = Rect {
                x: modal.x + 14.0,
                y: modal.y + 34.0,
                w: modal.w - 28.0,
                h: 30.0,
            };
            self.draw_list.rounded_rect(input_box, R_CTRL, t.input_bg);
            self.draw_list
                .rounded_border(input_box, R_CTRL, 1.0, t.border_focused);
            let l_max_chars =
                (((input_box.w - 20.0) / (FONT_MD * 0.6).ceil()).floor() as usize).max(16);
            let l_text = self.launcher_input.format_windowed("> ", "", l_max_chars);
            self.draw_list.text(
                &mut self.atlas,
                input_box.x + 10.0,
                input_box.y + 7.0,
                input_box.x + input_box.w - 10.0,
                &l_text,
                t.text_primary,
                true,
                FONT_MD,
            );

            let sel = if items.is_empty() {
                0
            } else {
                self.launcher_selected.min(items.len() - 1)
            };
            let max_l_scroll = items.len().saturating_sub(visible);
            if sel < self.launcher_scroll {
                self.launcher_scroll = sel;
            } else if visible > 0 && sel >= self.launcher_scroll + visible {
                self.launcher_scroll = sel + 1 - visible;
            }
            self.launcher_scroll = self.launcher_scroll.min(max_l_scroll);

            for (vis_i, item) in items
                .iter()
                .skip(self.launcher_scroll)
                .take(visible)
                .enumerate()
            {
                let abs_i = self.launcher_scroll + vis_i;
                let ry = modal.y + 72.0 + (vis_i as f32) * 32.0;
                let row_rect = Rect {
                    x: modal.x + 14.0,
                    y: ry,
                    w: modal.w - 28.0,
                    h: 28.0,
                };
                self.launcher_row_hits.push((row_rect, item.action.clone()));
                let is_sel = abs_i == sel;
                if is_sel {
                    self.draw_list
                        .rounded_rect(row_rect, R_CTRL, t.pill_active_bg);
                } else if row_rect.contains(mx, my) {
                    self.draw_list
                        .rounded_rect(row_rect, R_CTRL, brighten(t.pill_bg, hover_delta));
                }

                // Status dot on host rows, key chip on shortcut actions
                let mut label_x = row_rect.x + 10.0;
                let is_host_row = matches!(item.action, LauncherAction::FocusSession(_));
                if let LauncherAction::FocusSession(sid) = item.action {
                    let dot_c = self
                        .fleet
                        .session(sid)
                        .map(|s| quiet_status_color(&t, &s.connection_state()))
                        .unwrap_or(t.text_muted);
                    let dot_c = if is_sel { t.pill_active_fg } else { dot_c };
                    self.draw_list
                        .circle(row_rect.x + 15.0, row_rect.y + 14.0, 6.5, dot_c);
                    label_x = row_rect.x + 26.0;
                }

                let looks_like_shortcut = !is_host_row
                    && (item.detail.contains("Ctrl+")
                        || item.detail.contains("Alt+")
                        || item.detail.starts_with("F1"));
                let detail_right = row_rect.x + row_rect.w - 10.0;
                let label_max_x = if looks_like_shortcut {
                    let chip_w = DrawList::measure_text(&item.detail, FONT_SM) + 12.0;
                    let chip_r = Rect {
                        x: detail_right - chip_w,
                        y: row_rect.y + 4.5,
                        w: chip_w,
                        h: 19.0,
                    };
                    let chip_bg = if is_sel {
                        [1.0, 1.0, 1.0, 0.22]
                    } else {
                        t.pill_bg
                    };
                    self.draw_list.rounded_rect(chip_r, 4.0, chip_bg);
                    self.draw_list.text(
                        &mut self.atlas,
                        chip_r.x + 6.0,
                        chip_r.y + 2.0,
                        chip_r.x + chip_r.w,
                        &item.detail,
                        if is_sel {
                            t.pill_active_fg
                        } else {
                            t.text_secondary
                        },
                        true,
                        FONT_SM,
                    );
                    chip_r.x - 10.0
                } else {
                    let dw = self.atlas.measure_text(&item.detail, false, true, FONT_SM);
                    let dx = (detail_right - dw).max(row_rect.x + row_rect.w * 0.56);
                    self.draw_list.ui_text_ellipsis(
                        &mut self.atlas,
                        dx,
                        row_rect.y + 6.5,
                        detail_right,
                        &item.detail,
                        if is_sel {
                            t.pill_active_fg
                        } else {
                            t.text_muted
                        },
                        false,
                        FONT_SM,
                    );
                    dx - 10.0
                };

                if is_host_row {
                    self.draw_list.text_ellipsis(
                        &mut self.atlas,
                        label_x,
                        row_rect.y + 6.0,
                        label_max_x.max(label_x + 40.0),
                        &item.label,
                        if is_sel {
                            t.pill_active_fg
                        } else {
                            t.text_primary
                        },
                        is_sel,
                        FONT_MD,
                    );
                } else {
                    self.draw_list.ui_text_ellipsis(
                        &mut self.atlas,
                        label_x,
                        row_rect.y + 5.5,
                        label_max_x.max(label_x + 40.0),
                        &item.label,
                        if is_sel {
                            t.pill_active_fg
                        } else {
                            t.text_primary
                        },
                        is_sel,
                        FONT_MD,
                    );
                }
            }
            if items.is_empty() {
                self.draw_list.ui_text(
                    &mut self.atlas,
                    modal.x + 22.0,
                    modal.y + 76.0,
                    modal.x + modal.w - 22.0,
                    "No matching hosts or actions",
                    t.text_muted,
                    false,
                    FONT_MD,
                );
            } else if hidden_more > 0 {
                let first_shown = self.launcher_scroll + 1;
                let last_shown = (self.launcher_scroll + visible).min(items.len());
                self.draw_list.ui_text(
                    &mut self.atlas,
                    modal.x + 18.0,
                    modal.y + 74.0 + (visible as f32) * 32.0,
                    modal.x + modal.w - 18.0,
                    &format!(
                        "Showing {first_shown}–{last_shown} of {} · ↑/↓ or scroll",
                        items.len()
                    ),
                    t.text_muted,
                    false,
                    FONT_SM,
                );
            }
        }
    }
}

pub(crate) fn brighten(mut c: [f32; 4], delta: f32) -> [f32; 4] {
    c[0] = (c[0] + delta).clamp(0.0, 1.0);
    c[1] = (c[1] + delta).clamp(0.0, 1.0);
    c[2] = (c[2] + delta).clamp(0.0, 1.0);
    c
}

/// How many rows the buttons of a 640 px wide dialog take.
fn modal_button_rows<'a>(
    atlas: &mut GlyphAtlas,
    screen_w: f32,
    labels: impl IntoIterator<Item = &'a str>,
) -> usize {
    let inner_w = 640.0_f32.min((screen_w - 40.0).max(260.0)) - 40.0;
    let mut rows = 1usize;
    let mut row_x = 0.0f32;
    for label in labels {
        let bw = atlas.measure_text(label, true, true, FONT_MD) + 20.0;
        if row_x > 0.0 && row_x + bw > inner_w {
            rows += 1;
            row_x = 0.0;
        }
        row_x += bw + 8.0;
    }
    rows
}

fn draw_modal_backdrop(draw_list: &mut DrawList, w: f32, h: f32, color: [f32; 4]) {
    draw_list.rect(
        Rect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        },
        color,
    );
}

fn draw_modal_card(
    draw_list: &mut DrawList,
    modal: Rect,
    bg: [f32; 4],
    border: [f32; 4],
    shadow: [f32; 4],
) {
    draw_list.rounded_rect(
        Rect {
            x: modal.x + 4.0,
            y: modal.y + 8.0,
            w: modal.w,
            h: modal.h,
        },
        R_CARD + 2.0,
        shadow,
    );
    draw_list.rounded_rect(modal, R_CARD, bg);
    draw_list.rounded_border(modal, R_CARD, 1.6, border);
}

fn centered_rect(screen_w: f32, screen_h: f32, max_w: f32, h: f32) -> Rect {
    let w = max_w.min((screen_w - 40.0).max(100.0));
    Rect {
        x: (screen_w - w) * 0.5,
        y: (screen_h - h) * 0.5,
        w,
        h,
    }
}

/// Quiet when idle (low-alpha neutral dot); bright filled colour only for states needing attention.
fn quiet_status_color(theme: &Theme, state: &ConnectionState) -> [f32; 4] {
    match state {
        ConnectionState::Idle => {
            let mut c = theme.text_muted;
            c[3] = 0.28;
            c
        }
        ConnectionState::Connecting => theme.status_connecting,
        ConnectionState::Streaming => theme.status_streaming,
        ConnectionState::WaitingForInput => theme.status_waiting,
        ConnectionState::Disconnected(_) => theme.status_disconnected,
    }
}
