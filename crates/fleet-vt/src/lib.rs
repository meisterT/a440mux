pub mod osc133;

use std::ffi::c_void;
use std::ptr;

use ghostty_vt_sys as sys;
use thiserror::Error;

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
}

// SAFETY: A Terminal exclusively owns its opaque libghostty-vt handles and all mutating
// operations require `&mut self`. libghostty-vt instances have no thread-local affinity.
unsafe impl Send for Terminal {}

impl Terminal {
    pub fn new(cols: u16, rows: u16, max_scrollback: usize) -> Result<Self, VtError> {
        let mut raw: sys::GhosttyTerminal = ptr::null_mut();
        unsafe {
            check(sys::ghostty_terminal_new(
                ptr::null(),
                &mut raw,
                cols.max(1),
                rows.max(1),
            ))?;
            if let Err(e) = check(sys::ghostty_terminal_set(
                raw,
                sys::GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
                (&max_scrollback as *const usize).cast(),
            )) {
                sys::ghostty_terminal_free(raw);
                return Err(e);
            }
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
        unsafe {
            sys::ghostty_terminal_vt_write(self.raw, data.as_ptr(), data.len());
        }
    }

    /// Drain any pending terminal query responses (DSR `CSI 6 n`, DECRQM, OSC 10/11, etc.) to send back to the PTY.
    pub fn take_pty_replies(&mut self) -> Vec<Vec<u8>> {
        // SAFETY: `&mut self` guarantees exclusive access while libghostty-vt is not executing a callback.
        unsafe { std::mem::take(&mut *self.pty_replies) }
    }

    /// Reset transient shell/prompt parser state on SSH reconnect without wiping scrollback.
    pub fn reset_transient_integration(&mut self) {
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
        unsafe {
            check(sys::ghostty_terminal_resize(
                self.raw,
                cols.max(1),
                rows.max(1),
                cell_width_px.max(1),
                cell_height_px.max(1),
            ))
        }
    }

    pub fn reset(&mut self) {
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
        unsafe {
            let _ = sys::ghostty_terminal_scroll_viewport(self.raw, behavior);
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

    pub fn is_bracketed_paste(&self) -> bool {
        let mut cfg = sys::GhosttyTerminalModeConfig {
            mode: sys::GHOSTTY_MODE_BRACKETED_PASTE,
            value: false,
        };
        unsafe {
            let _ = sys::ghostty_terminal_get(
                self.raw,
                sys::GHOSTTY_TERMINAL_DATA_MODE,
                (&mut cfg as *mut sys::GhosttyTerminalModeConfig).cast(),
            );
        }
        cfg.value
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
            check(sys::ghostty_formatter_terminal_new(
                ptr::null(),
                &mut formatter,
                self.raw,
            ))?;
            if unwrap {
                let res = sys::ghostty_formatter_set(
                    formatter,
                    sys::GHOSTTY_FORMATTER_OPT_UNWRAP,
                    (&unwrap as *const bool).cast(),
                );
                if res != sys::GHOSTTY_SUCCESS {
                    sys::ghostty_formatter_free(formatter);
                    return Err(check(res).unwrap_err());
                }
            }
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
            check(sys::ghostty_render_state_get(
                self.render_state,
                sys::GHOSTTY_RENDER_STATE_DATA_COLORS,
                (&mut colors as *mut sys::GhosttyRenderStateColors).cast(),
            ))?;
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

                    let (bold, italic, faint, inverse, invisible, underline, strikethrough) =
                        if has_styling {
                            let mut style = sys::GhosttyStyle::default();
                            if sys::ghostty_render_state_row_cells_get(
                                self.row_cells,
                                sys::GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                                (&mut style as *mut sys::GhosttyStyle).cast(),
                            ) == sys::GHOSTTY_SUCCESS
                            {
                                (
                                    (style.flags & sys::GHOSTTY_STYLE_FLAG_BOLD) != 0,
                                    (style.flags & sys::GHOSTTY_STYLE_FLAG_ITALIC) != 0,
                                    (style.flags & sys::GHOSTTY_STYLE_FLAG_FAINT) != 0,
                                    (style.flags & sys::GHOSTTY_STYLE_FLAG_INVERSE) != 0,
                                    (style.flags & sys::GHOSTTY_STYLE_FLAG_INVISIBLE) != 0,
                                    (style.flags & sys::GHOSTTY_STYLE_UNDERLINE_MASK) != 0,
                                    (style.flags & sys::GHOSTTY_STYLE_FLAG_STRIKETHROUGH) != 0,
                                )
                            } else {
                                (false, false, false, false, false, false, false)
                            }
                        } else {
                            (false, false, false, false, false, false, false)
                        };

                    let (final_fg, final_bg) = if inverse { (bg, fg) } else { (fg, bg) };

                    cells.push(RenderedCell {
                        text,
                        fg: final_fg,
                        bg: final_bg,
                        width,
                        bold,
                        italic,
                        faint,
                        inverse,
                        invisible,
                        underline,
                        strikethrough,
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
            check(sys::ghostty_key_encoder_set_from_terminal(
                self.key_encoder,
                self.raw,
            ))?;
            check(sys::ghostty_key_event_set_action(
                self.key_event,
                if repeat {
                    sys::GHOSTTY_KEY_ACTION_REPEAT
                } else {
                    sys::GHOSTTY_KEY_ACTION_PRESS
                },
            ))?;
            check(sys::ghostty_key_event_set_key(self.key_event, key))?;
            check(sys::ghostty_key_event_set_mods(self.key_event, mods))?;
            check(sys::ghostty_key_event_set_consumed_mods(
                self.key_event,
                consumed_mods,
            ))?;
            let utf8_str = match utf8 {
                Some(s) => sys::GhosttyString {
                    ptr: s.as_ptr(),
                    len: s.len(),
                },
                None => sys::GhosttyString {
                    ptr: ptr::null(),
                    len: 0,
                },
            };
            check(sys::ghostty_key_event_set_utf8(self.key_event, utf8_str))?;
            check(sys::ghostty_key_event_set_unshifted_codepoint(
                self.key_event,
                unshifted_cp.map(|c| c as u32).unwrap_or(0),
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
}
