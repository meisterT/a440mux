mod mouse;
pub mod osc133;

use std::ffi::c_void;
use std::ptr;

use ghostty_vt_sys as sys;
use thiserror::Error;

use mouse::MouseEncoder;
pub use mouse::{MouseAction, MouseButton, MouseInput};
pub use osc133::{CommandPhase, Osc133Tracker, ShellIntegrationState};

#[derive(Debug, Error)]
pub enum VtError {
    #[error("libghostty-vt out of memory")]
    OutOfMemory,
    #[error("libghostty-vt invalid value")]
    InvalidValue,
    #[error("libghostty-vt out of space")]
    OutOfSpace,
    #[error("libghostty-vt no value")]
    NoValue,
    #[error("libghostty-vt unsupported")]
    Unsupported,
    #[error("libghostty-vt error code {0}")]
    Code(i32),
}

fn check(res: sys::GhosttyResult) -> Result<(), VtError> {
    match res {
        sys::GHOSTTY_SUCCESS => Ok(()),
        sys::GHOSTTY_OUT_OF_MEMORY => Err(VtError::OutOfMemory),
        sys::GHOSTTY_INVALID_VALUE => Err(VtError::InvalidValue),
        sys::GHOSTTY_OUT_OF_SPACE => Err(VtError::OutOfSpace),
        sys::GHOSTTY_NO_VALUE => Err(VtError::NoValue),
        sys::GHOSTTY_UNSUPPORTED => Err(VtError::Unsupported),
        other => Err(VtError::Code(other)),
    }
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn to_f32_rgba(self, alpha: f32) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            alpha,
        ]
    }
}

