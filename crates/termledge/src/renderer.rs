use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, Weight,
};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use termledge_core::model::CursorStyle;
use termledge_core::terminal::TerminalSnapshot;
use termledge_core::theme::{Rgb, TerminalTheme};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    ch: char,
    bold: bool,
    italic: bool,
}

#[derive(Debug, Clone)]
struct CachedGlyph {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    alpha: Vec<u8>,
}

pub struct TerminalRasterizer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    glyph_cache: HashMap<GlyphKey, Option<CachedGlyph>>,
    font_family: String,
    font_size_px: f32,
    line_height_ratio: f32,
    pub cell_w: u32,
    pub cell_h: u32,
    baseline: i32,
}

impl TerminalRasterizer {
    pub fn new(font_family: &str, font_size_pt: u16, line_height: f32, scale_factor: f32) -> Self {
        let font_system = FontSystem::new();
        let swash_cache = SwashCache::new();
        let mut r = Self {
            font_system,
            swash_cache,
            glyph_cache: HashMap::with_capacity(512),
            font_family: font_family.to_string(),
            font_size_px: 13.0,
            line_height_ratio: line_height.clamp(1.0, 1.8),
            cell_w: 8,
            cell_h: 17,
            baseline: 13,
        };
        r.reconfigure(font_family, font_size_pt, line_height, scale_factor);
        r
    }

    pub fn reconfigure(
        &mut self,
        font_family: &str,
        font_size_pt: u16,
        line_height: f32,
        scale_factor: f32,
    ) {
        let scale = scale_factor.max(1.0);
        let new_px = (f32::from(font_size_pt.clamp(8, 32)) * scale).round();
        let new_lh = line_height.clamp(1.0, 1.8);
        if self.font_family == font_family
            && (self.font_size_px - new_px).abs() < 0.1
            && (self.line_height_ratio - new_lh).abs() < 0.01
            && !self.glyph_cache.is_empty()
        {
            return;
        }
        self.font_family = font_family.to_string();
        self.font_size_px = new_px;
        self.line_height_ratio = new_lh;
        self.glyph_cache.clear();

        let metrics = Metrics::new(new_px, (new_px * new_lh).ceil());
        let mut buf = Buffer::new(&mut self.font_system, metrics);
        let attrs = self.make_attrs(false, false);
        buf.set_text("M", &attrs, Shaping::Advanced, None);
        buf.shape_until_scroll(&mut self.font_system, false);

        let mut measured_w = (new_px * 0.6).ceil() as u32;
        let mut measured_baseline = (new_px * 0.82).round() as i32;
        if let Some(run) = buf.layout_runs().next() {
            if let Some(g) = run.glyphs.first()
                && g.w > 1.0
            {
                measured_w = g.w.round().max(4.0) as u32;
            }
            measured_baseline = run.line_y.round() as i32;
        }
        self.cell_w = measured_w.max(4);
        self.cell_h = ((new_px * new_lh).ceil() as u32).max(8);
        self.baseline = measured_baseline.clamp(4, self.cell_h as i32 - 1);
    }

    /// Computes terminal `(cols, rows)` from a logical Slint pane size and DPI scale factor.
    pub fn grid_size_for(&self, logical_w: f32, logical_h: f32, scale: f32) -> (usize, usize) {
        let scale = scale.max(1.0);
        let pad_px = (8.0 * scale).round();
        let phys_w = (logical_w * scale - pad_px * 2.0).max(0.0);
        let phys_h = (logical_h * scale - pad_px * 2.0).max(0.0);
        let cols = (phys_w / self.cell_w as f32).floor().max(2.0) as usize;
        let rows = (phys_h / self.cell_h as f32).floor().max(2.0) as usize;
        (cols, rows)
    }

