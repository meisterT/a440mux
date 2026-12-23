//! The stable C API of libghostty-vt >= 1.0.

use std::ffi::{c_int, c_void};
use std::ptr;

use super::*;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct GhosttyTerminalModeConfig {
    pub mode: GhosttyMode,
    pub value: bool,
}

pub const GHOSTTY_TERMINAL_OPT_INVALID: GhosttyTerminalOption = 0;
pub const GHOSTTY_TERMINAL_OPT_USERDATA: GhosttyTerminalOption = 1;
pub const GHOSTTY_TERMINAL_OPT_WRITE_PTY: GhosttyTerminalOption = 2;
pub const GHOSTTY_TERMINAL_OPT_BELL: GhosttyTerminalOption = 3;
pub const GHOSTTY_TERMINAL_OPT_TITLE_CHANGED: GhosttyTerminalOption = 6;
pub const GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND: GhosttyTerminalOption = 12;
pub const GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND: GhosttyTerminalOption = 13;
pub const GHOSTTY_TERMINAL_OPT_COLOR_CURSOR: GhosttyTerminalOption = 14;
pub const GHOSTTY_TERMINAL_OPT_COLOR_PALETTE: GhosttyTerminalOption = 15;
pub const GHOSTTY_TERMINAL_OPT_PWD_CHANGED: GhosttyTerminalOption = 26;
pub const GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES: GhosttyTerminalOption = 28;
pub const GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES: GhosttyTerminalOption = 29;

pub const GHOSTTY_TERMINAL_DATA_MODE: GhosttyTerminalData = 37;

// ---- Style ----

pub type GhosttyStyleColorTag = u8;
pub const GHOSTTY_STYLE_COLOR_NONE: GhosttyStyleColorTag = 0;
pub const GHOSTTY_STYLE_COLOR_PALETTE: GhosttyStyleColorTag = 1;
pub const GHOSTTY_STYLE_COLOR_RGB: GhosttyStyleColorTag = 2;

