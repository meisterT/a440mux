//! The C API of Ghostty's main branch before libghostty-vt 1.0 (last checked against
//! ghostty commit 4c725242b, which reports itself as 0.1.0-dev).

use std::ffi::{c_char, c_int};
use std::ptr;

use super::*;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct GhosttyTerminalOptions {
    pub cols: u16,
    pub rows: u16,
    pub max_scrollback: usize,
}

pub const GHOSTTY_TERMINAL_OPT_USERDATA: GhosttyTerminalOption = 0;
pub const GHOSTTY_TERMINAL_OPT_WRITE_PTY: GhosttyTerminalOption = 1;
pub const GHOSTTY_TERMINAL_OPT_BELL: GhosttyTerminalOption = 2;
pub const GHOSTTY_TERMINAL_OPT_TITLE_CHANGED: GhosttyTerminalOption = 5;
pub const GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND: GhosttyTerminalOption = 11;
pub const GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND: GhosttyTerminalOption = 12;
pub const GHOSTTY_TERMINAL_OPT_COLOR_CURSOR: GhosttyTerminalOption = 13;
pub const GHOSTTY_TERMINAL_OPT_COLOR_PALETTE: GhosttyTerminalOption = 14;
pub const GHOSTTY_TERMINAL_OPT_PWD_CHANGED: GhosttyTerminalOption = 25;

// ---- Style ----

pub type GhosttyStyleColorTag = c_int;
pub const GHOSTTY_STYLE_COLOR_NONE: GhosttyStyleColorTag = 0;
pub const GHOSTTY_STYLE_COLOR_PALETTE: GhosttyStyleColorTag = 1;
pub const GHOSTTY_STYLE_COLOR_RGB: GhosttyStyleColorTag = 2;

#[repr(C)]
#[derive(Copy, Clone)]
pub union GhosttyStyleColorValue {
    pub palette: GhosttyColorPaletteIndex,
    pub rgb: GhosttyColorRgb,
    pub _padding: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyStyleColor {
    pub tag: GhosttyStyleColorTag,
    pub value: GhosttyStyleColorValue,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyStyle {
    pub size: usize,
    pub fg_color: GhosttyStyleColor,
    pub bg_color: GhosttyStyleColor,
    pub underline_color: GhosttyStyleColor,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub underline: c_int,
}

impl Default for GhosttyStyle {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            fg_color: GhosttyStyleColor {
                tag: GHOSTTY_STYLE_COLOR_NONE,
                value: GhosttyStyleColorValue { _padding: 0 },
            },
            bg_color: GhosttyStyleColor {
                tag: GHOSTTY_STYLE_COLOR_NONE,
                value: GhosttyStyleColorValue { _padding: 0 },
            },
            underline_color: GhosttyStyleColor {
                tag: GHOSTTY_STYLE_COLOR_NONE,
                value: GhosttyStyleColorValue { _padding: 0 },
            },
            bold: false,
            italic: false,
            faint: false,
            blink: false,
            inverse: false,
            invisible: false,
            strikethrough: false,
            overline: false,
            underline: 0,
        }
    }
}

pub const GHOSTTY_RENDER_STATE_OPT_DIRTY: GhosttyRenderStateOption = 0;
pub const GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY: GhosttyRenderStateRowOption = 0;

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyFormatterScreenExtra {
    pub size: usize,
    pub cursor: bool,
    pub style: bool,
    pub hyperlink: bool,
    pub protection: bool,
    pub kitty_keyboard: bool,
    pub charsets: bool,
}

impl Default for GhosttyFormatterScreenExtra {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            cursor: false,
            style: false,
            hyperlink: false,
            protection: false,
            kitty_keyboard: false,
            charsets: false,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyFormatterTerminalExtra {
    pub size: usize,
    pub palette: bool,
    pub modes: bool,
    pub scrolling_region: bool,
    pub tabstops: bool,
    pub pwd: bool,
    pub keyboard: bool,
    pub screen: GhosttyFormatterScreenExtra,
}

impl Default for GhosttyFormatterTerminalExtra {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            palette: false,
            modes: false,
            scrolling_region: false,
            tabstops: false,
            pwd: false,
            keyboard: false,
            screen: GhosttyFormatterScreenExtra::default(),
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct GhosttyFormatterTerminalOptions {
    pub size: usize,
    pub emit: GhosttyFormatterFormat,
    pub unwrap: bool,
    pub trim: bool,
    pub extra: GhosttyFormatterTerminalExtra,
    pub selection: *const GhosttySelection,
}

impl Default for GhosttyFormatterTerminalOptions {
    fn default() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            emit: GHOSTTY_FORMATTER_FORMAT_PLAIN,
            unwrap: false,
            trim: true,
            extra: GhosttyFormatterTerminalExtra::default(),
            selection: std::ptr::null(),
        }
    }
}

