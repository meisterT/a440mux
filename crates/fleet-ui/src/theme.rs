//! Tokyo Night (Dark) and Tokyo Day (Light) themes for UI chrome and libghostty-vt palettes.

use fleet_vt::Rgb;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ThemeKind {
    TokyoDark,
    TokyoDay,
}

impl ThemeKind {
    pub fn toggle(self) -> Self {
        match self {
            ThemeKind::TokyoDark => ThemeKind::TokyoDay,
            ThemeKind::TokyoDay => ThemeKind::TokyoDark,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ThemeKind::TokyoDark => "Tokyo Dark",
            ThemeKind::TokyoDay => "Tokyo Day",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tokyo-dark" | "tokyodark" | "tokyo-night" | "dark" => Some(ThemeKind::TokyoDark),
            "tokyo-day" | "tokyoday" | "light" => Some(ThemeKind::TokyoDay),
            _ => None,
        }
    }
}

#[derive(Debug, Copy, Clone)]
pub struct Theme {
    pub kind: ThemeKind,
    pub clear_rgba: [f64; 4],
    pub canvas_bg: [f32; 4],
    pub bar_bg: [f32; 4],
    pub pane_bg: [f32; 4],
    pub header_bg: [f32; 4],
    pub header_focused_bg: [f32; 4],
    pub header_divider: [f32; 4],
    pub border_subtle: [f32; 4],
    pub border_focused: [f32; 4],
    pub text_primary: [f32; 4],
    pub text_secondary: [f32; 4],
    pub text_muted: [f32; 4],
    pub pill_bg: [f32; 4],
    pub pill_active_bg: [f32; 4],
    pub pill_active_fg: [f32; 4],
    pub scope_single: [f32; 4],
    pub scope_subset: [f32; 4],
    pub scope_all: [f32; 4],
    pub scope_pill_fg: [f32; 4],
    pub status_connecting: [f32; 4],
    pub status_idle: [f32; 4],
    pub status_streaming: [f32; 4],
    pub status_waiting: [f32; 4],
    pub status_disconnected: [f32; 4],
    pub badge_ok_bg: [f32; 4],
    pub badge_err_bg: [f32; 4],
    pub badge_fg: [f32; 4],
    pub diff_gutter: [f32; 4],
    pub diff_row_bg: [f32; 4],
    pub diff_token_bg: [f32; 4],
    pub diff_badge_bg: [f32; 4],
    pub diff_added_fg: [f32; 4],
    pub diff_added_bg: [f32; 4],
    pub diff_removed_fg: [f32; 4],
    pub diff_removed_bg: [f32; 4],
    pub modal_backdrop: [f32; 4],
    pub modal_shadow: [f32; 4],
    pub modal_bg: [f32; 4],
    pub input_bg: [f32; 4],
    pub cursor_focused: [f32; 4],
    pub cursor_unfocused: [f32; 4],
    pub term_fg: Rgb,
    pub term_bg: Rgb,
    pub term_cursor: Rgb,
    pub ansi16: [Rgb; 16],
}

const fn hex(c: u32, a: f32) -> [f32; 4] {
    [
        ((c >> 16) & 0xff) as f32 / 255.0,
        ((c >> 8) & 0xff) as f32 / 255.0,
        (c & 0xff) as f32 / 255.0,
        a,
    ]
}

const fn rgb(c: u32) -> Rgb {
    Rgb::new(
        ((c >> 16) & 0xff) as u8,
        ((c >> 8) & 0xff) as u8,
        (c & 0xff) as u8,
    )
}

fn srgb_ch_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn hex_clear_linear(c: u32) -> [f64; 4] {
    [
        srgb_ch_to_linear(((c >> 16) & 0xff) as f64 / 255.0),
        srgb_ch_to_linear(((c >> 8) & 0xff) as f64 / 255.0),
        srgb_ch_to_linear((c & 0xff) as f64 / 255.0),
        1.0,
    ]
}

