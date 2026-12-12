use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, Weight,
};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use termledge_core::model::CursorStyle;
use termledge_core::terminal::{RenderCell, TerminalSnapshot, TextSelection};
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

/// Persistent per-pane pixel surface enabling incremental row-diff rasterization.
pub struct PaneSurface {
    buffer: SharedPixelBuffer<Rgba8Pixel>,
    row_hashes: Vec<u64>,
    last_cols: usize,
    last_rows: usize,
    last_cell_w: u32,
    last_cell_h: u32,
    last_theme_bg: Rgb,
    last_bg_alpha: u8,
    last_cursor_row: Option<usize>,
    last_selection: Option<TextSelection>,
}

impl Default for PaneSurface {
    fn default() -> Self {
        Self {
            buffer: SharedPixelBuffer::new(1, 1),
            row_hashes: Vec::new(),
            last_cols: 0,
            last_rows: 0,
            last_cell_w: 0,
            last_cell_h: 0,
            last_theme_bg: Rgb(0, 0, 0),
            last_bg_alpha: 255,
            last_cursor_row: None,
            last_selection: None,
        }
    }
}

impl PaneSurface {
    pub fn invalidate(&mut self) {
        self.row_hashes.clear();
        self.last_cols = 0;
        self.last_rows = 0;
        self.last_selection = None;
    }

    pub fn buffer_clone(&self) -> SharedPixelBuffer<Rgba8Pixel> {
        self.buffer.clone()
    }
}

