//! Single shared GPU glyph atlas backed by `cosmic-text` + `swash`.
//! Supports configurable monospace terminal font + proportional sans-serif UI chrome text.
//!
//! Nerd Font icons are served from an embedded "Symbols Nerd Font Mono" whenever the configured
//! terminal font does not cover them itself, so prompts and `ls` icons render without requiring
//! a patched font to be installed.

use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, Weight,
};

pub const ATLAS_SIZE: u32 = 2048;

/// Nerd Fonts v3.5.1 symbols-only font (MIT, see `assets/SymbolsNerdFontMono-LICENSE`).
const NERD_SYMBOLS_FONT: &[u8] = include_bytes!("../assets/SymbolsNerdFontMono-Regular.ttf");
const NERD_SYMBOLS_FAMILY: &str = "Symbols Nerd Font Mono";

/// Powerline separators are meant to fill the whole line height, so they are not fitted.
fn is_powerline_separator(ch: char) -> bool {
    matches!(ch as u32, 0xE0B0..=0xE0D7)
}

/// Codepoints that Nerd Fonts patches in: both Private Use Areas plus the few IEC power symbols
/// and the heavy circle it places outside of them.
fn is_nerd_codepoint(ch: char) -> bool {
    matches!(
        ch as u32,
        0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x23FB..=0x23FE | 0x2B58
    )
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    pub bold: bool,
    pub italic: bool,
    pub ui_sans: bool,
    pub font_size_tenths: u16,
    /// Cells a fitted Nerd Font icon spans (1 or 2); 0 for ordinary glyphs.
    pub icon_cells: u8,
}

#[derive(Debug, Copy, Clone)]
pub struct AtlasGlyph {
    pub uv_pos: [f32; 2],
    pub uv_size: [f32; 2],
    pub width: f32,
    pub height: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub advance: f32,
}

pub struct GlyphAtlas {
    font_system: FontSystem,
    swash_cache: SwashCache,
    cache: HashMap<GlyphKey, Option<AtlasGlyph>>,
    advance_cache: HashMap<GlyphKey, f32>,
    pixels: Vec<u8>,
    cursor_x: u32,
    cursor_y: u32,
    shelf_height: u32,
    pub dirty: bool,
    evicted: bool,
    pub cell_width: f32,
    pub cell_height: f32,
    pub baseline: f32,
    pub font_size: f32,
    pub scale_factor: f32,
    pub font_family: Option<String>,
    /// Whether the configured terminal font covers a given Nerd Font codepoint (per bold/italic).
    primary_covers: HashMap<(char, bool, bool), bool>,
}

impl GlyphAtlas {
    pub fn new(font_size: f32, scale_factor: f32, font_family: Option<String>) -> Self {
        let scale_factor = scale_factor.clamp(1.0, 4.0);
        let mut font_system = FontSystem::new();
        font_system
            .db_mut()
            .load_font_data(NERD_SYMBOLS_FONT.to_vec());
        let swash_cache = SwashCache::new();
        let line_height = (font_size * 1.32).round();

        let mono_family = font_family
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(Family::Name)
            .unwrap_or(Family::Monospace);

        // Measure monospace advance using 'M'
        let mut buf = Buffer::new(&mut font_system, Metrics::new(font_size, line_height));
        buf.set_text(
            &mut font_system,
            "M",
            Attrs::new().family(mono_family),
            Shaping::Basic,
        );
        buf.shape_until_scroll(&mut font_system, false);

        let mut cell_width = (font_size * 0.6).ceil();
        let mut baseline = (font_size * 1.02).round();
        if let Some(run) = buf.layout_runs().next() {
            baseline = run.line_y;
            if let Some(g) = run.glyphs.first()
                && g.w > 1.0
            {
                cell_width = g.w.ceil();
            }
        }

        Self {
            font_system,
            swash_cache,
            cache: HashMap::new(),
            advance_cache: HashMap::new(),
            pixels: vec![0u8; (ATLAS_SIZE * ATLAS_SIZE) as usize],
            cursor_x: 1,
            cursor_y: 1,
            shelf_height: 0,
            dirty: true,
            evicted: false,
            cell_width,
            cell_height: line_height,
            baseline,
            font_size,
            scale_factor,
            font_family,
            primary_covers: HashMap::new(),
        }
    }