impl From<sys::GhosttyColorRgb> for Rgb {
    fn from(c: sys::GhosttyColorRgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

impl From<Rgb> for sys::GhosttyColorRgb {
    fn from(c: Rgb) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum DirtyState {
    Clean,
    Partial,
    Full,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CursorStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CellWidth {
    Narrow,
    Wide,
    SpacerTail,
    SpacerHead,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedCell {
    pub text: String,
    pub fg: Rgb,
    pub bg: Rgb,
    pub width: CellWidth,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

#[derive(Debug, Clone)]
pub struct RenderedRow {
    pub dirty: bool,
    pub cells: Vec<RenderedCell>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CursorSnapshot {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub style: CursorStyle,
    pub password_input: bool,
}

#[derive(Debug, Clone)]
pub struct RenderSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub dirty: DirtyState,
    /// [`Terminal::view_revision`] at the time of the snapshot.
    pub view_revision: u64,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
    pub cursor: CursorSnapshot,
    pub rows_data: Vec<RenderedRow>,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ScrollAction {
    Top,
    Bottom,
    Delta(isize),
    Row(usize),
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub struct ScrollbarState {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

unsafe extern "C" fn write_pty_trampoline(
    _terminal: sys::GhosttyTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    let out = unsafe { &mut *(userdata as *mut Vec<Vec<u8>>) };
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    out.push(bytes.to_vec());
}

/// Puts modes, margins, cursor shape and text attributes back to their defaults. Palette changes
/// and tab stops are left alone. Modes a library version does not know are ignored by it.
const RESET_MODES: &[u8] = concat!(
    "\x1b[2;4;20l\x1b[12h", // KAM, insert, linefeed; send/receive
    // 40 comes before 3: DECCOLM would clear the screen while mode 40 is on.
    "\x1b[?40l\x1b[?1;3;4;5;6;8;9;12;45;66;67;69l",
    "\x1b[?1000;1002;1003;1004;1005;1006;1015;1016l", // mouse and focus reporting
    "\x1b[?1039;1045;2004;2026;2027;2031;2033;2048;5522;9001l",
    "\x1b[?7;25;1007;1035;1036h", // on by default
    "\x1b[>4;0m",                 // modifyOtherKeys
    "\x1b[r",                     // scroll region
    "\x1b[0 q",                   // cursor shape
    "\x1b[0m\x1b(B\x1b)B\x0f",    // colours, character sets
)
.as_bytes();

/// Safe RAII wrapper around a `libghostty-vt` terminal instance and its render state.
pub struct Terminal {
    raw: sys::GhosttyTerminal,
    render_state: sys::GhosttyRenderState,
    row_iter: sys::GhosttyRenderStateRowIterator,
    row_cells: sys::GhosttyRenderStateRowCells,
    key_encoder: sys::GhosttyKeyEncoder,
    key_event: sys::GhosttyKeyEvent,
    // Heap-allocated raw pointer so libghostty-vt FFI callbacks can mutate the Vec without
    // violating Rust's `Box` `noalias` guarantees; reclaimed in `Drop` after `ghostty_terminal_free`.
    pty_replies: *mut Vec<Vec<u8>>,
    osc133: Osc133Tracker,
    default_fg: Rgb,
    default_bg: Rgb,
    default_cursor: Rgb,
    ansi16: Option<[Rgb; 16]>,
    max_scrollback: usize,
    cell_px: (u32, u32),
    /// Created with the first mouse event.
    mouse: Option<MouseEncoder>,
    text_revision: u64,
    view_revision: u64,
}

// SAFETY: A Terminal exclusively owns its opaque libghostty-vt handles and all mutating
// operations require `&mut self`. libghostty-vt instances have no thread-local affinity.
unsafe impl Send for Terminal {}

impl Terminal {
    /// `max_scrollback` is the number of lines that are guaranteed to be kept. The library frees
    /// memory in large pages, so usually some more are; 0 disables scrollback.
    pub fn new(cols: u16, rows: u16, max_scrollback: usize) -> Result<Self, VtError> {
        let mut raw: sys::GhosttyTerminal = ptr::null_mut();
        unsafe {
            check(sys::terminal_new(
                &mut raw,
                cols.max(1),
                rows.max(1),
                max_scrollback,
            ))?;
        }

        let mut render_state: sys::GhosttyRenderState = ptr::null_mut();
        let mut row_iter: sys::GhosttyRenderStateRowIterator = ptr::null_mut();
        let mut row_cells: sys::GhosttyRenderStateRowCells = ptr::null_mut();
        let mut key_encoder: sys::GhosttyKeyEncoder = ptr::null_mut();
        let mut key_event: sys::GhosttyKeyEvent = ptr::null_mut();

        unsafe {
            if let Err(e) = check(sys::ghostty_render_state_new(
                ptr::null(),
                &mut render_state,
            )) {
                sys::ghostty_terminal_free(raw);
                return Err(e);
            }
            if let Err(e) = check(sys::ghostty_render_state_row_iterator_new(
                ptr::null(),
                &mut row_iter,
            )) {
                sys::ghostty_render_state_free(render_state);
                sys::ghostty_terminal_free(raw);
                return Err(e);
            }
            if let Err(e) = check(sys::ghostty_render_state_row_cells_new(
                ptr::null(),
                &mut row_cells,
            )) {
                sys::ghostty_render_state_row_iterator_free(row_iter);
                sys::ghostty_render_state_free(render_state);
                sys::ghostty_terminal_free(raw);
                return Err(e);
            }
            if let Err(e) = check(sys::ghostty_key_encoder_new(ptr::null(), &mut key_encoder)) {
                sys::ghostty_render_state_row_cells_free(row_cells);
                sys::ghostty_render_state_row_iterator_free(row_iter);
                sys::ghostty_render_state_free(render_state);
                sys::ghostty_terminal_free(raw);
                return Err(e);
            }
            if let Err(e) = check(sys::ghostty_key_event_new(ptr::null(), &mut key_event)) {
                sys::ghostty_key_encoder_free(key_encoder);
                sys::ghostty_render_state_row_cells_free(row_cells);
                sys::ghostty_render_state_row_iterator_free(row_iter);
                sys::ghostty_render_state_free(render_state);
                sys::ghostty_terminal_free(raw);
                return Err(e);
            }
        }

        let default_fg = Rgb::new(0xc0, 0xca, 0xf5);
        let default_bg = Rgb::new(0x1a, 0x1b, 0x26);
        let default_cursor = Rgb::new(0x7a, 0xa2, 0xf7);

        let pty_replies: *mut Vec<Vec<u8>> = Box::into_raw(Box::default());
        unsafe {
            let _ = sys::ghostty_terminal_set(
                raw,
                sys::GHOSTTY_TERMINAL_OPT_USERDATA,
                pty_replies.cast(),
            );
            let cb: sys::GhosttyTerminalWritePtyFn = Some(write_pty_trampoline);
            let _ = sys::ghostty_terminal_set(
                raw,
                sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                cb.map(|f| f as *const c_void).unwrap_or(ptr::null()),
            );
        }

        let mut term = Self {
            raw,
            render_state,
            row_iter,
            row_cells,
            key_encoder,
            key_event,
            pty_replies,
            osc133: Osc133Tracker::new(),
            default_fg,
            default_bg,
            default_cursor,
            ansi16: None,
            max_scrollback,
            cell_px: (1, 1),
            mouse: None,
            text_revision: 0,
            view_revision: 0,
        };
        term.set_default_colors(default_fg, default_bg, default_cursor)?;
        Ok(term)
    }

    pub fn set_ansi_palette_16(&mut self, ansi16: [Rgb; 16]) -> Result<(), VtError> {
        self.ansi16 = Some(ansi16);
        let mut palette = [sys::GhosttyColorRgb::default(); 256];
        unsafe {
            sys::ghostty_color_palette_default(palette.as_mut_ptr());
            for (i, c) in ansi16.into_iter().enumerate() {
                palette[i] = c.into();
            }
            check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                palette.as_ptr().cast(),
            ))
        }
    }

    pub fn set_default_colors(&mut self, fg: Rgb, bg: Rgb, cursor: Rgb) -> Result<(), VtError> {
        self.default_fg = fg;
        self.default_bg = bg;
        self.default_cursor = cursor;
        let c_fg: sys::GhosttyColorRgb = fg.into();
        let c_bg: sys::GhosttyColorRgb = bg.into();
        let c_cur: sys::GhosttyColorRgb = cursor.into();
        unsafe {
            check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                (&c_fg as *const sys::GhosttyColorRgb).cast(),
            ))?;
            check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                (&c_bg as *const sys::GhosttyColorRgb).cast(),
            ))?;
            check(sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                (&c_cur as *const sys::GhosttyColorRgb).cast(),
            ))?;
        }
        Ok(())
    }

    /// Feed raw bytes from the SSH/PTY stream into libghostty-vt and update O(1) OSC 133 / prompt heuristics.
    pub fn write_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.osc133.feed(data);
        self.vt_write(data);
    }

    fn note_text_change(&mut self) {
        self.text_revision += 1;
        self.view_revision += 1;
    }

    /// Goes up whenever the text of the screen or the scrollback may have changed.
    pub fn text_revision(&self) -> u64 {
        self.text_revision
    }

    /// Goes up whenever the visible text may have changed, which includes scrolling.
    pub fn view_revision(&self) -> u64 {
        self.view_revision
    }

    fn vt_write(&mut self, data: &[u8]) {
        self.note_text_change();
        // SAFETY: `self.raw` is live and `data` is only read during the call.
        unsafe { sys::ghostty_terminal_vt_write(self.raw, data.as_ptr(), data.len()) }
    }

    /// Drain any pending terminal query responses (DSR `CSI 6 n`, DECRQM, OSC 10/11, etc.) to send back to the PTY.
    pub fn take_pty_replies(&mut self) -> Vec<Vec<u8>> {
        // SAFETY: `&mut self` guarantees exclusive access while libghostty-vt is not executing a callback.
        unsafe { std::mem::take(&mut *self.pty_replies) }
    }

    /// Get ready for a new shell on the same terminal after a reconnect.
    ///
    /// Whatever ran on the old connection had no chance to clean up, so undo the modes it may have
    /// left behind (alternate screen, bracketed paste, Kitty keyboard, ...). Unlike [`reset`],
    /// this keeps the scrollback and the visible text of the primary screen.
    ///
    /// [`reset`]: Self::reset
    pub fn prepare_for_reconnect(&mut self) {
        // CAN aborts an escape sequence that was cut off mid-way. The Kitty keyboard flags are a
        // stack per screen, so clear them on both; popping more than its depth empties it.
        self.vt_write(b"\x18\x1b[<99u");
        if self.is_alternate_screen() {
            // Only 1049 saved the primary screen's cursor; leaving through it without a saved
            // cursor would jump to the top left and let the new shell overwrite old output.
            if self.mode(1049) {
                self.vt_write(b"\x1b[?1049l");
            }
            self.vt_write(b"\x1b[?1047l\x1b[?47l\x1b[<99u");
        }

        // Resetting the margins and origin mode homes the cursor.
        let (x, y) = self.cursor_position();
        self.vt_write(RESET_MODES);
        self.vt_write(format!("\x1b[{};{}H", y + 1, x + 1).as_bytes());

        // SAFETY: `&mut self` guarantees exclusive access while libghostty-vt is not executing a callback.
        unsafe { (*self.pty_replies).clear() };
        self.osc133.reset_transient();
    }

    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), VtError> {
        self.note_text_change();
        self.cell_px = (cell_width_px.max(1), cell_height_px.max(1));
        unsafe {
            check(sys::terminal_resize(
                self.raw,
                cols.max(1),
                rows.max(1),
                cell_width_px.max(1),
                cell_height_px.max(1),
                self.max_scrollback,
            ))
        }
    }

