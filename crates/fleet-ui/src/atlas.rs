//! Single shared GPU glyph atlas backed by `cosmic-text` + `swash`.
//! Supports configurable monospace terminal font + proportional sans-serif UI chrome text.

use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, Weight,
};

pub const ATLAS_SIZE: u32 = 2048;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    pub bold: bool,
    pub italic: bool,
    pub ui_sans: bool,
    pub font_size_tenths: u16,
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
}

impl GlyphAtlas {
    pub fn new(font_size: f32, scale_factor: f32, font_family: Option<String>) -> Self {
        let scale_factor = scale_factor.clamp(1.0, 4.0);
        let mut font_system = FontSystem::new();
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
        }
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
        };
        if let Some(cached) = self.cache.get(&key) {
            return *cached;
        }

        let line_height = (font_size * 1.32).round();
        let mut buf = Buffer::new(&mut self.font_system, Metrics::new(font_size, line_height));
        let family = if ui_sans {
            Family::SansSerif
        } else {
            self.font_family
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

        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        buf.set_text(&mut self.font_system, s, attrs, Shaping::Advanced);
        buf.shape_until_scroll(&mut self.font_system, false);

        let result = (|| {
            let run = buf.layout_runs().next()?;
            let glyph = run.glyphs.first()?;
            let advance = glyph.w.max(1.0);
            self.advance_cache.insert(key, advance);
            let scale = self.scale_factor;
            let physical = glyph.physical((0.0, 0.0), scale);
            let image = self
                .swash_cache
                .get_image(&mut self.font_system, physical.cache_key)
                .as_ref()?;

            let w = image.placement.width;
            let h = image.placement.height;
            if w == 0 || h == 0 {
                return None;
            }

            if w + 2 > ATLAS_SIZE || h + 2 > ATLAS_SIZE {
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
                    let dst = ((ay + row) * ATLAS_SIZE + (ax + col)) as usize;
                    self.pixels[dst] = alpha;
                }
            }

            self.cursor_x += w + 1;
            self.shelf_height = self.shelf_height.max(h);
            self.dirty = true;

            let inv = 1.0 / ATLAS_SIZE as f32;
            let inv_scale = 1.0 / scale;
            Some(AtlasGlyph {
                uv_pos: [ax as f32 * inv, ay as f32 * inv],
                uv_size: [w as f32 * inv, h as f32 * inv],
                width: w as f32 * inv_scale,
                height: h as f32 * inv_scale,
                offset_x: image.placement.left as f32 * inv_scale,
                offset_y: run.line_y - (image.placement.top as f32 * inv_scale),
                advance,
            })
        })();

        self.cache.insert(key, result);
        result
    }
}