    /// True if the font the terminal family resolves to has its own glyph for `ch`, so a user
    /// who configured a patched Nerd Font keeps that font's icons.
    fn primary_covers(&mut self, ch: char, bold: bool, italic: bool) -> bool {
        if let Some(&covered) = self.primary_covers.get(&(ch, bold, italic)) {
            return covered;
        }
        let family = self
            .font_family
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(cosmic_text::fontdb::Family::Name)
            .unwrap_or(cosmic_text::fontdb::Family::Monospace);
        let query = cosmic_text::fontdb::Query {
            families: &[family],
            weight: if bold { Weight::BOLD } else { Weight::NORMAL },
            stretch: cosmic_text::fontdb::Stretch::Normal,
            style: if italic { Style::Italic } else { Style::Normal },
        };
        let covered = self
            .font_system
            .db()
            .query(&query)
            .and_then(|id| self.font_system.get_font(id))
            .is_some_and(|font| font.as_swash().charmap().map(ch) != 0);
        self.primary_covers.insert((ch, bold, italic), covered);
        covered
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns true if the glyph atlas overflowed and cleared mid-frame, requiring a frame rebuild.
    pub fn take_evicted(&mut self) -> bool {
        std::mem::replace(&mut self.evicted, false)
    }

    pub fn get_or_rasterize(
        &mut self,
        ch: char,
        bold: bool,
        italic: bool,
        font_size: f32,
    ) -> Option<AtlasGlyph> {
        self.get_or_rasterize_styled(ch, bold, italic, false, font_size)
    }

    /// Measure real horizontal width of `s` rendered in proportional sans-serif (`ui_sans = true`)
    /// or monospace (`ui_sans = false`).
    pub fn measure_text(&mut self, s: &str, bold: bool, ui_sans: bool, font_size: f32) -> f32 {
        let mut total = 0.0f32;
        for ch in s.chars() {
            total += self.char_advance(ch, bold, ui_sans, font_size);
        }
        total
    }

    pub fn char_advance(&mut self, ch: char, bold: bool, ui_sans: bool, font_size: f32) -> f32 {
        if !ui_sans {
            return (font_size * 0.6).ceil().max(1.0);
        }
        if ch.is_control() {
            return 0.0;
        }
        let key = GlyphKey {
            ch,
            bold,
            italic: false,
            ui_sans: true,
            font_size_tenths: (font_size * 10.0).round() as u16,
            icon_cells: 0,
        };
        if let Some(&adv) = self.advance_cache.get(&key) {
            return adv;
        }
        if ch == ' ' {
            let adv = (font_size * 0.28).max(3.0);
            self.advance_cache.insert(key, adv);
            return adv;
        }
        if let Some(g) = self.get_or_rasterize_styled(ch, bold, false, true, font_size) {
            return g.advance;
        }
        let fallback = font_size * 0.52;
        self.advance_cache.insert(key, fallback);
        fallback
    }

    pub fn get_or_rasterize_styled(
        &mut self,
        ch: char,
        bold: bool,
        italic: bool,
        ui_sans: bool,
        font_size: f32,
    ) -> Option<AtlasGlyph> {
        if ch == ' ' || ch.is_control() {
            return None;
        }
        let key = GlyphKey {
            ch,
            bold,
            italic,
            ui_sans,
            font_size_tenths: (font_size * 10.0).round() as u16,
            icon_cells: 0,
        };
        if let Some(cached) = self.cache.get(&key) {
            return *cached;
        }

        let use_nerd_symbols = is_nerd_codepoint(ch) && !self.primary_covers(ch, bold, italic);
        let result = if use_nerd_symbols && !is_powerline_separator(ch) {
            self.rasterize_nerd_icon(ch, font_size, 1)
        } else {
            let font_family = self.font_family.clone();
            let family = if use_nerd_symbols {
                Family::Name(NERD_SYMBOLS_FAMILY)
            } else if ui_sans {
                Family::SansSerif
            } else {
                font_family
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(Family::Name)
                    .unwrap_or(Family::Monospace)
            };
            let mut attrs = Attrs::new().family(family);
            if bold {
                attrs = attrs.weight(Weight::BOLD);
            }
            if italic {
                attrs = attrs.style(Style::Italic);
            }
            self.shape_image(ch, attrs, font_size)
                .and_then(|(advance, line_y, image)| {
                    let inv_scale = 1.0 / self.scale_factor;
                    let offset_x = image.placement.left as f32 * inv_scale;
                    let offset_y = line_y - image.placement.top as f32 * inv_scale;
                    self.upload(&image, offset_x, offset_y, advance)
                })
        };
        if let Some(g) = result {
            self.advance_cache.insert(key, g.advance);
        }

        self.cache.insert(key, result);
        result
    }

    /// True if `ch` is a Nerd Font icon drawn from the embedded symbols font (fitted to the cell),
    /// i.e. the configured terminal font lacks it and it is not a Powerline separator.
    pub fn is_fitted_icon(&mut self, ch: char, bold: bool, italic: bool) -> bool {
        is_nerd_codepoint(ch)
            && !is_powerline_separator(ch)
            && !self.primary_covers(ch, bold, italic)
    }

    /// A fitted Nerd Font icon spanning `cells` (1 or 2) terminal cells. Only meaningful when
    /// [`Self::is_fitted_icon`] is true.
    pub fn get_or_rasterize_icon(
        &mut self,
        ch: char,
        font_size: f32,
        cells: u8,
    ) -> Option<AtlasGlyph> {
        let key = GlyphKey {
            ch,
            bold: false,
            italic: false,
            ui_sans: false,
            font_size_tenths: (font_size * 10.0).round() as u16,
            icon_cells: cells.clamp(1, 2),
        };
        if let Some(cached) = self.cache.get(&key) {
            return *cached;
        }
        let result = self.rasterize_nerd_icon(ch, font_size, key.icon_cells);
        self.cache.insert(key, result);
        result
    }

    /// Shape `ch` alone with `attrs` and rasterize it at the current scale factor. Returns the
    /// logical advance, the run's baseline (from the line top) and the glyph image.
    fn shape_image(
        &mut self,
        ch: char,
        attrs: Attrs<'_>,
        font_size: f32,
    ) -> Option<(f32, f32, cosmic_text::SwashImage)> {
        let line_height = (font_size * 1.32).round();
        let mut buf = Buffer::new(&mut self.font_system, Metrics::new(font_size, line_height));
        let mut tmp = [0u8; 4];
        buf.set_text(
            &mut self.font_system,
            ch.encode_utf8(&mut tmp),
            attrs,
            Shaping::Advanced,
        );
        buf.shape_until_scroll(&mut self.font_system, false);
        let run = buf.layout_runs().next()?;
        let glyph = run.glyphs.first()?;
        let physical = glyph.physical((0.0, 0.0), self.scale_factor);
        let image = self
            .swash_cache
            .get_image(&mut self.font_system, physical.cache_key)
            .clone()?;
        Some((glyph.w.max(1.0), run.line_y, image))
    }

    /// Nerd Font icons are scaled to fit `cells` terminal cells and about the height of the
    /// capital letters, centred horizontally, and centred vertically on the capitals so they line
    /// up with the surrounding text instead of towering over it.
    fn rasterize_nerd_icon(&mut self, ch: char, font_size: f32, cells: u8) -> Option<AtlasGlyph> {
        let rel = font_size / self.font_size.max(1.0);
        let one_cell = self.cell_width * rel;
        let cell_w = one_cell * f32::from(cells);
        // Capital-letter box of the terminal font at this size.
        let (cap_top, cap_h) = self
            .get_or_rasterize_styled('H', false, false, false, font_size)
            .map(|h| (h.offset_y, h.height))
            .unwrap_or((self.baseline * rel - font_size * 0.7, font_size * 0.7));
        // A spilled icon keeps a small gap before the text that follows it.
        let max_w = if cells > 1 {
            one_cell * 1.5
        } else {
            one_cell * 0.95
        };
        let max_h = cap_h * 1.1;

        let attrs = Attrs::new().family(Family::Name(NERD_SYMBOLS_FAMILY));
        let (_, _, probe) = self.shape_image(ch, attrs, font_size)?;
        let inv_scale = 1.0 / self.scale_factor;
        let (pw, ph) = (
            probe.placement.width as f32 * inv_scale,
            probe.placement.height as f32 * inv_scale,
        );
        if pw <= 0.0 || ph <= 0.0 {
            return None;
        }
        let fit = (max_w / pw).min(max_h / ph).min(1.0);
        let image = if fit < 0.999 {
            self.shape_image(ch, attrs, font_size * fit)?.2
        } else {
            probe
        };
        let (w, h) = (
            image.placement.width as f32 * inv_scale,
            image.placement.height as f32 * inv_scale,
        );
        let offset_x = ((cell_w - w) * 0.5).round();
        let offset_y = (cap_top + cap_h * 0.5 - h * 0.5).round();
        self.upload(&image, offset_x, offset_y, cell_w)
    }

    /// Copy a rasterized glyph into the atlas; offsets are logical pixels from the cell's
    /// top-left corner.
    fn upload(
        &mut self,
        image: &cosmic_text::SwashImage,
        offset_x: f32,
        offset_y: f32,
        advance: f32,
    ) -> Option<AtlasGlyph> {
        let w = image.placement.width;
        let h = image.placement.height;
        if w == 0 || h == 0 || w + 2 > ATLAS_SIZE || h + 2 > ATLAS_SIZE {
            return None;
        }
        if self.cursor_x + w + 1 >= ATLAS_SIZE {
            self.cursor_x = 1;
            self.cursor_y += self.shelf_height + 1;
            self.shelf_height = 0;
        }
        if self.cursor_y + h + 1 >= ATLAS_SIZE {
            self.pixels.fill(0);
            self.cache.clear();
            self.cursor_x = 1;
            self.cursor_y = 1;
            self.shelf_height = 0;
            self.evicted = true;
        }

        let ax = self.cursor_x;
        let ay = self.cursor_y;
        for row in 0..h {
            for col in 0..w {
                let alpha = match image.content {
                    SwashContent::Mask => image.data[(row * w + col) as usize],
                    SwashContent::Color => image.data[((row * w + col) * 4 + 3) as usize],
                    SwashContent::SubpixelMask => {
                        let idx = ((row * w + col) * 4) as usize;
                        ((image.data[idx] as u16
                            + image.data[idx + 1] as u16
                            + image.data[idx + 2] as u16)
                            / 3) as u8
                    }
                };
                self.pixels[((ay + row) * ATLAS_SIZE + (ax + col)) as usize] = alpha;
            }
        }
        self.cursor_x += w + 1;
        self.shelf_height = self.shelf_height.max(h);
        self.dirty = true;

        let inv = 1.0 / ATLAS_SIZE as f32;
        let inv_scale = 1.0 / self.scale_factor;
        Some(AtlasGlyph {
            uv_pos: [ax as f32 * inv, ay as f32 * inv],
            uv_size: [w as f32 * inv, h as f32 * inv],
            width: w as f32 * inv_scale,
            height: h as f32 * inv_scale,
            offset_x,
            offset_y,
            advance,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nerd_font_icons_resolve_to_real_glyphs() {
        // A family name that matches nothing falls back to fonts without Nerd icons.
        let mut atlas = GlyphAtlas::new(14.0, 1.0, Some("No Such Font For Tests".into()));
        // nf-fa-folder_open (BMP PUA) and nf-md-folder (Supplementary PUA-A).
        for ch in ['\u{F07C}', '\u{F024B}'] {
            assert!(!atlas.primary_covers(ch, false, false));
            let mut buf = Buffer::new(&mut atlas.font_system, Metrics::new(14.0, 18.0));
            buf.set_text(
                &mut atlas.font_system,
                &ch.to_string(),
                Attrs::new().family(Family::Name(NERD_SYMBOLS_FAMILY)),
                Shaping::Advanced,
            );
            buf.shape_until_scroll(&mut atlas.font_system, false);
            let glyph = &buf.layout_runs().next().unwrap().glyphs[0];
            assert_ne!(glyph.glyph_id, 0, "U+{:X} has no glyph", ch as u32);
            let g = atlas.get_or_rasterize(ch, false, false, 14.0).unwrap();
            assert!(g.width > 0.0 && g.height > 0.0);
        }
    }

    #[test]
    fn nerd_icons_fit_their_cells_and_sit_on_the_capitals() {
        let mut atlas = GlyphAtlas::new(28.0, 1.0, Some("No Such Font For Tests".into()));
        let cap = atlas.get_or_rasterize('H', false, false, 28.0).unwrap();
        let cap_mid = cap.offset_y + cap.height * 0.5;
        for ch in ['\u{F07C}', '\u{F31A}', '\u{E702}'] {
            assert!(atlas.is_fitted_icon(ch, false, false));
            for cells in [1u8, 2] {
                let span = atlas.cell_width * f32::from(cells);
                let g = atlas.get_or_rasterize_icon(ch, 28.0, cells).unwrap();
                assert!(g.offset_x >= 0.0 && g.offset_x + g.width <= span + 1.0);
                assert!(g.height <= cap.height * 1.1 + 1.0);
                assert!((g.offset_y + g.height * 0.5 - cap_mid).abs() <= 1.0);
            }
        }
        // Powerline separators keep their full-height shape.
        assert!(!atlas.is_fitted_icon('\u{E0B0}', false, false));
    }

    #[test]
    fn nerd_codepoint_ranges() {
        assert!(is_nerd_codepoint('\u{E0B0}'));
        assert!(is_nerd_codepoint('\u{F0001}'));
        assert!(is_nerd_codepoint('\u{23FB}'));
        assert!(!is_nerd_codepoint('A'));
        assert!(!is_nerd_codepoint('\u{2500}'));
    }
}