#[repr(C)]
#[derive(Copy, Clone)]
pub union GhosttyStyleColorValue {
    pub palette: GhosttyColorPaletteIndex,
    pub rgb: GhosttyColorRgb,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyStyleColor {
    pub tag: u8,
    pub value: GhosttyStyleColorValue,
}

pub type GhosttyStyleFlags = u16;
pub const GHOSTTY_STYLE_FLAG_BOLD: GhosttyStyleFlags = 1 << 0;
pub const GHOSTTY_STYLE_FLAG_ITALIC: GhosttyStyleFlags = 1 << 1;
pub const GHOSTTY_STYLE_FLAG_FAINT: GhosttyStyleFlags = 1 << 2;
pub const GHOSTTY_STYLE_FLAG_BLINK: GhosttyStyleFlags = 1 << 3;
pub const GHOSTTY_STYLE_FLAG_INVERSE: GhosttyStyleFlags = 1 << 4;
pub const GHOSTTY_STYLE_FLAG_INVISIBLE: GhosttyStyleFlags = 1 << 5;
pub const GHOSTTY_STYLE_FLAG_STRIKETHROUGH: GhosttyStyleFlags = 1 << 6;
pub const GHOSTTY_STYLE_FLAG_OVERLINE: GhosttyStyleFlags = 1 << 7;
pub const GHOSTTY_STYLE_UNDERLINE_SHIFT: u32 = 8;
pub const GHOSTTY_STYLE_UNDERLINE_MASK: GhosttyStyleFlags = 0x7 << 8;

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyStyle {
    pub fg_color: GhosttyStyleColor,
    pub bg_color: GhosttyStyleColor,
    pub underline_color: GhosttyStyleColor,
    pub flags: GhosttyStyleFlags,
    pub reserved: u16,
}

impl Default for GhosttyStyle {
    fn default() -> Self {
        let none = GhosttyStyleColor {
            tag: GHOSTTY_STYLE_COLOR_NONE,
            value: GhosttyStyleColorValue {
                rgb: GhosttyColorRgb::default(),
            },
        };
        Self {
            fg_color: none,
            bg_color: none,
            underline_color: none,
            flags: 0,
            reserved: 0,
        }
    }
}

pub const GHOSTTY_RENDER_STATE_DATA_COLORS: GhosttyRenderStateData = 19;
pub const GHOSTTY_RENDER_STATE_OPT_INVALID: GhosttyRenderStateOption = 0;
pub const GHOSTTY_RENDER_STATE_OPT_DIRTY: GhosttyRenderStateOption = 1;
pub const GHOSTTY_RENDER_STATE_ROW_OPT_INVALID: GhosttyRenderStateRowOption = 0;
pub const GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY: GhosttyRenderStateRowOption = 1;

pub type GhosttyFormatterOption = c_int;
pub const GHOSTTY_FORMATTER_OPT_INVALID: GhosttyFormatterOption = 0;
pub const GHOSTTY_FORMATTER_OPT_EMIT: GhosttyFormatterOption = 1;
pub const GHOSTTY_FORMATTER_OPT_UNWRAP: GhosttyFormatterOption = 2;
pub const GHOSTTY_FORMATTER_OPT_TRIM: GhosttyFormatterOption = 3;
pub const GHOSTTY_FORMATTER_OPT_SELECTION: GhosttyFormatterOption = 4;
pub const GHOSTTY_FORMATTER_OPT_EXTRAS: GhosttyFormatterOption = 5;

pub const GHOSTTY_MOUSE_ENCODER_OPT_SIZE: c_int = 3;
pub const GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED: c_int = 4;

unsafe extern "C" {
    pub fn ghostty_terminal_new(
        allocator: *const GhosttyAllocator,
        terminal: *mut GhosttyTerminal,
        cols: u16,
        rows: u16,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_scroll_viewport(
        terminal: GhosttyTerminal,
        behavior: GhosttyTerminalScrollViewport,
    ) -> GhosttyResult;
    pub fn ghostty_formatter_terminal_new(
        allocator: *const GhosttyAllocator,
        formatter: *mut GhosttyFormatter,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_formatter_set(
        formatter: GhosttyFormatter,
        option: GhosttyFormatterOption,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_key_encoder_set_from_terminal(
        encoder: GhosttyKeyEncoder,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_key_event_set_action(
        event: GhosttyKeyEvent,
        action: GhosttyKeyAction,
    ) -> GhosttyResult;
    pub fn ghostty_key_event_set_key(event: GhosttyKeyEvent, key: GhosttyKey) -> GhosttyResult;
    pub fn ghostty_key_event_set_mods(event: GhosttyKeyEvent, mods: GhosttyMods) -> GhosttyResult;
    pub fn ghostty_key_event_set_consumed_mods(
        event: GhosttyKeyEvent,
        consumed_mods: GhosttyMods,
    ) -> GhosttyResult;
    pub fn ghostty_key_event_set_utf8(event: GhosttyKeyEvent, utf8: GhosttyString)
    -> GhosttyResult;
    pub fn ghostty_key_event_set_unshifted_codepoint(
        event: GhosttyKeyEvent,
        codepoint: u32,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_encoder_set(
        encoder: GhosttyMouseEncoder,
        option: c_int,
        value: *const c_void,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_encoder_set_from_terminal(
        encoder: GhosttyMouseEncoder,
        terminal: GhosttyTerminal,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_event_set_action(
        event: GhosttyMouseEvent,
        action: GhosttyMouseAction,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_event_set_button(
        event: GhosttyMouseEvent,
        button: GhosttyMouseButton,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_event_clear_button(event: GhosttyMouseEvent) -> GhosttyResult;
    pub fn ghostty_mouse_event_set_mods(
        event: GhosttyMouseEvent,
        mods: GhosttyMods,
    ) -> GhosttyResult;
    pub fn ghostty_mouse_event_set_position(
        event: GhosttyMouseEvent,
        position: GhosttyMousePosition,
    ) -> GhosttyResult;
}

// ---- Version-independent helpers (same signatures as in `legacy.rs`) ----

/// Set how many lines of scrollback a terminal of `cols` columns keeps.
///
/// The library frees a whole page as soon as the limit is exceeded, which leaves up to a page less
/// than the limit (its documentation claims the opposite). Add a page so `lines` always remain.
///
/// # Safety
/// `terminal` must be a live terminal handle.
unsafe fn set_scrollback_lines(
    terminal: GhosttyTerminal,
    lines: usize,
    cols: u16,
) -> GhosttyResult {
    let limit = match lines {
        0 => 0,
        _ => lines.saturating_add(PAGE_BYTES / row_bytes(cols)),
    };
    unsafe {
        ghostty_terminal_set(
            terminal,
            GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
            (&limit as *const usize).cast(),
        )
    }
}

/// Create a terminal that keeps at least `max_scrollback` lines, and at most about two pages more.
/// Resize it with [`terminal_resize`] to keep it that way.
///
/// # Safety
/// `out` must be valid for writes.
pub unsafe fn terminal_new(
    out: *mut GhosttyTerminal,
    cols: u16,
    rows: u16,
    max_scrollback: usize,
) -> GhosttyResult {
    // The library stops at whichever limit it reaches first, and its default byte limit is only
    // 10,000. The line limit should decide, so the byte limit is just a backstop against lines
    // with extreme amounts of styling, sized for panes much wider than any screen.
    const BACKSTOP_COLS: u16 = 1000;
    let max_bytes = scrollback_bytes(max_scrollback, cols.max(BACKSTOP_COLS));
    unsafe {
        let mut res = ghostty_terminal_new(ptr::null(), out, cols, rows);
        if res != GHOSTTY_SUCCESS {
            return res;
        }
        res = ghostty_terminal_set(
            *out,
            GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
            (&max_bytes as *const usize).cast(),
        );
        if res == GHOSTTY_SUCCESS {
            res = set_scrollback_lines(*out, max_scrollback, cols);
        }
        if res != GHOSTTY_SUCCESS {
            ghostty_terminal_free(*out);
            *out = ptr::null_mut();
        }
        res
    }
}

/// Resize a terminal created by [`terminal_new`] with the same `max_scrollback`.
///
/// # Safety
/// `terminal` must be a live terminal handle.
pub unsafe fn terminal_resize(
    terminal: GhosttyTerminal,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    max_scrollback: usize,
) -> GhosttyResult {
    let mut old_cols = cols;
    unsafe {
        let _ = ghostty_terminal_get(
            terminal,
            GHOSTTY_TERMINAL_DATA_COLS,
            (&mut old_cols as *mut u16).cast(),
        );
        // Narrower pages hold more rows, so allow for the narrower of the two while resizing.
        let _ = set_scrollback_lines(terminal, max_scrollback, cols.min(old_cols));
        let res = ghostty_terminal_resize(terminal, cols, rows, cell_width_px, cell_height_px);
        if res == GHOSTTY_SUCCESS && cols > old_cols {
            let _ = set_scrollback_lines(terminal, max_scrollback, cols);
        }
        res
    }
}

/// # Safety
/// `terminal` must be a live terminal handle.
pub unsafe fn terminal_scroll_viewport(
    terminal: GhosttyTerminal,
    behavior: GhosttyTerminalScrollViewport,
) {
    unsafe {
        let _ = ghostty_terminal_scroll_viewport(terminal, behavior);
    }
}

/// Whether `mode` is set; `false` if the library does not know it.
///
/// # Safety
/// `terminal` must be a live terminal handle.
pub unsafe fn terminal_mode(terminal: GhosttyTerminal, mode: GhosttyMode) -> bool {
    let mut cfg = GhosttyTerminalModeConfig { mode, value: false };
    let res = unsafe {
        ghostty_terminal_get(
            terminal,
            GHOSTTY_TERMINAL_DATA_MODE,
            (&mut cfg as *mut GhosttyTerminalModeConfig).cast(),
        )
    };
    res == GHOSTTY_SUCCESS && cfg.value
}

/// # Safety
/// `state` must be a live render state handle.
pub unsafe fn render_state_colors(
    state: GhosttyRenderState,
    out: &mut GhosttyRenderStateColors,
) -> GhosttyResult {
    unsafe {
        ghostty_render_state_get(
            state,
            GHOSTTY_RENDER_STATE_DATA_COLORS,
            (out as *mut GhosttyRenderStateColors).cast(),
        )
    }
}

/// Attributes of the currently selected cell, or the defaults if it has no style.
///
/// # Safety
/// `cells` must be a live handle positioned on a cell.
pub unsafe fn cell_attributes(cells: GhosttyRenderStateRowCells) -> CellAttributes {
    let mut style = GhosttyStyle::default();
    let res = unsafe {
        ghostty_render_state_row_cells_get(
            cells,
            GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
            (&mut style as *mut GhosttyStyle).cast(),
        )
    };
    if res != GHOSTTY_SUCCESS {
        return CellAttributes::default();
    }
    let has = |flag: GhosttyStyleFlags| style.flags & flag != 0;
    CellAttributes {
        bold: has(GHOSTTY_STYLE_FLAG_BOLD),
        italic: has(GHOSTTY_STYLE_FLAG_ITALIC),
        faint: has(GHOSTTY_STYLE_FLAG_FAINT),
        inverse: has(GHOSTTY_STYLE_FLAG_INVERSE),
        invisible: has(GHOSTTY_STYLE_FLAG_INVISIBLE),
        underline: has(GHOSTTY_STYLE_UNDERLINE_MASK),
        strikethrough: has(GHOSTTY_STYLE_FLAG_STRIKETHROUGH),
    }
}

/// Create a formatter that emits trimmed plain text.
///
/// # Safety
/// `out` must be valid for writes and `terminal` a live terminal handle that outlives the formatter.
pub unsafe fn plain_formatter_new(
    out: *mut GhosttyFormatter,
    terminal: GhosttyTerminal,
    unwrap: bool,
) -> GhosttyResult {
    unsafe {
        let res = ghostty_formatter_terminal_new(ptr::null(), out, terminal);
        if res != GHOSTTY_SUCCESS || !unwrap {
            return res;
        }
        let res = ghostty_formatter_set(
            *out,
            GHOSTTY_FORMATTER_OPT_UNWRAP,
            (&unwrap as *const bool).cast(),
        );
        if res != GHOSTTY_SUCCESS {
            ghostty_formatter_free(*out);
            *out = ptr::null_mut();
        }
        res
    }
}

/// Copy the terminal's keyboard modes into the encoder.
///
/// # Safety
/// Both handles must be live.
pub unsafe fn key_encoder_sync(
    encoder: GhosttyKeyEncoder,
    terminal: GhosttyTerminal,
) -> GhosttyResult {
    unsafe { ghostty_key_encoder_set_from_terminal(encoder, terminal) }
}

/// Describe a key press. `input.utf8` must stay alive until the event has been encoded.
///
/// # Safety
/// `event` must be a live key event handle.
pub unsafe fn key_event_set(event: GhosttyKeyEvent, input: &KeyInput) -> GhosttyResult {
    let utf8 = GhosttyString {
        ptr: input.utf8.map_or(ptr::null(), str::as_ptr),
        len: input.utf8.map_or(0, str::len),
    };
    unsafe {
        for res in [
            ghostty_key_event_set_action(event, input.action),
            ghostty_key_event_set_key(event, input.key),
            ghostty_key_event_set_mods(event, input.mods),
            ghostty_key_event_set_consumed_mods(event, input.consumed_mods),
            ghostty_key_event_set_utf8(event, utf8),
            ghostty_key_event_set_unshifted_codepoint(event, input.unshifted_codepoint),
        ] {
            if res != GHOSTTY_SUCCESS {
                return res;
            }
        }
    }
    GHOSTTY_SUCCESS
}

/// Copy the terminal's mouse modes, the screen size and the button state into the encoder.
///
/// # Safety
/// Both handles must be live.
pub unsafe fn mouse_encoder_sync(
    encoder: GhosttyMouseEncoder,
    terminal: GhosttyTerminal,
    size: &GhosttyMouseEncoderSize,
    button_held: bool,
) -> GhosttyResult {
    unsafe {
        for res in [
            ghostty_mouse_encoder_set_from_terminal(encoder, terminal),
            ghostty_mouse_encoder_set(
                encoder,
                GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (size as *const GhosttyMouseEncoderSize).cast(),
            ),
            ghostty_mouse_encoder_set(
                encoder,
                GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
                (&button_held as *const bool).cast(),
            ),
        ] {
            if res != GHOSTTY_SUCCESS {
                return res;
            }
        }
        GHOSTTY_SUCCESS
    }
}

/// Describe a mouse event.
///
/// # Safety
/// `event` must be a live mouse event handle.
pub unsafe fn mouse_event_set(event: GhosttyMouseEvent, input: &MouseInput) -> GhosttyResult {
    unsafe {
        let button = match input.button {
            Some(button) => ghostty_mouse_event_set_button(event, button),
            None => ghostty_mouse_event_clear_button(event),
        };
        for res in [
            button,
            ghostty_mouse_event_set_action(event, input.action),
            ghostty_mouse_event_set_mods(event, input.mods),
            ghostty_mouse_event_set_position(event, input.position),
        ] {
            if res != GHOSTTY_SUCCESS {
                return res;
            }
        }
        GHOSTTY_SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_layout_matches_abi() {
        assert_eq!(std::mem::size_of::<GhosttyStyleColor>(), 4);
        assert_eq!(std::mem::size_of::<GhosttyStyle>(), 16);
    }
}
