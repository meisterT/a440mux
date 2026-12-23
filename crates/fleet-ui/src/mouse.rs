//! Mouse input: clicks and scrolling in the app itself, and reports to remote programs.

use fleet_core::{SessionId, ViewMode, query_launcher};
use fleet_vt::{MouseAction, MouseButton as VtButton, MouseInput, ScrollAction};
use winit::event::{MouseButton, MouseScrollDelta};
use winit::keyboard::{Key, NamedKey};

use crate::keymap::{encode_key_for_session, ghostty_mods};
use crate::layout::FILMSTRIP_ROW_H;
use crate::{FleetApp, InputFocus};

/// A button that was pressed in a program and not released yet. The program gets all further
/// events of the button, wherever the pointer goes.
#[derive(Debug, Copy, Clone)]
pub(crate) struct MouseGrab {
    session_id: SessionId,
    button: MouseButton,
}

fn vt_button(button: MouseButton) -> Option<VtButton> {
    match button {
        MouseButton::Left => Some(VtButton::Left),
        MouseButton::Middle => Some(VtButton::Middle),
        MouseButton::Right => Some(VtButton::Right),
        _ => None,
    }
}

/// Add to `sum` and take the whole part out of it.
fn take_whole(sum: &mut f32, add: f32) -> isize {
    *sum += add;
    let whole = sum.trunc();
    *sum -= whole;
    whole as isize
}