impl Theme {
    pub fn from_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::TokyoDark => Self::tokyo_dark(),
            ThemeKind::TokyoDay => Self::tokyo_day(),
        }
    }

    /// Official Tokyo Night (Dark) palette.
    pub fn tokyo_dark() -> Self {
        Self {
            kind: ThemeKind::TokyoDark,
            clear_rgba: hex_clear_linear(0x16161e),
            canvas_bg: hex(0x16161e, 1.0),
            bar_bg: hex(0x16161e, 1.0),
            pane_bg: hex(0x1a1b26, 1.0),
            header_bg: hex(0x1f2335, 1.0),
            header_focused_bg: hex(0x24283b, 1.0),
            header_divider: hex(0x292e42, 1.0),
            border_subtle: hex(0x292e42, 1.0),
            border_focused: hex(0x7aa2f7, 1.0),
            text_primary: hex(0xc0caf5, 1.0),
            text_secondary: hex(0xa9b1d6, 1.0),
            text_muted: hex(0x7c86ad, 1.0),
            pill_bg: hex(0x24283b, 1.0),
            pill_active_bg: hex(0x3d59a1, 1.0),
            pill_active_fg: hex(0xc0caf5, 1.0),
            scope_single: hex(0x414868, 1.0),
            scope_subset: hex(0xe0af68, 1.0),
            scope_all: hex(0xf7768e, 1.0),
            scope_pill_fg: hex(0x15161e, 1.0),
            status_connecting: hex(0x7aa2f7, 1.0),
            status_idle: hex(0x9ece6a, 1.0),
            status_streaming: hex(0x7dcfff, 1.0),
            status_waiting: hex(0xe0af68, 1.0),
            status_disconnected: hex(0xf7768e, 1.0),
            badge_ok_bg: hex(0x2d4f3c, 1.0),
            badge_err_bg: hex(0x7a2b3e, 1.0),
            badge_fg: hex(0xe6ecff, 1.0),
            diff_gutter: hex(0xff9e64, 0.92),
            diff_row_bg: hex(0xff9e64, 0.05),
            diff_token_bg: hex(0xff9e64, 0.24),
            diff_badge_bg: hex(0x8a4d22, 1.0),
            diff_added_fg: hex(0x9ece6a, 1.0),
            diff_added_bg: hex(0x9ece6a, 0.14),
            diff_removed_fg: hex(0xf7768e, 1.0),
            diff_removed_bg: hex(0xf7768e, 0.14),
            modal_backdrop: hex(0x0b0c12, 0.70),
            modal_shadow: hex(0x000000, 0.45),
            modal_bg: hex(0x1f2335, 1.0),
            input_bg: hex(0x16161e, 1.0),
            cursor_focused: hex(0x7aa2f7, 0.80),
            cursor_unfocused: hex(0x565f89, 0.40),
            term_fg: rgb(0xc0caf5),
            term_bg: rgb(0x1a1b26),
            term_cursor: rgb(0x7aa2f7),
            ansi16: [
                rgb(0x15161e), // black
                rgb(0xf7768e), // red
                rgb(0x9ece6a), // green
                rgb(0xe0af68), // yellow
                rgb(0x7aa2f7), // blue
                rgb(0xbb9af7), // magenta
                rgb(0x7dcfff), // cyan
                rgb(0xa9b1d6), // white
                rgb(0x414868), // bright black
                rgb(0xf7768e), // bright red
                rgb(0x9ece6a), // bright green
                rgb(0xe0af68), // bright yellow
                rgb(0x7aa2f7), // bright blue
                rgb(0xbb9af7), // bright magenta
                rgb(0x7dcfff), // bright cyan
                rgb(0xc0caf5), // bright white
            ],
        }
    }

    /// Official Tokyo Night Day (Light) palette.
    pub fn tokyo_day() -> Self {
        Self {
            kind: ThemeKind::TokyoDay,
            clear_rgba: hex_clear_linear(0xd0d5e3),
            canvas_bg: hex(0xd0d5e3, 1.0),
            bar_bg: hex(0xd0d5e3, 1.0),
            pane_bg: hex(0xeef0f5, 1.0),
            header_bg: hex(0xdfe3ee, 1.0),
            header_focused_bg: hex(0xd1d8ec, 1.0),
            header_divider: hex(0xb8bdd0, 1.0),
            border_subtle: hex(0xb4b8c8, 1.0),
            border_focused: hex(0x2e7de9, 1.0),
            text_primary: hex(0x28458a, 1.0),
            text_secondary: hex(0x3e4866, 1.0),
            text_muted: hex(0x4c5675, 1.0),
            pill_bg: hex(0xc4c8da, 1.0),
            pill_active_bg: hex(0x2e7de9, 1.0),
            pill_active_fg: hex(0xf5f6fa, 1.0),
            scope_single: hex(0x6172b0, 1.0),
            scope_subset: hex(0xb15c00, 1.0),
            scope_all: hex(0xd20065, 1.0),
            scope_pill_fg: hex(0xffffff, 1.0),
            status_connecting: hex(0x2e7de9, 1.0),
            status_idle: hex(0x587539, 1.0),
            status_streaming: hex(0x007197, 1.0),
            status_waiting: hex(0xb15c00, 1.0),
            status_disconnected: hex(0xf52a65, 1.0),
            badge_ok_bg: hex(0x587539, 1.0),
            badge_err_bg: hex(0xc64343, 1.0),
            badge_fg: hex(0xffffff, 1.0),
            diff_gutter: hex(0xb15c00, 0.90),
            diff_row_bg: hex(0xb15c00, 0.08),
            diff_token_bg: hex(0xb15c00, 0.34),
            diff_badge_bg: hex(0xb15c00, 1.0),
            diff_added_fg: hex(0x387068, 1.0),
            diff_added_bg: hex(0x587539, 0.16),
            diff_removed_fg: hex(0xc64343, 1.0),
            diff_removed_bg: hex(0xf52a65, 0.16),
            modal_backdrop: hex(0x2a3042, 0.45),
            modal_shadow: hex(0x1a1e2c, 0.25),
            modal_bg: hex(0xeef0f5, 1.0),
            input_bg: hex(0xe1e5f0, 1.0),
            cursor_focused: hex(0x2e7de9, 0.72),
            cursor_unfocused: hex(0x6172b0, 0.35),
            term_fg: rgb(0x3760bf),
            term_bg: rgb(0xeef0f5),
            term_cursor: rgb(0x2e7de9),
            ansi16: [
                rgb(0x343b58), // black
                rgb(0xc62847), // red
                rgb(0x48662c), // green
                rgb(0x8c6c3e), // yellow
                rgb(0x2e7de9), // blue
                rgb(0x8844e0), // magenta
                rgb(0x006b8f), // cyan
                rgb(0x4c5675), // white
                rgb(0x565a6e), // bright black
                rgb(0xc62847), // bright red
                rgb(0x48662c), // bright green
                rgb(0x8c6c3e), // bright yellow
                rgb(0x2e7de9), // bright blue
                rgb(0x8844e0), // bright magenta
                rgb(0x006b8f), // bright cyan
                rgb(0x28458a), // bright white
            ],
        }
    }
}