    pub fn reset(&mut self) {
        self.note_text_change();
        unsafe {
            sys::ghostty_terminal_reset(self.raw);
            (*self.pty_replies).clear();
        }
        self.osc133 = Osc133Tracker::new();
        let _ = self.set_default_colors(self.default_fg, self.default_bg, self.default_cursor);
        if let Some(p16) = self.ansi16 {
            let _ = self.set_ansi_palette_16(p16);
        }
    }

    pub fn scroll_viewport(&mut self, action: ScrollAction) {
        let behavior = match action {
            ScrollAction::Top => sys::GhosttyTerminalScrollViewport {
                tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_TOP,
                value: sys::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
            },
            ScrollAction::Bottom => sys::GhosttyTerminalScrollViewport {
                tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM,
                value: sys::GhosttyTerminalScrollViewportValue { _padding: [0; 2] },
            },
            ScrollAction::Delta(delta) => sys::GhosttyTerminalScrollViewport {
                tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA,
                value: sys::GhosttyTerminalScrollViewportValue { delta },
            },
            ScrollAction::Row(row) => sys::GhosttyTerminalScrollViewport {
                tag: sys::GHOSTTY_TERMINAL_SCROLL_VIEWPORT_ROW,
                value: sys::GhosttyTerminalScrollViewportValue { row },
            },
        };
        let before = self.scrollbar();
        unsafe {
            sys::terminal_scroll_viewport(self.raw, behavior);
        }
        if self.scrollbar() != before {
            self.view_revision += 1;
        }
    }