pub const GHOSTTY_MOUSE_ENCODER_OPT_SIZE: c_int = 2;
pub const GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED: c_int = 3;

unsafe extern "C" {
    pub fn ghostty_terminal_new(
        allocator: *const GhosttyAllocator,
        terminal: *mut GhosttyTerminal,
        options: GhosttyTerminalOptions,
    ) -> GhosttyResult;
    pub fn ghostty_terminal_scroll_viewport(
        terminal: GhosttyTerminal,
        behavior: GhosttyTerminalScrollViewport,
    );
    pub fn ghostty_terminal_mode_get(
        terminal: GhosttyTerminal,
        mode: GhosttyMode,
        out_value: *mut bool,
    ) -> GhosttyResult;
    pub fn ghostty_render_state_colors_get(
        state: GhosttyRenderState,
        out_colors: *mut GhosttyRenderStateColors,
    ) -> GhosttyResult;
    pub fn ghostty_formatter_terminal_new(
        allocator: *const GhosttyAllocator,
        formatter: *mut GhosttyFormatter,
        terminal: GhosttyTerminal,
        options: GhosttyFormatterTerminalOptions,
    ) -> GhosttyResult;
    pub fn ghostty_key_encoder_setopt_from_terminal(
        encoder: GhosttyKeyEncoder,
        terminal: GhosttyTerminal,
    );
    pub fn ghostty_key_event_set_action(event: GhosttyKeyEvent, action: GhosttyKeyAction);
    pub fn ghostty_key_event_set_key(event: GhosttyKeyEvent, key: GhosttyKey);
    pub fn ghostty_key_event_set_mods(event: GhosttyKeyEvent, mods: GhosttyMods);
    pub fn ghostty_key_event_set_consumed_mods(event: GhosttyKeyEvent, consumed_mods: GhosttyMods);
    pub fn ghostty_key_event_set_utf8(event: GhosttyKeyEvent, utf8: *const c_char, len: usize);
    pub fn ghostty_key_event_set_unshifted_codepoint(event: GhosttyKeyEvent, codepoint: u32);
    pub fn ghostty_mouse_encoder_setopt(
        encoder: GhosttyMouseEncoder,
        option: c_int,
        value: *const c_void,
    );
    pub fn ghostty_mouse_encoder_setopt_from_terminal(
        encoder: GhosttyMouseEncoder,
        terminal: GhosttyTerminal,
    );
    pub fn ghostty_mouse_event_set_action(event: GhosttyMouseEvent, action: GhosttyMouseAction);
    pub fn ghostty_mouse_event_set_button(event: GhosttyMouseEvent, button: GhosttyMouseButton);
    pub fn ghostty_mouse_event_clear_button(event: GhosttyMouseEvent);
    pub fn ghostty_mouse_event_set_mods(event: GhosttyMouseEvent, mods: GhosttyMods);
    pub fn ghostty_mouse_event_set_position(
        event: GhosttyMouseEvent,
        position: GhosttyMousePosition,
    );
}

// ---- Version-independent helpers (same signatures as in `v1.rs`) ----

/// Create a terminal that keeps at least `max_scrollback` lines while it is no wider than
/// 200 columns (or `cols`, if that is more). Narrower terminals keep more.
///
/// # Safety
/// `out` must be valid for writes.
pub unsafe fn terminal_new(
    out: *mut GhosttyTerminal,
    cols: u16,
    rows: u16,
    max_scrollback: usize,
) -> GhosttyResult {
    // Despite its documentation, this API's limit is in bytes, and it cannot be changed later.
    // Panes start at 80 columns and are resized to fit the window, so allow for a wide one.
    const BUDGET_COLS: u16 = 200;
    let opts = GhosttyTerminalOptions {
        cols,
        rows,
        max_scrollback: scrollback_bytes(max_scrollback, cols.max(BUDGET_COLS)),
    };
    unsafe { ghostty_terminal_new(ptr::null(), out, opts) }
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
    _max_scrollback: usize,
) -> GhosttyResult {
    unsafe { ghostty_terminal_resize(terminal, cols, rows, cell_width_px, cell_height_px) }
}