impl FleetApp {
    pub(crate) fn mouse_moved(&mut self, x: f32, y: f32) {
        self.cursor_pos = (x, y);
        if let Some(grab) = self.mouse_grab {
            self.report_mouse(grab.session_id, MouseAction::Motion, vt_button(grab.button));
        } else if let Some(id) = self.mouse_program() {
            self.report_mouse(id, MouseAction::Motion, None);
        }
        if let Some(sel) = self.selection
            && sel.dragging
            && let Some(layout) = &self.last_layout
            && let Some(pane) = layout.panes.iter().find(|p| p.session_id == sel.session_id)
        {
            let cell = self.pixel_to_cell(pane, x, y);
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

    pub(crate) fn mouse_pressed(&mut self, button: MouseButton) {
        match button {
            MouseButton::Left => self.handle_click(),
            MouseButton::Middle | MouseButton::Right => {
                if self.is_modal_open() {
                    return;
                }
                if self.grab_mouse(button) {
                    self.input_focus = InputFocus::Terminal;
                } else if button == MouseButton::Middle
                    && self.input_focus == InputFocus::Terminal
                    && let Some(id) = self.pane_content_at_cursor()
                {
                    self.fleet.focused = Some(id);
                    self.paste_clipboard_to_targets(&[id], true);
                }
            }
            _ => return,
        }
        self.request_redraw();
    }

    pub(crate) fn mouse_released(&mut self, button: MouseButton) {
        if let Some(grab) = self.mouse_grab
            && grab.button == button
        {
            self.mouse_grab = None;
            self.report_mouse(grab.session_id, MouseAction::Release, vt_button(button));
        }
        if button == MouseButton::Left
            && let Some(sel) = &mut self.selection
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

    /// The pane whose terminal area is under the pointer.
    fn pane_content_at_cursor(&self) -> Option<SessionId> {
        let (mx, my) = self.cursor_pos;
        let layout = self.last_layout.as_ref()?;
        let pane = layout.panes.iter().find(|p| p.content.contains(mx, my))?;
        Some(pane.session_id)
    }

    /// The pane under the pointer, if its program wants mouse events. As in other terminals,
    /// holding Shift keeps them from it, to select text for example.
    pub(crate) fn mouse_program(&self) -> Option<SessionId> {
        if self.is_modal_open() || self.modifiers.shift_key() {
            return None;
        }
        let id = self.pane_content_at_cursor()?;
        let inner = self.fleet.session(id)?.inner.lock().unwrap();
        (inner.handle.is_some() && inner.terminal.is_mouse_tracking()).then_some(id)
    }

    /// Pass a button press on to the program under the pointer. Returns whether there is one.
    pub(crate) fn grab_mouse(&mut self, button: MouseButton) -> bool {
        let Some(session_id) = self.mouse_program() else {
            return false;
        };
        self.fleet.focused = Some(session_id);
        self.selection = None;
        // While a button is held, others are ignored.
        if self.mouse_grab.is_none() {
            self.mouse_grab = Some(MouseGrab { session_id, button });
            self.report_mouse(session_id, MouseAction::Press, vt_button(button));
        }
        true
    }

    /// Send a mouse event at the pointer's position to one session, never to the broadcast
    /// targets: the same place can mean something else on another host.
    fn report_mouse(&self, id: SessionId, action: MouseAction, button: Option<VtButton>) {
        let pane = self
            .last_layout
            .as_ref()
            .and_then(|l| l.panes.iter().find(|p| p.session_id == id));
        let (Some(pane), Some(session)) = (pane, self.fleet.session(id)) else {
            return;
        };
        let mut inner = session.inner.lock().unwrap();
        let (cols, rows) = (inner.terminal.cols(), inner.terminal.rows());
        let in_cells = |px: f32, cell: f32, count: u16| {
            (px / cell.max(1.0)).clamp(0.0, (f32::from(count) - 0.01).max(0.0))
        };
        let input = MouseInput {
            action,
            button,
            mods: ghostty_mods(self.modifiers),
            position: (
                in_cells(
                    self.cursor_pos.0 - pane.content.x,
                    self.atlas.cell_width,
                    cols,
                ),
                in_cells(
                    self.cursor_pos.1 - pane.content.y,
                    self.atlas.cell_height,
                    rows,
                ),
            ),
        };
        let bytes = inner.terminal.encode_mouse(&input).unwrap_or_default();
        drop(inner);
        self.fleet.send_raw_bytes_to(id, &bytes);
    }

    pub(crate) fn mouse_wheel(&mut self, delta: MouseScrollDelta) {
        // Down is positive. A notch of a wheel scrolls by three lines. Fine wheels and touchpads
        // send fractions, which add up.
        let (notches, lines): (isize, isize) = match delta {
            MouseScrollDelta::LineDelta(_, y) => {
                self.scroll_pixel_accum = 0.0;
                (
                    -take_whole(&mut self.scroll_notch_accum, y),
                    -take_whole(&mut self.scroll_line_accum, y * 3.0),
                )
            }
            MouseScrollDelta::PixelDelta(p) => {
                let step = 12.0 * self.scale_factor.max(1.0);
                let ticks = take_whole(&mut self.scroll_pixel_accum, p.y as f32 / step);
                (-ticks, -ticks)
            }
        };
        if lines == 0 && notches == 0 {
            return;
        }
        let (mx, my) = self.cursor_pos;
        if !self.pending_challenges.is_empty() || self.login_dialog.is_some() || self.show_help {
            return;
        }
        if self.input_focus == InputFocus::Launcher {
            if self
                .launcher_modal_rect
                .map(|r| r.contains(mx, my))
                .unwrap_or(false)
            {
                let items_len = query_launcher(&self.fleet, &self.launcher_input.text).len();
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
            let visible_rows = ((strip.h - 12.0) / FILMSTRIP_ROW_H).floor().max(1.0) as usize;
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
                        .scroll_viewport(ScrollAction::Delta(lines));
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
            if self.mouse_program() == Some(id) {
                let button = if notches < 0 {
                    VtButton::WheelUp
                } else {
                    VtButton::WheelDown
                };
                for _ in 0..notches.unsigned_abs().min(5) {
                    self.report_mouse(id, MouseAction::Press, Some(button));
                }
            } else if s.is_alternate_screen() {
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
                    .scroll_viewport(ScrollAction::Delta(lines));
                if self.fleet.view_mode == ViewMode::Merge {
                    self.merge_dirty = true;
                    self.sync_page_after_merge = true;
                }
            }
        }
        self.request_redraw();
    }
}
