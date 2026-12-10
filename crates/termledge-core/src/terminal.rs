use crate::theme::{Rgb, TerminalTheme};
use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::term::{Config as TermConfig, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone)]
struct EventProxy {
    title: Arc<Mutex<Option<String>>>,
    pty_reply: Arc<Mutex<Vec<u8>>>,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(t) => {
                if let Ok(mut guard) = self.title.lock() {
                    *guard = Some(t);
                }
            }
            Event::PtyWrite(text) => {
                if let Ok(mut guard) = self.pty_reply.lock() {
                    guard.extend_from_slice(text.as_bytes());
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RenderCell {
    pub ch: char,
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub is_default_bg: bool,
    pub is_wide_spacer: bool,
}

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<RenderCell>,
    pub cursor_col: usize,
    pub cursor_row: usize,
    pub cursor_visible: bool,
    pub cursor_shape: CursorShape,
    pub display_offset: usize,
    pub app_cursor_mode: bool,
    pub bracketed_paste: bool,
}

/// Thread-safe terminal emulator wrapping `alacritty_terminal::Term`.
/// All VT parsing runs off the UI thread; UI renderers pull immutable `TerminalSnapshot`s.
pub struct TerminalEngine {
    inner: Mutex<EngineState>,
    dirty: AtomicBool,
    title: Arc<Mutex<Option<String>>>,
    pty_reply: Arc<Mutex<Vec<u8>>>,
}

struct EngineState {
    term: Term<EventProxy>,
    parser: Processor,
    cols: usize,
    rows: usize,
    log_file: Option<File>,
}

impl TerminalEngine {
    pub fn new(cols: usize, rows: usize, scrollback: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(2);
        let title = Arc::new(Mutex::new(None));
        let pty_reply = Arc::new(Mutex::new(Vec::new()));
        let proxy = EventProxy {
            title: title.clone(),
            pty_reply: pty_reply.clone(),
        };
        let cfg = TermConfig {
            scrolling_history: scrollback,
            ..Default::default()
        };
        let term = Term::new(cfg, &TermSize { cols, rows }, proxy);
        Self {
            inner: Mutex::new(EngineState {
                term,
                parser: Processor::new(),
                cols,
                rows,
                log_file: None,
            }),
            dirty: AtomicBool::new(true),
            title,
            pty_reply,
        }
    }

    pub fn enable_session_log(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        if let Ok(mut guard) = self.inner.lock() {
            guard.log_file = Some(file);
        }
        Ok(())
    }

    /// Feeds raw PTY/SSH/Serial bytes into the VT parser. Returns any reply bytes generated
    /// by terminal queries (e.g. DSR cursor position reports) that must be written back.
    pub fn advance(&self, bytes: &[u8]) -> Vec<u8> {
        if bytes.is_empty() {
            return Vec::new();
        }
        if let Ok(mut state) = self.inner.lock() {
            if let Some(ref mut f) = state.log_file {
                let _ = f.write_all(bytes);
            }
            let EngineState { term, parser, .. } = &mut *state;
            parser.advance(term, bytes);
            self.dirty.store(true, Ordering::Release);
        }
        if let Ok(mut reply) = self.pty_reply.lock()
            && !reply.is_empty()
        {
            return std::mem::take(&mut *reply);
        }
        Vec::new()
    }

    pub fn resize(&self, cols: usize, rows: usize) {
        let cols = cols.max(2);
        let rows = rows.max(2);
        if let Ok(mut state) = self.inner.lock()
            && (state.cols != cols || state.rows != rows)
        {
            state.cols = cols;
            state.rows = rows;
            state.term.resize(TermSize { cols, rows });
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub fn scroll_lines(&self, delta: i32) {
        if delta == 0 {
            return;
        }
        if let Ok(mut state) = self.inner.lock() {
            state.term.scroll_display(Scroll::Delta(delta));
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub fn clear_scrollback(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.term.grid_mut().clear_history();
            self.dirty.store(true, Ordering::Release);
        }
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    pub fn take_title(&self) -> Option<String> {
        self.title.lock().ok().and_then(|mut t| t.take())
    }

    pub fn app_cursor_mode(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.term.mode().contains(TermMode::APP_CURSOR))
            .unwrap_or(false)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.term.mode().contains(TermMode::BRACKETED_PASTE))
            .unwrap_or(false)
    }

    /// Searches visible rows for `query` and returns `(row, start_col, end_col)` match spans.
    pub fn find_visible_matches(&self, query: &str, case_sensitive: bool) -> Vec<(usize, usize, usize)> {
        if query.is_empty() {
            return Vec::new();
        }
        let Ok(state) = self.inner.lock() else {
            return Vec::new();
        };
        let needle = if case_sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };
        let content = state.term.renderable_content();
        let cols = state.cols;
        let rows = state.rows;
        let mut grid_chars = vec![vec![' '; cols]; rows];
        for cell in content.display_iter {
            let row = (cell.point.line.0 + content.display_offset as i32) as usize;
            let col = cell.point.column.0;
            if row < rows && col < cols {
                grid_chars[row][col] = cell.cell.c;
            }
        }

        let mut matches = Vec::new();
        let needle_len = needle.chars().count();
        for (r, row_chars) in grid_chars.iter().enumerate() {
            let line_str: String = row_chars.iter().collect();
            let hay = if case_sensitive {
                line_str
            } else {
                line_str.to_lowercase()
            };
            let mut byte_pos = 0;
            while let Some(found) = hay[byte_pos..].find(&needle) {
                let start_byte = byte_pos + found;
                let start_col = hay[..start_byte].chars().count();
                matches.push((r, start_col, start_col + needle_len));
                byte_pos = start_byte + needle.len().max(1);
            }
        }
        matches
    }

    pub fn snapshot(&self, theme: &TerminalTheme) -> TerminalSnapshot {
        let state = self.inner.lock().expect("terminal mutex poisoned");
        let cols = state.cols;
        let rows = state.rows;
        let content = state.term.renderable_content();
        let display_offset = content.display_offset;

        let default_cell = RenderCell {
            ch: ' ',
            fg: theme.fg,
            bg: theme.bg,
            bold: false,
            italic: false,
            underline: false,
            is_default_bg: true,
            is_wide_spacer: false,
        };
        let mut cells = vec![default_cell; cols * rows];

        for indexed in content.display_iter {
            let line_i = indexed.point.line.0 + display_offset as i32;
            if line_i < 0 || line_i as usize >= rows {
                continue;
            }
            let r = line_i as usize;
            let c = indexed.point.column.0;
            if c >= cols {
                continue;
            }
            let cell = indexed.cell;
            let flags = cell.flags;
            let mut fg = resolve_color(cell.fg, theme, true, flags.contains(CellFlags::BOLD));
            let (mut bg, mut is_default_bg) = resolve_bg(cell.bg, theme);
            if flags.contains(CellFlags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
                is_default_bg = false;
            }
            cells[r * cols + c] = RenderCell {
                ch: cell.c,
                fg,
                bg,
                bold: flags.contains(CellFlags::BOLD),
                italic: flags.contains(CellFlags::ITALIC),
                underline: flags.contains(CellFlags::UNDERLINE),
                is_default_bg,
                is_wide_spacer: flags.contains(CellFlags::WIDE_CHAR_SPACER),
            };
        }

        let cursor_point = content.cursor.point;
        let cursor_row_i = cursor_point.line.0 + display_offset as i32;
        let cursor_visible = content.cursor.shape != CursorShape::Hidden
            && cursor_row_i >= 0
            && (cursor_row_i as usize) < rows;

        let mode = content.mode;
        TerminalSnapshot {
            cols,
            rows,
            cells,
            cursor_col: cursor_point.column.0.min(cols.saturating_sub(1)),
            cursor_row: cursor_row_i.clamp(0, rows.saturating_sub(1) as i32) as usize,
            cursor_visible,
            cursor_shape: content.cursor.shape,
            display_offset,
            app_cursor_mode: mode.contains(TermMode::APP_CURSOR),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
        }
    }

    pub fn dimensions(&self) -> (usize, usize) {
        self.inner
            .lock()
            .map(|s| (s.cols, s.rows))
            .unwrap_or((80, 24))
    }

    /// Reads a single visible line as trimmed text (useful for tests & debugging).
    pub fn visible_line_text(&self, row: usize) -> String {
        let Ok(state) = self.inner.lock() else {
            return String::new();
        };
        let grid = state.term.grid();
        let line = Line(row as i32);
        let mut s = String::with_capacity(state.cols);
        for c in 0..state.cols {
            s.push(grid[line][Column(c)].c);
        }
        s.trim_end().to_string()
    }
}

fn resolve_bg(color: Color, theme: &TerminalTheme) -> (Rgb, bool) {
    match color {
        Color::Named(NamedColor::Background) => (theme.bg, true),
        other => (resolve_color(other, theme, false, false), false),
    }
}

fn resolve_color(color: Color, theme: &TerminalTheme, is_fg: bool, bold: bool) -> Rgb {
    match color {
        Color::Spec(rgb) => Rgb(rgb.r, rgb.g, rgb.b),
        Color::Indexed(idx) => xterm_256(idx, theme),
        Color::Named(named) => match named {
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                theme.fg
            }
            NamedColor::Background => theme.bg,
            NamedColor::Cursor => theme.cursor,
            NamedColor::Black => theme.ansi[if bold && is_fg { 8 } else { 0 }],
            NamedColor::Red => theme.ansi[if bold && is_fg { 9 } else { 1 }],
            NamedColor::Green => theme.ansi[if bold && is_fg { 10 } else { 2 }],
            NamedColor::Yellow => theme.ansi[if bold && is_fg { 11 } else { 3 }],
            NamedColor::Blue => theme.ansi[if bold && is_fg { 12 } else { 4 }],
            NamedColor::Magenta => theme.ansi[if bold && is_fg { 13 } else { 5 }],
            NamedColor::Cyan => theme.ansi[if bold && is_fg { 14 } else { 6 }],
            NamedColor::White => theme.ansi[if bold && is_fg { 15 } else { 7 }],
            NamedColor::BrightBlack => theme.ansi[8],
            NamedColor::BrightRed => theme.ansi[9],
            NamedColor::BrightGreen => theme.ansi[10],
            NamedColor::BrightYellow => theme.ansi[11],
            NamedColor::BrightBlue => theme.ansi[12],
            NamedColor::BrightMagenta => theme.ansi[13],
            NamedColor::BrightCyan => theme.ansi[14],
            NamedColor::BrightWhite => theme.ansi[15],
            _ => {
                if is_fg {
                    theme.fg
                } else {
                    theme.bg
                }
            }
        },
    }
}

fn xterm_256(idx: u8, theme: &TerminalTheme) -> Rgb {
    if idx < 16 {
        return theme.ansi[idx as usize];
    }
    if idx < 232 {
        let n = idx - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let to_u8 = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
        return Rgb(to_u8(r), to_u8(g), to_u8(b));
    }
    let gray = 8 + (idx - 232) * 10;
    Rgb(gray, gray, gray)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::theme_by_id;

    #[test]
    fn parses_ansi_and_finds_matches() {
        let engine = TerminalEngine::new(40, 10, 100);
        engine.advance(b"\x1b[31mERROR\x1b[0m: deadlock detected\r\n");
        assert!(engine.take_dirty());
        assert_eq!(engine.visible_line_text(0), "ERROR: deadlock detected");

        let matches = engine.find_visible_matches("error", false);
        assert_eq!(matches, vec![(0, 0, 5)]);

        let snap = engine.snapshot(&theme_by_id("dark-copper"));
        assert_eq!(snap.cells[0].ch, 'E');
        assert_eq!(snap.cells[0].fg, theme_by_id("dark-copper").ansi[1]);
    }
}