/// # Safety
/// `terminal` must be a live terminal handle.
pub unsafe fn terminal_scroll_viewport(
    terminal: GhosttyTerminal,
    behavior: GhosttyTerminalScrollViewport,
) {
    unsafe { ghostty_terminal_scroll_viewport(terminal, behavior) }
}

/// Whether `mode` is set; `false` if the library does not know it.
///
/// # Safety
/// `terminal` must be a live terminal handle.
pub unsafe fn terminal_mode(terminal: GhosttyTerminal, mode: GhosttyMode) -> bool {
    let mut value = false;
    let res = unsafe { ghostty_terminal_mode_get(terminal, mode, &mut value) };
    res == GHOSTTY_SUCCESS && value
}

/// # Safety
/// `state` must be a live render state handle.
pub unsafe fn render_state_colors(
    state: GhosttyRenderState,
    out: &mut GhosttyRenderStateColors,
) -> GhosttyResult {
    unsafe { ghostty_render_state_colors_get(state, out) }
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
    CellAttributes {
        bold: style.bold,
        italic: style.italic,
        faint: style.faint,
        inverse: style.inverse,
        invisible: style.invisible,
        underline: style.underline != 0,
        strikethrough: style.strikethrough,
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
    let opts = GhosttyFormatterTerminalOptions {
        unwrap,
        ..Default::default()
    };
    unsafe { ghostty_formatter_terminal_new(ptr::null(), out, terminal, opts) }
}

/// Copy the terminal's keyboard modes into the encoder.
///
/// # Safety
/// Both handles must be live.
pub unsafe fn key_encoder_sync(
    encoder: GhosttyKeyEncoder,
    terminal: GhosttyTerminal,
) -> GhosttyResult {
    unsafe { ghostty_key_encoder_setopt_from_terminal(encoder, terminal) };
    GHOSTTY_SUCCESS
}

/// Describe a key press. `input.utf8` must stay alive until the event has been encoded.
///
/// # Safety
/// `event` must be a live key event handle.
pub unsafe fn key_event_set(event: GhosttyKeyEvent, input: &KeyInput) -> GhosttyResult {
    unsafe {
        ghostty_key_event_set_action(event, input.action);
        ghostty_key_event_set_key(event, input.key);
        ghostty_key_event_set_mods(event, input.mods);
        ghostty_key_event_set_consumed_mods(event, input.consumed_mods);
        ghostty_key_event_set_utf8(
            event,
            input
                .utf8
                .map_or(ptr::null(), |s| s.as_ptr().cast::<c_char>()),
            input.utf8.map_or(0, str::len),
        );
        ghostty_key_event_set_unshifted_codepoint(event, input.unshifted_codepoint);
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
        ghostty_mouse_encoder_setopt_from_terminal(encoder, terminal);
        ghostty_mouse_encoder_setopt(
            encoder,
            GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
            (size as *const GhosttyMouseEncoderSize).cast(),
        );
        ghostty_mouse_encoder_setopt(
            encoder,
            GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,
            (&button_held as *const bool).cast(),
        );
        GHOSTTY_SUCCESS
    }
}

/// Describe a mouse event.
///
/// # Safety
/// `event` must be a live mouse event handle.
pub unsafe fn mouse_event_set(event: GhosttyMouseEvent, input: &MouseInput) -> GhosttyResult {
    unsafe {
        match input.button {
            Some(button) => ghostty_mouse_event_set_button(event, button),
            None => ghostty_mouse_event_clear_button(event),
        }
        ghostty_mouse_event_set_action(event, input.action);
        ghostty_mouse_event_set_mods(event, input.mods);
        ghostty_mouse_event_set_position(event, input.position);
        GHOSTTY_SUCCESS
    }
}