    /// Rasterizes the full terminal snapshot into an RGBA8 pixel buffer ready for `Image::from_rgba8`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        snap: &TerminalSnapshot,
        theme: &TerminalTheme,
        cursor_style: CursorStyle,
        focused: bool,
        default_bg_alpha: u8,
        find_matches: &[(usize, usize, usize)],
        active_match: Option<usize>,
    ) -> SharedPixelBuffer<Rgba8Pixel> {
        let width = (snap.cols as u32 * self.cell_w).max(1);
        let height = (snap.rows as u32 * self.cell_h).max(1);
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
        let pixels = buffer.make_mut_slice();

        let bg_pixel = Rgba8Pixel::new(theme.bg.0, theme.bg.1, theme.bg.2, default_bg_alpha);
        pixels.fill(bg_pixel);

        let cw = self.cell_w as usize;
        let ch_h = self.cell_h as usize;
        let stride = width as usize;

        for row in 0..snap.rows {
            let py0 = row * ch_h;
            for col in 0..snap.cols {
                let cell = snap.cells[row * snap.cols + col];
                if cell.is_wide_spacer {
                    continue;
                }
                let px0 = col * cw;

                // Cell background (only overwrite default when explicitly colored or find-highlighted).
                let mut cell_bg = if cell.is_default_bg {
                    None
                } else {
                    Some(Rgba8Pixel::new(cell.bg.0, cell.bg.1, cell.bg.2, 255))
                };

                for (idx, &(mr, ms, me)) in find_matches.iter().enumerate() {
                    if mr == row && col >= ms && col < me {
                        let is_active = active_match == Some(idx);
                        cell_bg = Some(if is_active {
                            Rgba8Pixel::new(212, 132, 90, 255)
                        } else {
                            Rgba8Pixel::new(112, 82, 54, 255)
                        });
                        break;
                    }
                }

                if let Some(bg_p) = cell_bg {
                    fill_rect(pixels, stride, height as usize, px0, py0, cw, ch_h, bg_p);
                }

                if cell.ch != ' ' && cell.ch != '\0' {
                    if !draw_box_drawing(
                        pixels,
                        stride,
                        height as usize,
                        px0,
                        py0,
                        cw,
                        ch_h,
                        cell.ch,
                        cell.fg,
                    ) {
                        if let Some(glyph) = self.rasterize_glyph(cell.ch, cell.bold, cell.italic) {
                            blit_glyph(
                                pixels,
                                stride,
                                height as usize,
                                px0 as i32 + glyph.left,
                                py0 as i32 + self.baseline - glyph.top,
                                &glyph,
                                cell.fg,
                            );
                        }
                    }
                }

                if cell.underline {
                    let uy = (py0 + ch_h.saturating_sub(2)).min(height as usize - 1);
                    let fg_p = Rgba8Pixel::new(cell.fg.0, cell.fg.1, cell.fg.2, 255);
                    fill_rect(pixels, stride, height as usize, px0, uy, cw, 1, fg_p);
                }
            }
        }

        // Composite cursor directly into frame so alignment is exact.
        if snap.cursor_visible && snap.display_offset == 0 {
            let cx = snap.cursor_col * cw;
            let cy = snap.cursor_row * ch_h;
            let cur_p = Rgba8Pixel::new(theme.cursor.0, theme.cursor.1, theme.cursor.2, 255);
            if !focused {
                // Hollow 1px outline when pane is unfocused.
                fill_rect(pixels, stride, height as usize, cx, cy, cw, 1, cur_p);
                fill_rect(
                    pixels,
                    stride,
                    height as usize,
                    cx,
                    cy + ch_h.saturating_sub(1),
                    cw,
                    1,
                    cur_p,
                );
                fill_rect(pixels, stride, height as usize, cx, cy, 1, ch_h, cur_p);
                fill_rect(
                    pixels,
                    stride,
                    height as usize,
                    cx + cw.saturating_sub(1),
                    cy,
                    1,
                    ch_h,
                    cur_p,
                );
            } else {
                match cursor_style {
                    CursorStyle::Block => {
                        fill_rect(pixels, stride, height as usize, cx, cy, cw, ch_h, cur_p);
                        let cell = snap.cells[snap.cursor_row * snap.cols + snap.cursor_col];
                        if cell.ch != ' ' && cell.ch != '\0'
                            && let Some(glyph) =
                                self.rasterize_glyph(cell.ch, cell.bold, cell.italic)
                        {
                            blit_glyph(
                                pixels,
                                stride,
                                height as usize,
                                cx as i32 + glyph.left,
                                cy as i32 + self.baseline - glyph.top,
                                &glyph,
                                theme.bg,
                            );
                        }
                    }
                    CursorStyle::Bar => {
                        let bar_w = (cw / 6).max(2);
                        fill_rect(pixels, stride, height as usize, cx, cy, bar_w, ch_h, cur_p);
                    }
                    CursorStyle::Underline => {
                        let bar_h = (ch_h / 10).max(2);
                        fill_rect(
                            pixels,
                            stride,
                            height as usize,
                            cx,
                            cy + ch_h.saturating_sub(bar_h),
                            cw,
                            bar_h,
                            cur_p,
                        );
                    }
                }
            }
        }

        buffer
    }

    fn make_attrs(&self, bold: bool, italic: bool) -> Attrs<'_> {
        let mut attrs = Attrs::new().family(if self.font_family.is_empty() {
            Family::Monospace
        } else {
            Family::Name(&self.font_family)
        });
        if bold {
            attrs = attrs.weight(Weight::BOLD);
        }
        if italic {
            attrs = attrs.style(Style::Italic);
        }
        attrs
    }

    fn rasterize_glyph(&mut self, ch: char, bold: bool, italic: bool) -> Option<CachedGlyph> {
        let key = GlyphKey { ch, bold, italic };
        if let Some(entry) = self.glyph_cache.get(&key) {
            return entry.clone();
        }

        let metrics = Metrics::new(self.font_size_px, self.cell_h as f32);
        let mut buf = Buffer::new(&mut self.font_system, metrics);
        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        let attrs = Attrs::new()
            .family(if self.font_family.is_empty() {
                Family::Monospace
            } else {
                Family::Name(&self.font_family)
            })
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });
        buf.set_text(s, &attrs, Shaping::Advanced, None);
        buf.shape_until_scroll(&mut self.font_system, false);

        let mut cached = None;
        if let Some(run) = buf.layout_runs().next()
            && let Some(glyph) = run.glyphs.first()
        {
            let phys = glyph.physical((0.0, 0.0), 1.0);
            if let Some(img) = self.swash_cache.get_image(&mut self.font_system, phys.cache_key)
                && img.placement.width > 0
                && img.placement.height > 0
            {
                let alpha = match img.content {
                    SwashContent::Mask => img.data.clone(),
                    SwashContent::Color => img
                        .data
                        .chunks_exact(4)
                        .map(|px| px[3])
                        .collect(),
                    SwashContent::SubpixelMask => img
                        .data
                        .chunks_exact(4)
                        .map(|px| ((u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) / 3) as u8)
                        .collect(),
                };
                cached = Some(CachedGlyph {
                    left: img.placement.left,
                    top: img.placement.top,
                    width: img.placement.width as usize,
                    height: img.placement.height as usize,
                    alpha,
                });
            }
        }

        // Prevent unbounded cache growth on exotic Unicode streams.
        if self.glyph_cache.len() > 4096 {
            self.glyph_cache.clear();
        }
        self.glyph_cache.insert(key, cached.clone());
        cached
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    pixels: &mut [Rgba8Pixel],
    stride: usize,
    max_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: Rgba8Pixel,
) {
    let y_end = (y + h).min(max_h);
    let x_end = (x + w).min(stride);
    for row in y..y_end {
        let base = row * stride;
        pixels[base + x..base + x_end].fill(color);
    }
}