pub struct TerminalRasterizer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    glyph_cache: HashMap<GlyphKey, Option<CachedGlyph>>,
    font_family: String,
    resolved_family: Option<String>,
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
            resolved_family: None,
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
    ) -> bool {
        let scale = scale_factor.max(1.0);
        let new_px = (f32::from(font_size_pt.clamp(8, 32)) * scale).round();
        let new_lh = line_height.clamp(1.0, 1.8);
        if self.font_family == font_family
            && (self.font_size_px - new_px).abs() < 0.1
            && (self.line_height_ratio - new_lh).abs() < 0.01
            && !self.glyph_cache.is_empty()
        {
            return false;
        }
        self.font_family = font_family.to_string();
        self.resolved_family = resolve_installed_mono_family(&self.font_system, font_family);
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
        true
    }

    /// Computes terminal `(cols, rows)` from the Slint grid area (which already excludes padding).
    pub fn grid_size_for(&self, grid_logical_w: f32, grid_logical_h: f32, scale: f32) -> (usize, usize) {
        let scale = scale.max(1.0);
        let phys_w = (grid_logical_w * scale).max(0.0);
        let phys_h = (grid_logical_h * scale).max(0.0);
        let cols = (phys_w / self.cell_w as f32).floor().max(2.0) as usize;
        let rows = (phys_h / self.cell_h as f32).floor().max(2.0) as usize;
        (cols, rows)
    }

    /// Incrementally rasterizes only changed rows (plus old/new cursor rows) into `surface`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_into(
        &mut self,
        surface: &mut PaneSurface,
        snap: &TerminalSnapshot,
        theme: &TerminalTheme,
        cursor_style: CursorStyle,
        focused: bool,
        default_bg_alpha: u8,
        find_matches: &[(usize, usize, usize)],
        active_match: Option<usize>,
        selection: Option<TextSelection>,
    ) -> SharedPixelBuffer<Rgba8Pixel> {
        let width = (snap.cols as u32 * self.cell_w).max(1);
        let height = (snap.rows as u32 * self.cell_h).max(1);
        let bg_pixel = Rgba8Pixel::new(theme.bg.0, theme.bg.1, theme.bg.2, default_bg_alpha);

        let full_redraw = surface.last_cols != snap.cols
            || surface.last_rows != snap.rows
            || surface.last_cell_w != self.cell_w
            || surface.last_cell_h != self.cell_h
            || surface.last_theme_bg != theme.bg
            || surface.last_bg_alpha != default_bg_alpha
            || surface.last_selection != selection
            || !find_matches.is_empty();

        if full_redraw || surface.buffer.width() != width || surface.buffer.height() != height {
            surface.buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
            surface.buffer.make_mut_slice().fill(bg_pixel);
            surface.row_hashes.clear();
            surface.row_hashes.resize(snap.rows, 0);
            surface.last_cols = snap.cols;
            surface.last_rows = snap.rows;
            surface.last_cell_w = self.cell_w;
            surface.last_cell_h = self.cell_h;
            surface.last_theme_bg = theme.bg;
            surface.last_bg_alpha = default_bg_alpha;
            surface.last_selection = selection;
        }

        let new_cursor_row = (snap.cursor_visible && snap.display_offset == 0).then_some(snap.cursor_row);
        let prev_cursor_row = surface.last_cursor_row;

        // Pre-hash each row and decide which rows actually need rasterization.
        let mut dirty_rows = Vec::new();
        for row in 0..snap.rows {
            let row_slice = &snap.cells[row * snap.cols..(row + 1) * snap.cols];
            let h = hash_row(row_slice, new_cursor_row == Some(row), snap.cursor_col, focused, cursor_style);
            let must_draw = full_redraw
                || surface.row_hashes.get(row).copied() != Some(h)
                || prev_cursor_row == Some(row)
                || new_cursor_row == Some(row);
            if must_draw {
                dirty_rows.push(row);
                if row < surface.row_hashes.len() {
                    surface.row_hashes[row] = h;
                }
            }
        }
        surface.last_cursor_row = new_cursor_row;

        if dirty_rows.is_empty() {
            return surface.buffer_clone();
        }

        // Pre-warm glyphs for dirty rows before taking mutable slice on the pixel buffer.
        for &row in &dirty_rows {
            let row_slice = &snap.cells[row * snap.cols..(row + 1) * snap.cols];
            for cell in row_slice {
                if !cell.is_wide_spacer && cell.ch != ' ' && cell.ch != '\0' && !is_box_drawing(cell.ch) {
                    self.ensure_glyph(cell.ch, cell.bold, cell.italic);
                }
            }
        }

        let cw = self.cell_w as usize;
        let ch_h = self.cell_h as usize;
        let stride = width as usize;
        let max_h = height as usize;
        let has_find = !find_matches.is_empty();
        let baseline = self.baseline;

        let pixels = surface.buffer.make_mut_slice();

        for &row in &dirty_rows {
            let py0 = row * ch_h;
            if !full_redraw {
                fill_rect(pixels, stride, max_h, 0, py0, stride, ch_h, bg_pixel);
            }

            let row_slice = &snap.cells[row * snap.cols..(row + 1) * snap.cols];
            for (col, cell) in row_slice.iter().enumerate() {
                if cell.is_wide_spacer {
                    continue;
                }
                let px0 = col * cw;

                let mut cell_bg = if cell.is_default_bg {
                    None
                } else {
                    Some(Rgba8Pixel::new(cell.bg.0, cell.bg.1, cell.bg.2, 255))
                };

                if has_find {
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
                }

                if let Some(sel) = selection
                    && sel.contains(row, col)
                {
                    cell_bg = Some(Rgba8Pixel::new(
                        theme.selection_bg.0,
                        theme.selection_bg.1,
                        theme.selection_bg.2,
                        255,
                    ));
                }

                if let Some(bg_p) = cell_bg {
                    let width = if row_slice.get(col + 1).is_some_and(|c| c.is_wide_spacer) {
                        2 * cw
                    } else {
                        cw
                    };
                    fill_rect(pixels, stride, max_h, px0, py0, width, ch_h, bg_p);
                }

                if cell.ch != ' ' && cell.ch != '\0'
                    && !draw_box_drawing(pixels, stride, max_h, px0, py0, cw, ch_h, cell.ch, cell.fg)
                    && let Some(Some(glyph)) = self.glyph_cache.get(&GlyphKey {
                        ch: cell.ch,
                        bold: cell.bold,
                        italic: cell.italic,
                    })
                {
                    blit_glyph(
                        pixels,
                        stride,
                        max_h,
                        px0 as i32 + glyph.left,
                        py0 as i32 + baseline - glyph.top,
                        glyph,
                        cell.fg,
                    );
                }

                if cell.underline {
                    let uy = (py0 + ch_h.saturating_sub(2)).min(max_h - 1);
                    let fg_p = Rgba8Pixel::new(cell.fg.0, cell.fg.1, cell.fg.2, 255);
                    fill_rect(pixels, stride, max_h, px0, uy, cw, 1, fg_p);
                }
            }

            if new_cursor_row == Some(row) {
                let cx = snap.cursor_col * cw;
                let cy = row * ch_h;
                let cur_p = Rgba8Pixel::new(theme.cursor.0, theme.cursor.1, theme.cursor.2, 255);
                if !focused {
                    fill_rect(pixels, stride, max_h, cx, cy, cw, 1, cur_p);
                    fill_rect(pixels, stride, max_h, cx, cy + ch_h.saturating_sub(1), cw, 1, cur_p);
                    fill_rect(pixels, stride, max_h, cx, cy, 1, ch_h, cur_p);
                    fill_rect(pixels, stride, max_h, cx + cw.saturating_sub(1), cy, 1, ch_h, cur_p);
                } else {
                    match cursor_style {
                        CursorStyle::Block => {
                            fill_rect(pixels, stride, max_h, cx, cy, cw, ch_h, cur_p);
                            let cell = row_slice[snap.cursor_col];
                            if cell.ch != ' ' && cell.ch != '\0'
                                && let Some(Some(glyph)) = self.glyph_cache.get(&GlyphKey {
                                    ch: cell.ch,
                                    bold: cell.bold,
                                    italic: cell.italic,
                                })
                            {
                                blit_glyph(
                                    pixels,
                                    stride,
                                    max_h,
                                    cx as i32 + glyph.left,
                                    cy as i32 + baseline - glyph.top,
                                    glyph,
                                    theme.bg,
                                );
                            }
                        }
                        CursorStyle::Bar => {
                            let bar_w = (cw / 6).max(2);
                            fill_rect(pixels, stride, max_h, cx, cy, bar_w, ch_h, cur_p);
                        }
                        CursorStyle::Underline => {
                            let bar_h = (ch_h / 10).max(2);
                            fill_rect(
                                pixels,
                                stride,
                                max_h,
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
        }

        surface.buffer_clone()
    }

    fn make_attrs(&self, bold: bool, italic: bool) -> Attrs<'_> {
        let mut attrs = Attrs::new().family(match self.resolved_family.as_deref() {
            Some(name) => Family::Name(name),
            None => Family::Monospace,
        });
        if bold {
            attrs = attrs.weight(Weight::BOLD);
        }
        if italic {
            attrs = attrs.style(Style::Italic);
        }
        attrs
    }

    fn ensure_glyph(&mut self, ch: char, bold: bool, italic: bool) {
        let key = GlyphKey { ch, bold, italic };
        if self.glyph_cache.contains_key(&key) {
            return;
        }

        let metrics = Metrics::new(self.font_size_px, self.cell_h as f32);
        let mut buf = Buffer::new(&mut self.font_system, metrics);
        let mut tmp = [0u8; 4];
        let s = ch.encode_utf8(&mut tmp);
        let attrs = Attrs::new()
            .family(match self.resolved_family.as_deref() {
                Some(name) => Family::Name(name),
                None => Family::Monospace,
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
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|px| px[3])
                        .collect(),
                    SwashContent::SubpixelMask => img
                        .data
                        .as_chunks::<4>()
                        .0
                        .iter()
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

        if self.glyph_cache.len() > 4096 {
            self.glyph_cache.clear();
        }
        self.glyph_cache.insert(key, cached);
    }
}

fn resolve_installed_mono_family(font_system: &FontSystem, requested: &str) -> Option<String> {
    let find_exact = |name: &str| -> Option<String> {
        let needle = name.trim();
        if needle.is_empty() {
            return None;
        }
        for face in font_system.db().faces() {
            for (fam, _) in &face.families {
                if fam.eq_ignore_ascii_case(needle) {
                    return Some(fam.clone());
                }
            }
        }
        None
    };

    if let Some(found) = find_exact(requested) {
        return Some(found);
    }

    // Fallback chain of real monospace fonts across macOS, Windows, and Linux so cosmic-text
    // never falls back to a proportional UI font (like Segoe UI on Windows).
    const FALLBACKS: &[&str] = &[
        "Cascadia Mono",
        "Cascadia Code",
        "Consolas",
        "JetBrains Mono",
        "SF Mono",
        "Menlo",
        "Fira Code",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Ubuntu Mono",
        "Courier New",
    ];
    for candidate in FALLBACKS {
        if let Some(found) = find_exact(candidate) {
            return Some(found);
        }
    }
    None
}

fn hash_row(
    row: &[RenderCell],
    has_cursor: bool,
    cursor_col: usize,
    focused: bool,
    cursor_style: CursorStyle,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    has_cursor.hash(&mut h);
    if has_cursor {
        cursor_col.hash(&mut h);
        focused.hash(&mut h);
        (cursor_style as u8).hash(&mut h);
    }
    for c in row {
        (c.ch as u32).hash(&mut h);
        (c.fg.0, c.fg.1, c.fg.2).hash(&mut h);
        (c.bg.0, c.bg.1, c.bg.2).hash(&mut h);
        let flags = (c.bold as u8)
            | ((c.italic as u8) << 1)
            | ((c.underline as u8) << 2)
            | ((c.is_default_bg as u8) << 3);
        flags.hash(&mut h);
    }
    h.finish()
}

fn is_box_drawing(ch: char) -> bool {
    matches!(
        ch,
        '─' | '━' | '│' | '┃' | '┌' | '┏' | '┐' | '┓' | '└' | '┗' | '┘' | '┛'
            | '├' | '┣' | '┤' | '┫' | '┬' | '┳' | '┴' | '┻' | '┼' | '╋'
    )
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
                if dst.a == 0 {
                    // Transparent default canvas pixel: keep true foreground RGB with glyph
                    // coverage alpha so Slint/GPU composites crisp text with zero dark fringes.
                    pixels[idx] = Rgba8Pixel::new(fg.0, fg.1, fg.2, a);
                } else if dst.a == 255 {
                    let ia = 255u16 - u16::from(a);
                    let a16 = u16::from(a);
                    let r = ((u16::from(fg.0) * a16 + u16::from(dst.r) * ia) / 255) as u8;
                    let g = ((u16::from(fg.1) * a16 + u16::from(dst.g) * ia) / 255) as u8;
                    let b = ((u16::from(fg.2) * a16 + u16::from(dst.b) * ia) / 255) as u8;
                    pixels[idx] = Rgba8Pixel::new(r, g, b, 255);
                } else {
                    // Straight-alpha Porter-Duff src-over (`sa >= 1`, so `out_a >= 1`).
                    let sa = u32::from(a);
                    let da = u32::from(dst.a);
                    let da_scaled = (da * (255 - sa)) / 255;
                    let out_a = (sa + da_scaled).clamp(1, 255);
                    let r = ((u32::from(fg.0) * sa + u32::from(dst.r) * da_scaled) / out_a) as u8;
                    let g = ((u32::from(fg.1) * sa + u32::from(dst.g) * da_scaled) / out_a) as u8;
                    let b = ((u32::from(fg.2) * sa + u32::from(dst.b) * da_scaled) / out_a) as u8;
                    pixels[idx] = Rgba8Pixel::new(r, g, b, out_a as u8);
                }
            }
        }
    }
}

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
