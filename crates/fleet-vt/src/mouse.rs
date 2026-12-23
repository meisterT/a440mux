//! Mouse reporting to programs that ask for it (xterm modes 9 and 1000 to 1016).

use std::ptr;

use ghostty_vt_sys as sys;

use crate::{VtError, check};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub struct MouseInput {
    pub action: MouseAction,
    /// The button that changed, or the one that is held during a motion.
    pub button: Option<MouseButton>,
    pub mods: sys::GhosttyMods,
    /// Column and row of the pointer. The fraction says where in the cell it is.
    pub position: (f32, f32),
}

pub(crate) struct Screen {
    pub cols: u16,
    pub rows: u16,
    pub cell_px: (u32, u32),
    /// The program wants pixel positions (mode 1016), so every motion counts.
    pub reports_pixels: bool,
}

pub(crate) struct MouseEncoder {
    encoder: sys::GhosttyMouseEncoder,
    event: sys::GhosttyMouseEvent,
    /// The cell of the last report. The library can keep track of this too, but before 1.0 it
    /// forgot the cell each time it was told the terminal's modes.
    last_cell: Option<(i32, i32)>,
}

impl MouseEncoder {
    pub(crate) fn new() -> Result<Self, VtError> {
        let mut new = Self {
            encoder: ptr::null_mut(),
            event: ptr::null_mut(),
            last_cell: None,
        };
        // SAFETY: both out pointers are valid. `Drop` frees whatever was created.
        unsafe {
            check(sys::ghostty_mouse_encoder_new(
                ptr::null(),
                &mut new.encoder,
            ))?;
            check(sys::ghostty_mouse_event_new(ptr::null(), &mut new.event))?;
        }
        Ok(new)
    }

    /// `terminal` must be a live handle.
    pub(crate) unsafe fn encode(
        &mut self,
        terminal: sys::GhosttyTerminal,
        screen: &Screen,
        input: &MouseInput,
    ) -> Result<Vec<u8>, VtError> {
        let cell = (
            input.position.0.floor() as i32,
            input.position.1.floor() as i32,
        );
        if input.action == MouseAction::Motion
            && self.last_cell == Some(cell)
            && !screen.reports_pixels
        {
            return Ok(Vec::new());
        }
        let (cell_w, cell_h) = screen.cell_px;
        let size = sys::GhosttyMouseEncoderSize {
            screen_width: u32::from(screen.cols) * cell_w,
            screen_height: u32::from(screen.rows) * cell_h,
            cell_width: cell_w,
            cell_height: cell_h,
            ..Default::default()
        };
        let event = sys::MouseInput {
            action: match input.action {
                MouseAction::Press => sys::GHOSTTY_MOUSE_ACTION_PRESS,
                MouseAction::Release => sys::GHOSTTY_MOUSE_ACTION_RELEASE,
                MouseAction::Motion => sys::GHOSTTY_MOUSE_ACTION_MOTION,
            },
            button: input.button.map(|b| match b {
                MouseButton::Left => sys::GHOSTTY_MOUSE_BUTTON_LEFT,
                MouseButton::Middle => sys::GHOSTTY_MOUSE_BUTTON_MIDDLE,
                MouseButton::Right => sys::GHOSTTY_MOUSE_BUTTON_RIGHT,
                MouseButton::WheelUp => sys::GHOSTTY_MOUSE_BUTTON_FOUR,
                MouseButton::WheelDown => sys::GHOSTTY_MOUSE_BUTTON_FIVE,
            }),
            mods: input.mods,
            position: sys::GhosttyMousePosition {
                x: input.position.0 * cell_w as f32,
                y: input.position.1 * cell_h as f32,
            },
        };
        let held = input.button.is_some() && input.action != MouseAction::Release;
        // Longer than any report: "\x1b[<" plus three numbers.
        let mut buf = [0u8; 64];
        let mut len = 0usize;
        // SAFETY: our handles are live, `terminal` is by contract, and `buf` is as long as we say.
        unsafe {
            check(sys::mouse_encoder_sync(self.encoder, terminal, &size, held))?;
            check(sys::mouse_event_set(self.event, &event))?;
            check(sys::ghostty_mouse_encoder_encode(
                self.encoder,
                self.event,
                buf.as_mut_ptr(),
                buf.len(),
                &mut len,
            ))?;
        }
        if len > 0 {
            self.last_cell = Some(cell);
        }
        Ok(buf[..len].to_vec())
    }
}

impl Drop for MouseEncoder {
    fn drop(&mut self) {
        // SAFETY: the handles are ours and not used afterwards.
        unsafe {
            if !self.event.is_null() {
                sys::ghostty_mouse_event_free(self.event);
            }
            if !self.encoder.is_null() {
                sys::ghostty_mouse_encoder_free(self.encoder);
            }
        }
    }
}