fn blit_glyph(
    pixels: &mut [Rgba8Pixel],
    stride: usize,
    max_h: usize,
    dst_x: i32,
    dst_y: i32,
    glyph: &CachedGlyph,
    fg: Rgb,
) {
    for gy in 0..glyph.height {
        let py = dst_y + gy as i32;
        if py < 0 || py as usize >= max_h {
            continue;
        }
        let row_base = (py as usize) * stride;
        let g_base = gy * glyph.width;
        for gx in 0..glyph.width {
            let px = dst_x + gx as i32;
            if px < 0 || px as usize >= stride {
                continue;
            }
            let a = glyph.alpha[g_base + gx];
            if a == 0 {
                continue;
            }
            let idx = row_base + px as usize;
            if a == 255 {
                pixels[idx] = Rgba8Pixel::new(fg.0, fg.1, fg.2, 255);
            } else {
                let dst = pixels[idx];
                let ia = 255u16 - u16::from(a);
                let a16 = u16::from(a);
                let r = ((u16::from(fg.0) * a16 + u16::from(dst.r) * ia) / 255) as u8;
                let g = ((u16::from(fg.1) * a16 + u16::from(dst.g) * ia) / 255) as u8;
                let b = ((u16::from(fg.2) * a16 + u16::from(dst.b) * ia) / 255) as u8;
                let out_a = dst.a.saturating_add(a);
                pixels[idx] = Rgba8Pixel::new(r, g, b, out_a);
            }
        }
    }
}

/// Procedurally renders crisp pixel-aligned box-drawing glyphs so `tmux`/`htop`/`systemctl`
/// trees have zero subpixel seams across HiDPI displays.
#[allow(clippy::too_many_arguments)]
fn draw_box_drawing(
    pixels: &mut [Rgba8Pixel],
    stride: usize,
    max_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    ch: char,
    fg: Rgb,
) -> bool {
    let (up, down, left, right) = match ch {
        '─' | '━' => (false, false, true, true),
        '│' | '┃' => (true, true, false, false),
        '┌' | '┏' => (false, true, false, true),
        '┐' | '┓' => (false, true, true, false),
        '└' | '┗' => (true, false, false, true),
        '┘' | '┛' => (true, false, true, false),
        '├' | '┣' => (true, true, false, true),
        '┤' | '┫' => (true, true, true, false),
        '┬' | '┳' => (false, true, true, true),
        '┴' | '┻' => (true, false, true, true),
        '┼' | '╋' => (true, true, true, true),
        _ => return false,
    };

    let thick = matches!(ch, '━' | '┃' | '┏' | '┓' | '┗' | '┛' | '┣' | '┫' | '┳' | '┻' | '╋');
    let stroke = if thick { (w / 5).max(2) } else { (w / 9).max(1) };
    let cx = x + w / 2;
    let cy = y + h / 2;
    let color = Rgba8Pixel::new(fg.0, fg.1, fg.2, 255);

    if up {
        fill_rect(pixels, stride, max_h, cx, y, stroke, h / 2 + stroke, color);
    }
    if down {
        fill_rect(pixels, stride, max_h, cx, cy, stroke, h - h / 2, color);
    }
    if left {
        fill_rect(pixels, stride, max_h, x, cy, w / 2 + stroke, stroke, color);
    }
    if right {
        fill_rect(pixels, stride, max_h, cx, cy, w - w / 2, stroke, color);
    }
    true
}
