//! Layout computation with Grid pagination / viewport virtualization, Focus + Filmstrip, Diff, and Zoom.

use fleet_core::{SessionId, ViewMode};

pub const TOP_HUD_HEIGHT: f32 = 36.0;
pub const BOTTOM_BAR_HEIGHT: f32 = 38.0;
pub const PANE_HEADER_HEIGHT: f32 = 28.0;
pub const FILMSTRIP_WIDTH: f32 = 248.0;
pub const FILMSTRIP_ROW_H: f32 = 46.0;
pub const PANE_GAP: f32 = 8.0;

/// Compute readable Grid page dimensions by capping default `max_cols`/`max_rows`
/// so panes stay at least ~40×8 cells unless the user explicitly passed CLI overrides.
#[allow(clippy::too_many_arguments)]
pub fn effective_grid_limits(
    width: f32,
    height: f32,
    cell_w: f32,
    cell_h: f32,
    max_cols: usize,
    max_rows: usize,
    explicit_cols: bool,
    explicit_rows: bool,
) -> (usize, usize) {
    let body_w = (width - 2.0 * PANE_GAP).max(1.0);
    let body_h = (height - TOP_HUD_HEIGHT - 2.0 * PANE_GAP).max(1.0);
    let min_pane_w = 30.0 * cell_w.max(1.0) + 24.0;
    let min_pane_h = 6.0 * cell_h.max(1.0) + PANE_HEADER_HEIGHT + 14.0;

    let cols = if explicit_cols {
        max_cols.max(1)
    } else {
        let fit = ((body_w + PANE_GAP) / (min_pane_w + PANE_GAP)).floor() as usize;
        max_cols.max(1).min(fit.max(1))
    };
    let rows = if explicit_rows {
        max_rows.max(1)
    } else {
        let fit = ((body_h + PANE_GAP) / (min_pane_h + PANE_GAP)).floor() as usize;
        max_rows.max(1).min(fit.max(1))
    };
    (cols, rows)
}

/// Compute the inner terminal content `(width, height)` in logical pixels for a single cell
/// in a `cols × rows` grid (used to keep Merge view PTYs at a stable 2×2 size).
pub fn grid_cell_content_size(
    width: f32,
    height: f32,
    cols: usize,
    rows: usize,
    show_bottom_bar: bool,
) -> (f32, f32) {
    let bottom_reserve = if show_bottom_bar {
        BOTTOM_BAR_HEIGHT
    } else {
        0.0
    };
    let body_w = (width - 2.0 * PANE_GAP).max(1.0);
    let body_h = (height - TOP_HUD_HEIGHT - bottom_reserve - 2.0 * PANE_GAP).max(1.0);
    let c = cols.max(1);
    let r = rows.max(1);
    let cell_w = ((body_w - PANE_GAP * (c.saturating_sub(1) as f32)) / c as f32).max(40.0);
    let cell_h = ((body_h - PANE_GAP * (r.saturating_sub(1) as f32)) / r as f32).max(40.0);
    let header_h = PANE_HEADER_HEIGHT.min(cell_h);
    (
        (cell_w - 22.0).max(1.0),
        (cell_h - header_h - 12.0).max(1.0),
    )
}

#[derive(Debug, Copy, Clone)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Debug, Copy, Clone)]
pub struct PaneLayout {
    pub session_id: SessionId,
    pub outer: Rect,
    pub header: Rect,
    pub content: Rect,
}