    pub fn cols(&self) -> u16 {
        let mut out: u16 = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_COLS,
                (&mut out as *mut u16).cast(),
            );
        }
        out
    }

    pub fn rows(&self) -> u16 {
        let mut out: u16 = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_ROWS,
                (&mut out as *mut u16).cast(),
            );
        }
        out
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        let mut x: u16 = 0;
        let mut y: u16 = 0;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_X,
                (&mut x as *mut u16).cast(),
            );
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_CURSOR_Y,
                (&mut y as *mut u16).cast(),
            );
        }
        (x, y)
    }

    pub fn is_alternate_screen(&self) -> bool {
        let mut screen: sys::GhosttyTerminalScreen = sys::GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
                (&mut screen as *mut sys::GhosttyTerminalScreen).cast(),
            );
        }
        screen == sys::GHOSTTY_TERMINAL_SCREEN_ALTERNATE
    }

    fn mode(&self, mode: sys::GhosttyMode) -> bool {
        // SAFETY: `self.raw` is live for as long as `self` is.
        unsafe { sys::terminal_mode(self.raw, mode) }
    }

    pub fn is_bracketed_paste(&self) -> bool {
        self.mode(sys::GHOSTTY_MODE_BRACKETED_PASTE)
    }

    /// Whether the running program wants to get mouse events.
    pub fn is_mouse_tracking(&self) -> bool {
        [9, 1000, 1002, 1003].into_iter().any(|m| self.mode(m))
    }

    /// Encode a mouse event the way the running program asked for. Empty if it does not want it.
    pub fn encode_mouse(&mut self, input: &MouseInput) -> Result<Vec<u8>, VtError> {
        let screen = mouse::Screen {
            cols: self.cols(),
            rows: self.rows(),
            cell_px: self.cell_px,
            reports_pixels: self.mode(1016),
        };
        let encoder = match &mut self.mouse {
            Some(encoder) => encoder,
            none => none.insert(MouseEncoder::new()?),
        };
        // SAFETY: `self.raw` is live for as long as `self` is.
        unsafe { encoder.encode(self.raw, &screen, input) }
    }

    pub fn scrollbar(&self) -> ScrollbarState {
        let mut sb = sys::GhosttyTerminalScrollbar::default();
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&mut sb as *mut sys::GhosttyTerminalScrollbar).cast(),
            );
        }
        ScrollbarState {
            total: sb.total,
            offset: sb.offset,
            len: sb.len,
        }
    }

    pub fn shell_integration(&self) -> &ShellIntegrationState {
        &self.osc133.integration
    }

    /// Format the full active screen + scrollback as plain UTF-8 text.
    pub fn plain_text(&self, unwrap: bool) -> Result<String, VtError> {
        let mut formatter: sys::GhosttyFormatter = ptr::null_mut();

        unsafe {
            check(sys::plain_formatter_new(&mut formatter, self.raw, unwrap))?;
            let mut out_ptr: *mut u8 = ptr::null_mut();
            let mut out_len: usize = 0;
            let res = sys::ghostty_formatter_format_alloc(
                formatter,
                ptr::null(),
                &mut out_ptr,
                &mut out_len,
            );
            sys::ghostty_formatter_free(formatter);
            check(res)?;

            if out_ptr.is_null() || out_len == 0 {
                return Ok(String::new());
            }
            let slice = std::slice::from_raw_parts(out_ptr, out_len);
            let s = String::from_utf8_lossy(slice).into_owned();
            sys::ghostty_free(ptr::null(), out_ptr, out_len);
            Ok(s)
        }
    }

    /// Update the incremental render state from the terminal and extract a renderable snapshot.
    pub fn snapshot(&mut self) -> Result<RenderSnapshot, VtError> {
        unsafe {
            check(sys::ghostty_render_state_update(
                self.render_state,
                self.raw,
            ))?;

            let mut cols: u16 = 0;
            let mut rows: u16 = 0;
            let mut dirty_raw: sys::GhosttyRenderStateDirty = sys::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
            check(sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_COLS,
                (&mut cols as *mut u16).cast(),
            ))?;
            check(sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_ROWS,
                (&mut rows as *mut u16).cast(),
            ))?;
            check(sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_DIRTY,
                (&mut dirty_raw as *mut sys::GhosttyRenderStateDirty).cast(),
            ))?;

            let dirty = match dirty_raw {
                sys::GHOSTTY_RENDER_STATE_DIRTY_FALSE => DirtyState::Clean,
                sys::GHOSTTY_RENDER_STATE_DIRTY_PARTIAL => DirtyState::Partial,
                _ => DirtyState::Full,
            };

            let mut colors = sys::GhosttyRenderStateColors::default();
            check(sys::render_state_colors(self.render_state, &mut colors))?;
            let default_fg = Rgb::from(colors.foreground);
            let default_bg = Rgb::from(colors.background);

            let mut cur_visible = false;
            let mut cur_has_vp = false;
            let mut cur_x: u16 = 0;
            let mut cur_y: u16 = 0;
            let mut cur_pw = false;
            let mut cur_style_raw: sys::GhosttyCursorStyle = sys::GHOSTTY_CURSOR_STYLE_BLOCK;

            let _ = sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_CURSOR_VISIBLE,
                (&mut cur_visible as *mut bool).cast(),
            );
            let _ = sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_HAS_VALUE,
                (&mut cur_has_vp as *mut bool).cast(),
            );
            if cur_has_vp {
                let _ = sys::ghostty_render_state_get(
                    self.render_state,
                    sys::GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_X,
                    (&mut cur_x as *mut u16).cast(),
                );
                let _ = sys::ghostty_render_state_get(
                    self.render_state,
                    sys::GHOSTTY_RENDER_STATE_DATA_CURSOR_VIEWPORT_Y,
                    (&mut cur_y as *mut u16).cast(),
                );
            }
            let _ = sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_CURSOR_VISUAL_STYLE,
                (&mut cur_style_raw as *mut sys::GhosttyCursorStyle).cast(),
            );
            let _ = sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_CURSOR_PASSWORD_INPUT,
                (&mut cur_pw as *mut bool).cast(),
            );

            let cur_style = match cur_style_raw {
                sys::GHOSTTY_CURSOR_STYLE_BAR => CursorStyle::Bar,
                sys::GHOSTTY_CURSOR_STYLE_UNDERLINE => CursorStyle::Underline,
                sys::GHOSTTY_CURSOR_STYLE_BLOCK_HOLLOW => CursorStyle::BlockHollow,
                _ => CursorStyle::Block,
            };

            check(sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&mut self.row_iter as *mut sys::GhosttyRenderStateRowIterator).cast(),
            ))?;

            let mut rows_data = Vec::with_capacity(rows as usize);
            let mut utf8_buf = [0u8; 64];

            while sys::ghostty_render_state_row_iterator_next(self.row_iter) {
                let mut row_dirty = false;
                let _ = sys::ghostty_render_state_row_get(
                    self.row_iter,
                    sys::GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY,
                    (&mut row_dirty as *mut bool).cast(),
                );

                check(sys::ghostty_render_state_row_get(
                    self.row_iter,
                    sys::GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                    (&mut self.row_cells as *mut sys::GhosttyRenderStateRowCells).cast(),
                ))?;

                let mut cells = Vec::with_capacity(cols as usize);
                while sys::ghostty_render_state_row_cells_next(self.row_cells) {
                    let mut raw_cell: sys::GhosttyCell = 0;
                    let _ = sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW,
                        (&mut raw_cell as *mut sys::GhosttyCell).cast(),
                    );

                    let mut wide_raw: sys::GhosttyCellWide = sys::GHOSTTY_CELL_WIDE_NARROW;
                    let _ = sys::ghostty_cell_get(
                        raw_cell,
                        sys::GHOSTTY_CELL_DATA_WIDE,
                        (&mut wide_raw as *mut sys::GhosttyCellWide).cast(),
                    );
                    let width = match wide_raw {
                        sys::GHOSTTY_CELL_WIDE_WIDE => CellWidth::Wide,
                        sys::GHOSTTY_CELL_WIDE_SPACER_TAIL => CellWidth::SpacerTail,
                        sys::GHOSTTY_CELL_WIDE_SPACER_HEAD => CellWidth::SpacerHead,
                        _ => CellWidth::Narrow,
                    };

                    let mut gbuf = sys::GhosttyBuffer {
                        ptr: utf8_buf.as_mut_ptr(),
                        cap: utf8_buf.len(),
                        len: 0,
                    };
                    let text = match sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                        (&mut gbuf as *mut sys::GhosttyBuffer).cast(),
                    ) {
                        sys::GHOSTTY_SUCCESS if gbuf.len > 0 => {
                            String::from_utf8_lossy(&utf8_buf[..gbuf.len]).into_owned()
                        }
                        sys::GHOSTTY_OUT_OF_SPACE if gbuf.len > 0 => {
                            let mut big = vec![0u8; gbuf.len];
                            let mut gbuf2 = sys::GhosttyBuffer {
                                ptr: big.as_mut_ptr(),
                                cap: big.len(),
                                len: 0,
                            };
                            if sys::ghostty_render_state_row_cells_get(
                                self.row_cells,
                                sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                                (&mut gbuf2 as *mut sys::GhosttyBuffer).cast(),
                            ) == sys::GHOSTTY_SUCCESS
                            {
                                String::from_utf8_lossy(&big[..gbuf2.len]).into_owned()
                            } else {
                                String::new()
                            }
                        }
                        _ => String::new(),
                    };

                    let mut fg_raw = sys::GhosttyColorRgb::default();
                    let fg = if sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,
                        (&mut fg_raw as *mut sys::GhosttyColorRgb).cast(),
                    ) == sys::GHOSTTY_SUCCESS
                    {
                        Rgb::from(fg_raw)
                    } else {
                        default_fg
                    };

                    let mut bg_raw = sys::GhosttyColorRgb::default();
                    let bg = if sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,
                        (&mut bg_raw as *mut sys::GhosttyColorRgb).cast(),
                    ) == sys::GHOSTTY_SUCCESS
                    {
                        Rgb::from(bg_raw)
                    } else {
                        default_bg
                    };

                    let mut has_styling = false;
                    let _ = sys::ghostty_render_state_row_cells_get(
                        self.row_cells,
                        sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_HAS_STYLING,
                        (&mut has_styling as *mut bool).cast(),
                    );

                    let attrs = if has_styling {
                        sys::cell_attributes(self.row_cells)
                    } else {
                        sys::CellAttributes::default()
                    };

                    let (final_fg, final_bg) = if attrs.inverse { (bg, fg) } else { (fg, bg) };

                    cells.push(RenderedCell {
                        text,
                        fg: final_fg,
                        bg: final_bg,
                        width,
                        bold: attrs.bold,
                        italic: attrs.italic,
                        faint: attrs.faint,
                        inverse: attrs.inverse,
                        invisible: attrs.invisible,
                        underline: attrs.underline,
                        strikethrough: attrs.strikethrough,
                    });
                }

                // Clear row dirty bit after consuming
                if row_dirty {
                    let clean = false;
                    let _ = sys::ghostty_render_state_row_set(
                        self.row_iter,
                        sys::GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY,
                        (&clean as *const bool).cast(),
                    );
                }

                rows_data.push(RenderedRow {
                    dirty: row_dirty,
                    cells,
                });
            }

            // Clear global dirty flag
            let clean_state = sys::GHOSTTY_RENDER_STATE_DIRTY_FALSE;
            let _ = sys::ghostty_render_state_set(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_OPT_DIRTY,
                (&clean_state as *const sys::GhosttyRenderStateDirty).cast(),
            );

            Ok(RenderSnapshot {
                cols,
                rows,
                dirty,
                view_revision: self.view_revision,
                default_fg,
                default_bg,
                cursor: CursorSnapshot {
                    x: cur_x,
                    y: cur_y,
                    visible: cur_visible && cur_has_vp,
                    style: cur_style,
                    password_input: cur_pw,
                },
                rows_data,
            })
        }
    }

    /// Encode a physical key event using libghostty-vt's key encoder (respecting Kitty keyboard protocol & DEC modes).
    pub fn encode_key(
        &mut self,
        key: sys::GhosttyKey,
        mods: sys::GhosttyMods,
        consumed_mods: sys::GhosttyMods,
        utf8: Option<&str>,
        unshifted_cp: Option<char>,
        repeat: bool,
    ) -> Result<Vec<u8>, VtError> {
        unsafe {
            check(sys::key_encoder_sync(self.key_encoder, self.raw))?;
            check(sys::key_event_set(
                self.key_event,
                &sys::KeyInput {
                    action: if repeat {
                        sys::GHOSTTY_KEY_ACTION_REPEAT
                    } else {
                        sys::GHOSTTY_KEY_ACTION_PRESS
                    },
                    key,
                    mods,
                    consumed_mods,
                    utf8,
                    unshifted_codepoint: unshifted_cp.map_or(0, u32::from),
                },
            ))?;

            let mut buf = [0u8; 128];
            let mut out_len: usize = 0;
            let res = sys::ghostty_key_encoder_encode(
                self.key_encoder,
                self.key_event,
                buf.as_mut_ptr(),
                buf.len(),
                &mut out_len,
            );
            if res == sys::GHOSTTY_OUT_OF_SPACE {
                let mut big = vec![0u8; out_len];
                check(sys::ghostty_key_encoder_encode(
                    self.key_encoder,
                    self.key_event,
                    big.as_mut_ptr(),
                    big.len(),
                    &mut out_len,
                ))?;
                big.truncate(out_len);
                return Ok(big);
            }
            check(res)?;
            Ok(buf[..out_len].to_vec())
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_WRITE_PTY,
                ptr::null(),
            );
            let _ = sys::ghostty_terminal_set(
                self.raw,
                sys::GHOSTTY_TERMINAL_OPT_USERDATA,
                ptr::null(),
            );
            sys::ghostty_key_event_free(self.key_event);
            sys::ghostty_key_encoder_free(self.key_encoder);
            sys::ghostty_render_state_row_cells_free(self.row_cells);
            sys::ghostty_render_state_row_iterator_free(self.row_iter);
            sys::ghostty_render_state_free(self.render_state);
            sys::ghostty_terminal_free(self.raw);
            drop(Box::from_raw(self.pty_replies));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(action: MouseAction, button: Option<MouseButton>, position: (f32, f32)) -> MouseInput {
        MouseInput {
            action,
            button,
            mods: 0,
            position,
        }
    }

    #[test]
    fn encodes_mouse_events_as_the_program_asked() {
        use {MouseAction::*, MouseButton::*};
        let mut term = Terminal::new(80, 24, 0).unwrap();
        term.resize(80, 24, 8, 17).unwrap();
        let click = mouse(Press, Some(Left), (4.5, 2.5));
        assert!(!term.is_mouse_tracking());
        assert_eq!(term.encode_mouse(&click).unwrap(), b"");

        // Clicks only, in the old format and then in the SGR one.
        term.write_bytes(b"\x1b[?1000h");
        assert!(term.is_mouse_tracking());
        assert_eq!(term.encode_mouse(&click).unwrap(), b"\x1b[M %#");
        term.write_bytes(b"\x1b[?1006h");
        for (event, expected) in [
            (click, "\x1b[<0;5;3M"),
            (mouse(Release, Some(Left), (4.5, 2.5)), "\x1b[<0;5;3m"),
            (mouse(Press, Some(Middle), (0.0, 0.0)), "\x1b[<1;1;1M"),
            (mouse(Press, Some(Right), (79.9, 23.9)), "\x1b[<2;80;24M"),
            (mouse(Press, Some(WheelUp), (4.5, 2.5)), "\x1b[<64;5;3M"),
            (mouse(Press, Some(WheelDown), (4.5, 2.5)), "\x1b[<65;5;3M"),
            (mouse(Motion, Some(Left), (9.5, 2.5)), ""),
        ] {
            let sent = term.encode_mouse(&event).unwrap();
            assert_eq!(String::from_utf8(sent).unwrap(), expected, "{event:?}");
        }

        // Dragging is reported once per cell, and moving without a button only in mode 1003.
        term.write_bytes(b"\x1b[?1002h");
        for (event, expected) in [
            (mouse(Motion, Some(Left), (10.1, 2.5)), "\x1b[<32;11;3M"),
            (mouse(Motion, Some(Left), (10.8, 2.5)), ""),
            (mouse(Motion, Some(Left), (11.2, 2.5)), "\x1b[<32;12;3M"),
            (mouse(Motion, None, (12.0, 2.5)), ""),
        ] {
            let sent = term.encode_mouse(&event).unwrap();
            assert_eq!(String::from_utf8(sent).unwrap(), expected, "{event:?}");
        }
        term.write_bytes(b"\x1b[?1003h");
        let sent = term
            .encode_mouse(&mouse(Motion, None, (13.0, 2.5)))
            .unwrap();
        assert_eq!(sent, b"\x1b[<35;14;3M");

        // In pixels, even a motion inside of a cell is one.
        term.write_bytes(b"\x1b[?1016h");
        let sent = term
            .encode_mouse(&mouse(Motion, None, (13.5, 2.0)))
            .unwrap();
        assert_eq!(String::from_utf8(sent).unwrap(), "\x1b[<35;108;34M");

        // A reconnect starts over without it.
        term.prepare_for_reconnect();
        assert!(!term.is_mouse_tracking());
    }

    #[test]
    fn revisions_tell_text_changes_from_scrolling() {
        let mut term = Terminal::new(20, 4, 100).unwrap();
        term.write_bytes(b"1\r\n2\r\n3\r\n4\r\n5\r\n6");
        let (text, view) = (term.text_revision(), term.view_revision());
        term.scroll_viewport(ScrollAction::Bottom);
        assert_eq!(term.view_revision(), view, "was at the bottom already");
        term.scroll_viewport(ScrollAction::Top);
        assert_eq!(term.text_revision(), text);
        assert_ne!(term.view_revision(), view);
        assert_eq!(term.snapshot().unwrap().view_revision, term.view_revision());
        term.write_bytes(b"x");
        assert_ne!(term.text_revision(), text);
    }

    #[test]
    fn parses_truecolor_and_styles() {
        let mut term = Terminal::new(40, 10, 100).unwrap();
        term.write_bytes(b"\x1b[1;38;2;255;128;64mHello\x1b[0m World");
        let snap = term.snapshot().unwrap();
        assert_eq!(snap.cols, 40);
        assert_eq!(snap.rows, 10);
        let row0 = &snap.rows_data[0];
        assert_eq!(row0.cells[0].text, "H");
        assert_eq!(row0.cells[0].fg, Rgb::new(255, 128, 64));
        assert!(row0.cells[0].bold);
        assert_eq!(row0.cells[6].text, "W");
        assert!(!row0.cells[6].bold);
    }

    #[test]
    fn reflows_on_resize() {
        let mut term = Terminal::new(20, 6, 100).unwrap();
        term.write_bytes(b"0123456789abcdefghij");
        assert_eq!(
            term.plain_text(false).unwrap().trim(),
            "0123456789abcdefghij"
        );

        // Shrink to 10 cols -> wraps into 2 lines
        term.resize(10, 6, 8, 16).unwrap();
        let wrapped = term.plain_text(false).unwrap();
        let non_empty: Vec<&str> = wrapped.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(non_empty, vec!["0123456789", "abcdefghij"]);

        // Expand back to 20 cols -> unwraps to 1 line
        term.resize(20, 6, 8, 16).unwrap();
        let unwrapped = term.plain_text(false).unwrap();
        let non_empty: Vec<&str> = unwrapped.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(non_empty, vec!["0123456789abcdefghij"]);
    }

    #[test]
    fn tracks_osc133_across_chunk_boundaries() {
        let mut term = Terminal::new(80, 24, 100).unwrap();
        term.write_bytes(b"\x1b]133;A\x07user@host:~$ \x1b]133;B\x07ls");
        assert_eq!(term.shell_integration().phase, CommandPhase::Input);

        // Split OSC 133;C and 133;D;42 across chunks with ST terminator
        term.write_bytes(b"\x1b]13");
        term.write_bytes(b"3;C\x1b\\output\r\n");
        assert_eq!(term.shell_integration().phase, CommandPhase::Executing);

        term.write_bytes(b"\x1b]133;D;");
        term.write_bytes(b"42\x07");
        assert_eq!(term.shell_integration().phase, CommandPhase::Prompt);
        assert_eq!(term.shell_integration().last_exit_code, Some(42));
    }

    #[test]
    fn detects_alternate_screen_and_password_prompts() {
        let mut term = Terminal::new(80, 24, 100).unwrap();
        assert!(!term.is_alternate_screen());
        term.write_bytes(b"\x1b[?1049h");
        assert!(term.is_alternate_screen());
        term.write_bytes(b"\x1b[?1049l");
        assert!(!term.is_alternate_screen());

        term.write_bytes(b"[sudo] password for alice: ");
        assert!(term.shell_integration().waiting_for_password);

        assert!(!term.is_bracketed_paste());
        term.write_bytes(b"\x1b[?2004h\x1b[6n");
        assert!(term.is_bracketed_paste());
        assert!(!term.take_pty_replies().is_empty());
    }

    #[test]
    fn encodes_keys_with_terminal_state() {
        let mut term = Terminal::new(80, 24, 100).unwrap();
        let ctrl_c = term
            .encode_key(
                sys::GHOSTTY_KEY_A + 2,
                sys::GHOSTTY_MODS_CTRL,
                0,
                None,
                Some('c'),
                false,
            )
            .unwrap();
        assert_eq!(ctrl_c, vec![0x03]);

        let plain_a = term
            .encode_key(sys::GHOSTTY_KEY_A, 0, 0, Some("a"), Some('a'), false)
            .unwrap();
        assert_eq!(plain_a, b"a");

        // Application cursor keys mode (DECCKM): ArrowUp switches from ESC [ A to ESC O A
        let up_normal = term
            .encode_key(sys::GHOSTTY_KEY_ARROW_UP, 0, 0, None, None, false)
            .unwrap();
        assert_eq!(up_normal, b"\x1b[A");

        term.write_bytes(b"\x1b[?1h");
        let up_app = term
            .encode_key(sys::GHOSTTY_KEY_ARROW_UP, 0, 0, None, None, false)
            .unwrap();
        assert_eq!(up_app, b"\x1bOA");
    }

    /// Every mode either library version knows, except save-cursor (1048), which holds no state.
    fn all_modes(term: &Terminal) -> Vec<(u16, bool)> {
        const ANSI: u16 = 1 << 15;
        [2, 4, 12, 20]
            .map(|m| m | ANSI)
            .into_iter()
            .chain([
                1, 3, 4, 5, 6, 7, 8, 9, 12, 25, 40, 45, 47, 66, 67, 69, 1000, 1002, 1003, 1004,
                1005, 1006, 1007, 1015, 1016, 1035, 1036, 1039, 1045, 1047, 1049, 2004, 2026, 2027,
                2031, 2033, 2048, 5522, 9001,
            ])
            .map(|m| (m, term.mode(m)))
            .collect()
    }

    fn ctrl_c(term: &mut Terminal) -> Vec<u8> {
        let key = sys::GHOSTTY_KEY_A + 2;
        term.encode_key(key, sys::GHOSTTY_MODS_CTRL, 0, None, Some('c'), false)
            .unwrap()
    }

    #[test]
    fn reconnect_restores_default_modes_and_keeps_text() {
        let fresh = all_modes(&Terminal::new(80, 24, 100).unwrap());
        for alt_screen in [None, Some(47), Some(1047), Some(1049)] {
            let mut term = Terminal::new(80, 24, 100).unwrap();
            for i in 0..40 {
                term.write_bytes(format!("line {i}\r\n").as_bytes());
            }
            term.write_bytes(b"user@web-01:~$ vim");
            let text = term.plain_text(false).unwrap();
            let cursor = term.cursor_position();

            // Flip every mode, except those that move the cursor or clear the screen by themselves.
            for &(mode, on) in &fresh {
                let (num, prefix) = (mode & 0x7fff, if mode >> 15 == 1 { "" } else { "?" });
                if prefix == "?" && [3, 6, 47, 1047, 1049].contains(&num) {
                    continue;
                }
                let action = if on { 'l' } else { 'h' };
                term.write_bytes(format!("\x1b[{prefix}{num}{action}").as_bytes());
            }
            term.write_bytes(b"\x1b[>1u");
            if let Some(mode) = alt_screen {
                term.write_bytes(format!("\x1b[?{mode}h\x1b[>5u\x1b[?6h").as_bytes());
                term.write_bytes(b"\x1b[2J\x1b[5;10r\x1b[31;7mfile contents");
                assert!(term.is_alternate_screen());
            }
            assert!(term.is_bracketed_paste());
            assert_ne!(ctrl_c(&mut term), b"\x03");
            term.write_bytes(b"\x1b]0;title cut off by the lost conn");

            term.prepare_for_reconnect();

            assert!(!term.is_alternate_screen(), "{alt_screen:?}");
            assert_eq!(all_modes(&term), fresh, "{alt_screen:?}");
            assert_eq!(ctrl_c(&mut term), b"\x03", "{alt_screen:?}");
            assert_eq!(term.plain_text(false).unwrap(), text, "{alt_screen:?}");
            assert!(term.take_pty_replies().is_empty());
            if matches!(alt_screen, Some(47 | 1047)) {
                continue; // These share the cursor between the screens instead of saving it.
            }
            assert_eq!(term.cursor_position(), cursor, "{alt_screen:?}");

            // The new shell scrolls the whole screen and prints in default colours.
            term.write_bytes(b"\r\nnew shell");
            assert!(term.plain_text(false).unwrap().ends_with("new shell"));
            let snap = term.snapshot().unwrap();
            let cell = snap
                .rows_data
                .iter()
                .flat_map(|r| &r.cells)
                .rfind(|c| c.text == "w");
            assert!(cell.is_some_and(|c| !c.inverse && c.fg == term.default_fg));
        }
    }

    #[test]
    fn reads_every_text_attribute() {
        let mut term = Terminal::new(20, 2, 0).unwrap();
        for sgr in [1, 3, 2, 7, 8, 4, 9] {
            term.write_bytes(format!("\x1b[0;{sgr}mx").as_bytes());
        }
        let snap = term.snapshot().unwrap();
        for (i, c) in snap.rows_data[0].cells[..7].iter().enumerate() {
            let got = [
                c.bold,
                c.italic,
                c.faint,
                c.inverse,
                c.invisible,
                c.underline,
                c.strikethrough,
            ];
            assert_eq!(got, std::array::from_fn(|j| i == j), "attribute {i}");
        }
    }

    #[test]
    fn scrolls_and_unwraps() {
        let mut term = Terminal::new(10, 3, 1000).unwrap();
        term.write_bytes(b"0123456789abcde\r\n1\r\n2\r\n3\r\n4");
        assert!(
            term.plain_text(false)
                .unwrap()
                .contains("0123456789\nabcde")
        );
        assert!(term.plain_text(true).unwrap().contains("0123456789abcde"));
        let bottom = term.scrollbar().offset;
        term.scroll_viewport(ScrollAction::Top);
        assert_eq!(term.scrollbar().offset, 0);
        term.scroll_viewport(ScrollAction::Delta(1));
        assert_eq!(term.scrollbar().offset, 1);
        term.scroll_viewport(ScrollAction::Bottom);
        assert_eq!(term.scrollbar().offset, bottom);
    }

    fn scrollback_lines(term: &Terminal) -> usize {
        let bar = term.scrollbar();
        (bar.total - bar.len) as usize
    }

    #[test]
    fn keeps_the_configured_number_of_lines() {
        const MAX: usize = 2000;
        // Panes start at one width and are then resized to fit the window.
        for (initial, cols) in [(80, 80), (200, 200), (80, 200), (200, 80), (80, 30)] {
            let mut term = Terminal::new(initial, 24, MAX).unwrap();
            let fill = |term: &mut Terminal, rows: usize| {
                for i in 0..15_000 {
                    term.write_bytes(format!("\x1b[32mline\x1b[0m {i}\r\n").as_bytes());
                    // Lines are freed in batches, so look at every moment, not only at the end.
                    let kept = scrollback_lines(term);
                    assert!(
                        kept >= MAX.min((i + 1usize).saturating_sub(rows)),
                        "{initial}->{cols}: only {kept} lines after {i}"
                    );
                }
            };
            fill(&mut term, 24);
            term.resize(cols, 50, 9, 18).unwrap();
            assert!(scrollback_lines(&term) >= MAX, "{initial}->{cols}: resize");
            fill(&mut term, 50);

            // More than MAX may be kept, but it must level off: give or take one 400 KiB page, the
            // same output again leaves no more behind.
            let kept = scrollback_lines(&term);
            fill(&mut term, 50);
            let page = 400 * 1024 / (8 * (usize::from(cols) + 1));
            let again = scrollback_lines(&term);
            assert!(
                again <= kept + page,
                "{initial}->{cols}: {kept}, then {again}"
            );
        }
    }

    #[test]
    fn zero_scrollback_keeps_nothing() {
        let mut term = Terminal::new(80, 24, 0).unwrap();
        for resize_to in [80, 200, 40] {
            term.resize(resize_to, 24, 9, 18).unwrap();
            term.write_bytes("line\r\n".repeat(3000).as_bytes());
            assert_eq!(scrollback_lines(&term), 0);
        }
    }

    #[test]
    fn huge_scrollback_does_not_overflow() {
        let mut term = Terminal::new(80, 24, usize::MAX).unwrap();
        term.write_bytes("line\r\n".repeat(3000).as_bytes());
        assert!(scrollback_lines(&term) >= 2976);
    }
}