#[derive(Debug, Clone)]
pub struct FrameLayout {
    pub hud: Rect,
    pub body: Rect,
    pub bottom_bar: Option<Rect>,
    pub filmstrip: Option<Rect>,
    pub panes: Vec<PaneLayout>,
    pub current_page: usize,
    pub total_pages: usize,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_layout(
    width: f32,
    height: f32,
    view_mode: ViewMode,
    session_ids: &[SessionId],
    focused: Option<SessionId>,
    zoomed: Option<SessionId>,
    max_cols: usize,
    max_rows: usize,
    requested_page: usize,
    show_bottom_bar: bool,
) -> FrameLayout {
    let hud = Rect {
        x: 0.0,
        y: 0.0,
        w: width,
        h: TOP_HUD_HEIGHT,
    };
    let bottom_bar = show_bottom_bar.then(|| Rect {
        x: 0.0,
        y: (height - BOTTOM_BAR_HEIGHT).max(TOP_HUD_HEIGHT),
        w: width,
        h: BOTTOM_BAR_HEIGHT,
    });
    // Reserve space for the bottom bar when the Search Bar is open so lower panes' prompts stay visible.
    let bottom_reserve = if show_bottom_bar {
        BOTTOM_BAR_HEIGHT
    } else {
        0.0
    };
    let body = Rect {
        x: PANE_GAP,
        y: TOP_HUD_HEIGHT + PANE_GAP,
        w: (width - 2.0 * PANE_GAP).max(1.0),
        h: (height - TOP_HUD_HEIGHT - bottom_reserve - 2.0 * PANE_GAP).max(1.0),
    };

    if session_ids.is_empty() {
        return FrameLayout {
            hud,
            body,
            bottom_bar,
            filmstrip: None,
            panes: Vec::new(),
            current_page: 0,
            total_pages: 1,
        };
    }

    // Pane Zoom overrides Grid/Focus
    if let Some(z) = zoomed {
        return FrameLayout {
            hud,
            body,
            bottom_bar,
            filmstrip: None,
            panes: vec![make_pane(z, body)],
            current_page: 0,
            total_pages: 1,
        };
    }

    match view_mode {
        ViewMode::Grid | ViewMode::Merge => {
            let per_page = (max_cols.max(1) * max_rows.max(1)).max(1);
            let total_pages = session_ids.len().div_ceil(per_page).max(1);
            let current_page = requested_page.min(total_pages - 1);
            let start = current_page * per_page;
            let end = (start + per_page).min(session_ids.len());
            let visible = &session_ids[start..end];

            let n = visible.len();
            let max_c = max_cols.max(1);
            let max_r = max_rows.max(1);
            // When paginated, keep the grid cell geometry fixed to the full page size so flipping
            // to a partial last page doesn't resize every remote terminal in the fleet.
            let (cols, rows) = if total_pages > 1 {
                (max_c, max_r)
            } else {
                let min_cols = n.div_ceil(max_r).max(1);
                let cols = ((n as f32).sqrt().ceil() as usize).clamp(min_cols, max_c);
                let rows = n.div_ceil(cols).max(1);
                (cols, rows)
            };

            let cell_w =
                ((body.w - PANE_GAP * (cols.saturating_sub(1) as f32)) / cols as f32).max(40.0);
            let cell_h =
                ((body.h - PANE_GAP * (rows.saturating_sub(1) as f32)) / rows as f32).max(40.0);

            let mut panes = Vec::with_capacity(n);
            for (idx, &sid) in visible.iter().enumerate() {
                let c = idx % cols;
                let r = idx / cols;
                let outer = Rect {
                    x: body.x + c as f32 * (cell_w + PANE_GAP),
                    y: body.y + r as f32 * (cell_h + PANE_GAP),
                    w: cell_w,
                    h: cell_h,
                };
                panes.push(make_pane(sid, outer));
            }

            FrameLayout {
                hud,
                body,
                bottom_bar,
                filmstrip: None,
                panes,
                current_page,
                total_pages,
            }
        }
        ViewMode::FocusFilmstrip => {
            let strip_w = FILMSTRIP_WIDTH.min(body.w * 0.35);
            let filmstrip = Rect {
                x: body.x,
                y: body.y,
                w: strip_w,
                h: body.h,
            };
            let main_rect = Rect {
                x: body.x + strip_w + PANE_GAP,
                y: body.y,
                w: (body.w - strip_w - PANE_GAP).max(40.0),
                h: body.h,
            };
            let active = focused.unwrap_or(session_ids[0]);
            FrameLayout {
                hud,
                body,
                bottom_bar,
                filmstrip: Some(filmstrip),
                panes: vec![make_pane(active, main_rect)],
                current_page: 0,
                total_pages: 1,
            }
        }
    }
}

fn make_pane(session_id: SessionId, outer: Rect) -> PaneLayout {
    let header = Rect {
        x: outer.x,
        y: outer.y,
        w: outer.w,
        h: PANE_HEADER_HEIGHT.min(outer.h),
    };
    let content = Rect {
        x: outer.x + 12.0,
        y: outer.y + header.h + 6.0,
        w: (outer.w - 22.0).max(1.0),
        h: (outer.h - header.h - 12.0).max(1.0),
    };
    PaneLayout {
        session_id,
        outer,
        header,
        content,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_layout_respects_max_rows() {
        let ids: Vec<SessionId> = (0..8).map(SessionId).collect();
        let layout = compute_layout(
            1200.0,
            600.0,
            ViewMode::Grid,
            &ids,
            Some(SessionId(0)),
            None,
            4,
            2,
            0,
            false,
        );
        assert_eq!(layout.panes.len(), 8);
        let distinct_ys: std::collections::BTreeSet<i32> = layout
            .panes
            .iter()
            .map(|p| p.outer.y.round() as i32)
            .collect();
        assert_eq!(distinct_ys.len(), 2);
    }
}
