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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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
    pub is_wrap_padding: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CellPoint {
    pub row: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: CellPoint,
    pub focus: CellPoint,
}

impl TextSelection {
    /// Returns `(start, end)` ordered so that `start <= end`.
    pub fn normalized(&self) -> (CellPoint, CellPoint) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// Returns `true` if `(row, col)` falls within the inclusive `[start, end]` range.
    pub fn contains(&self, row: usize, col: usize) -> bool {
        let (start, end) = self.normalized();
        let point = CellPoint { row, col };
        point >= start && point <= end
    }

    /// Returns `true` when `anchor == focus` (a single-cell point with zero drag span).
    /// Note that [`Self::contains`] and [`TerminalSnapshot::extract_text`] are inclusive
    /// of `[start, end]`, so single-cell selections still match and copy 1 character.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<RenderCell>,
    pub wrapped_rows: Vec<bool>,
    pub cursor_col: usize,
    pub cursor_row: usize,
    pub cursor_visible: bool,
    pub cursor_shape: CursorShape,
    pub display_offset: usize,
    pub app_cursor_mode: bool,
    pub bracketed_paste: bool,
}

impl TerminalSnapshot {
    fn cell_at(&self, row: usize, col: usize) -> Option<&RenderCell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.cells.get(row * self.cols + col)
    }

    /// Copy soft-wrapped rows as one logical line, preserving spaces at wrap boundaries.
    pub fn extract_text(&self, sel: TextSelection) -> String {
        if self.rows == 0 || self.cols == 0 {
            return String::new();
        }
        let (start, end) = sel.normalized();
        if start.row >= self.rows {
            return String::new();
        }
        let end_row = end.row.min(self.rows - 1);
        let mut text = String::new();

        for row in start.row..=end_row {
            let col_start = if row == start.row { start.col } else { 0 };
            let col_end = if row == end.row {
                end.col.min(self.cols - 1)
            } else {
                self.cols - 1
            };
            let mut line = String::new();
            if col_start <= col_end && col_start < self.cols {
                for col in col_start..=col_end {
                    if let Some(cell) = self.cell_at(row, col)
                        && !cell.is_wide_spacer
                        && !cell.is_wrap_padding
                    {
                        line.push(cell.ch);
                    }
                }
            }
            if row < end_row && self.wrapped_rows[row] {
                text.push_str(&line);
            } else {
                text.push_str(line.trim_end_matches(' '));
                if row < end_row {
                    text.push('\n');
                }
            }
        }
        text
    }

    /// Finds contiguous word characters around `(row, col)` (alphanumeric plus
    /// `_`, `-`, `.`, `/`, `:`, `@`) for double-click word selection.
    pub fn word_bounds_at(&self, row: usize, col: usize) -> Option<TextSelection> {
        let mut anchor_col = col;
        let cell = self.cell_at(row, anchor_col)?;
        if cell.is_wide_spacer && anchor_col > 0 {
            anchor_col -= 1;
        }
        let primary = self.cell_at(row, anchor_col)?;
        if !is_word_char(primary.ch) {
            return None;
        }

        let mut start_col = anchor_col;
        while start_col > 0 {
            let Some(prev) = self.cell_at(row, start_col - 1) else {
                break;
            };
            if prev.is_wide_spacer {
                if start_col >= 2
                    && self
                        .cell_at(row, start_col - 2)
                        .is_some_and(|c| is_word_char(c.ch))
                {
                    start_col -= 2;
                    continue;
                }
                break;
            }
            if is_word_char(prev.ch) {
                start_col -= 1;
            } else {
                break;
            }
        }

        let mut end_col = anchor_col;
        while end_col + 1 < self.cols {
            let Some(next) = self.cell_at(row, end_col + 1) else {
                break;
            };
            if next.is_wide_spacer || is_word_char(next.ch) {
                end_col += 1;
            } else {
                break;
            }
        }

        Some(TextSelection {
            anchor: CellPoint {
                row,
                col: start_col,
            },
            focus: CellPoint { row, col: end_col },
        })
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':' | '@')
}

/// Standard terminal progress state (OSC 9;4 / ConEmu / Ghostty / Windows Terminal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressKind {
    #[default]
    Hidden,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalProgress {
    pub kind: ProgressKind,
    /// 0..=100 for determinate states (`Normal`, `Error`, `Paused`).
    pub percent: u8,
}

impl TerminalProgress {
    pub fn to_ui(self) -> (i32, f32) {
        match self.kind {
            ProgressKind::Hidden => (0, 0.0),
            ProgressKind::Normal => (1, f32::from(self.percent.min(100)) / 100.0),
            ProgressKind::Error => (2, f32::from(self.percent.min(100)) / 100.0),
            ProgressKind::Indeterminate => (3, 0.0),
            ProgressKind::Paused => (4, f32::from(self.percent.min(100)) / 100.0),
        }
    }
}

/// Attention signal detected in terminal output (question waiting for input or error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalAttention {
    Question,
    Error,
}

/// Target parsed from a standalone shell `cd` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartCdTarget {
    Home,
    Previous,
    Path(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscState {
    Ground,
    Esc,
    OscPayload,
    OscEsc,
}

const MAX_OSC_PAYLOAD: usize = 4096;

/// Lightweight incremental OSC scanner for sequences not surfaced by `alacritty_terminal::Event`:
/// - OSC 7 (`file://host/path`) and OSC 9;9 (`path`) and OSC 1337 (`CurrentDir=...`) for CWD
/// - OSC 9;4 (`state;progress`) for terminal progress bar
/// - OSC 133 (`A`/`B`/`C`/`D`) for shell command lifecycle
struct OscScanner {
    state: OscState,
    buf: Vec<u8>,
    overflowed: bool,
    pending_cwd: Option<String>,
    osc7_seen: bool,
    osc133_seen: bool,
    shell_command_running: bool,
    command_started_at: Option<Instant>,
    osc_progress: TerminalProgress,
    osc_progress_updated_at: Option<Instant>,
    just_returned_to_prompt: bool,
    pending_exit_error: bool,
}

impl Default for OscScanner {
    fn default() -> Self {
        Self {
            state: OscState::Ground,
            buf: Vec::with_capacity(256),
            overflowed: false,
            pending_cwd: None,
            osc7_seen: false,
            osc133_seen: false,
            shell_command_running: false,
            command_started_at: None,
            osc_progress: TerminalProgress::default(),
            osc_progress_updated_at: None,
            just_returned_to_prompt: false,
            pending_exit_error: false,
        }
    }
}

impl OscScanner {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match self.state {
                OscState::Ground => {
                    if b == 0x1b {
                        self.state = OscState::Esc;
                    }
                }
                OscState::Esc => {
                    if b == b']' {
                        self.buf.clear();
                        self.overflowed = false;
                        self.state = OscState::OscPayload;
                    } else if b == 0x1b {
                        self.state = OscState::Esc;
                    } else {
                        self.state = OscState::Ground;
                    }
                }
                OscState::OscPayload => {
                    if b == 0x07 {
                        if !self.overflowed {
                            self.dispatch_osc();
                        }
                        self.buf.clear();
                        self.state = OscState::Ground;
                    } else if b == 0x1b {
                        self.state = OscState::OscEsc;
                    } else if self.buf.len() < MAX_OSC_PAYLOAD {
                        self.buf.push(b);
                    } else {
                        self.overflowed = true;
                    }
                }
                OscState::OscEsc => {
                    if b == b'\\' {
                        if !self.overflowed {
                            self.dispatch_osc();
                        }
                        self.buf.clear();
                        self.state = OscState::Ground;
                    } else if b == b']' {
                        // Abandoned previous OSC; start a new one.
                        self.buf.clear();
                        self.overflowed = false;
                        self.state = OscState::OscPayload;
                    } else {
                        self.buf.clear();
                        self.state = OscState::Ground;
                    }
                }
            }
        }
    }

    fn dispatch_osc(&mut self) {
        let Ok(payload) = std::str::from_utf8(&self.buf) else {
            return;
        };
        let Some((code, rest)) = payload.split_once(';') else {
            return;
        };
        match code {
            "7" => {
                if let Some(path) = parse_osc7_uri(rest) {
                    self.osc7_seen = true;
                    self.pending_cwd = Some(path);
                    self.just_returned_to_prompt = true;
                }
            }
            "9" => {
                if let Some(sub) = rest.strip_prefix("4;") {
                    if let Some(prog) = parse_osc9_4_progress(sub) {
                        self.osc_progress = prog;
                        self.osc_progress_updated_at = Some(Instant::now());
                    }
                } else if let Some(path_raw) = rest.strip_prefix("9;") {
                    let trimmed = path_raw.trim().trim_matches('"');
                    if !trimmed.is_empty() {
                        self.osc7_seen = true;
                        self.pending_cwd = Some(trimmed.to_string());
                        self.just_returned_to_prompt = true;
                    }
                }
            }
            "133" => {
                self.osc133_seen = true;
                let mut parts = rest.split(';');
                let tag = parts.next().unwrap_or("");
                match tag {
                    "A" => {
                        self.shell_command_running = false;
                        self.command_started_at = None;
                        self.just_returned_to_prompt = true;
                    }
                    "D" => {
                        self.shell_command_running = false;
                        self.command_started_at = None;
                        self.just_returned_to_prompt = true;
                        // Non-zero exit code (excluding 130 = Ctrl-C interrupt) signals an error.
                        if let Some(code_str) = parts.next()
                            && let Ok(code) = code_str.trim().parse::<i32>()
                            && code != 0
                            && code != 130
                        {
                            self.pending_exit_error = true;
                        }
                    }
                    "C" => {
                        self.shell_command_running = true;
                        self.command_started_at = Some(Instant::now());
                        // Starting a new command clears any stale completed/error progress bar.
                        if matches!(
                            self.osc_progress.kind,
                            ProgressKind::Error | ProgressKind::Paused
                        ) || (self.osc_progress.kind == ProgressKind::Normal
                            && self.osc_progress.percent >= 100)
                        {
                            self.osc_progress = TerminalProgress::default();
                            self.osc_progress_updated_at = None;
                        }
                    }
                    _ => {}
                }
            }
            "1337" => {
                if let Some(dir) = rest.strip_prefix("CurrentDir=") {
                    let trimmed = dir.trim();
                    if !trimmed.is_empty() {
                        self.osc7_seen = true;
                        self.pending_cwd = Some(trimmed.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_osc7_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let after_scheme = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("FILE://"))?;
    let path_start = after_scheme.find('/')?;
    let encoded_path = &after_scheme[path_start..];
    let decoded = percent_decode_utf8(encoded_path)?;
    if decoded.is_empty() {
        return None;
    }
    // Strip leading slash on Windows drive paths like `/C:/Users/...`
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return Some(decoded[1..].to_string());
    }
    Some(decoded)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_osc9_4_progress(sub: &str) -> Option<TerminalProgress> {
    let mut parts = sub.split(';');
    let state_str = parts.next()?.trim();
    let pct_str = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let parsed_pct = pct_str.and_then(|s| s.parse::<u16>().ok()).map(|v| v.min(100) as u8);
    match state_str {
        "0" => Some(TerminalProgress {
            kind: ProgressKind::Hidden,
            percent: 0,
        }),
        "1" => Some(TerminalProgress {
            kind: ProgressKind::Normal,
            percent: parsed_pct.unwrap_or(0),
        }),
        "2" => Some(TerminalProgress {
            kind: ProgressKind::Error,
            percent: parsed_pct.unwrap_or(100),
        }),
        "3" => Some(TerminalProgress {
            kind: ProgressKind::Indeterminate,
            percent: 0,
        }),
        "4" => Some(TerminalProgress {
            kind: ProgressKind::Paused,
            percent: parsed_pct.unwrap_or(0),
        }),
        _ => None,
    }
}

/// Produces a concise 1–2 word label for a running shell command to show in the tab title
/// (e.g. `"winget install"`, `"apt update"`, `"cargo build"`, `"Start-Sleep"`, `"nvim"`).
pub fn summarize_running_command(raw_cmd: &str) -> Option<String> {
    let trimmed = raw_cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = trimmed.split_whitespace().collect();
    // Skip leading `VAR=val` env assignments.
    while let Some(first) = parts.first() {
        if first.contains('=') && !first.starts_with('=') && parts.len() > 1 {
            parts.remove(0);
        } else {
            break;
        }
    }
    // Unwrap common privilege/runner prefixes (`sudo`, `doas`, `time`, `env`) when followed by a command.
    while let Some(first) = parts.first() {
        let low = first.to_ascii_lowercase();
        if matches!(low.as_str(), "sudo" | "doas" | "time" | "env") && parts.len() > 1 {
            parts.remove(0);
            // Skip short flags on sudo/env (e.g. `sudo -E apt update`).
            while parts.first().is_some_and(|p| p.starts_with('-')) && parts.len() > 1 {
                parts.remove(0);
            }
        } else {
            break;
        }
    }

    let raw_cmd_tok = parts.first()?.trim_matches(['"', '\'']);
    if raw_cmd_tok.is_empty() {
        return None;
    }
    // Strip path prefix and `.exe` suffix for a clean command name.
    let base = raw_cmd_tok
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw_cmd_tok);
    let base = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .unwrap_or(base);
    if base.is_empty() {
        return None;
    }

    // Include a 2nd word only when it looks like a subcommand (e.g. `install`, `build`, `update`,
    // `compose`, `push`), not a flag (`-y`), number (`5`), IP, URL, or file path.
    let label = if let Some(second_raw) = parts.get(1) {
        let second = second_raw.trim_matches(['"', '\'']);
        let is_subcommand = !second.is_empty()
            && second.len() <= 16
            && !second.starts_with('-')
            && !second.contains(['/', '\\', '.', ':', '=', ';', '|', '&', '$', '(', ')'])
            && second.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && second
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if is_subcommand {
            format!("{base} {second}")
        } else {
            base.to_string()
        }
    } else {
        base.to_string()
    };

    let clipped: String = label.chars().take(28).collect();
    (!clipped.is_empty()).then_some(clipped)
}

/// Extracts the typed command portion from a terminal cursor line containing a shell prompt.
/// Recognizes Unix prompts (`$ `, `# `, `% `, `❯ `, `➜ `, `› `, `» `, `λ `) as well as
/// Windows PowerShell (`PS C:\Users\name> cmd`) and CMD (`C:\Users\name>cmd`) prompts.
pub fn extract_command_from_prompt_line(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return "";
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "cd"
        || lower.starts_with("cd ")
        || lower.starts_with("cd\t")
        || lower.starts_with("set-location ")
        || lower.starts_with("set-location\t")
    {
        return trimmed;
    }
    for delim in ["$ ", "# ", "% ", "❯ ", "➜ ", "› ", "» ", "λ "] {
        if let Some(pos) = trimmed.find(delim) {
            let candidate = trimmed[pos + delim.len()..].trim();
            if !candidate.is_empty() {
                return candidate;
            }
        }
    }
    // Windows PowerShell (`PS C:\Users\nexia> cmd`) and CMD (`C:\Users\nexia>cmd`) prompts.
    if let Some(pos) = trimmed.find('>') {
        let prefix = trimmed[..pos].trim();
        let looks_win_prompt = prefix.starts_with("PS ")
            || prefix == "PS"
            || (prefix.len() >= 2
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && prefix.as_bytes()[1] == b':');
        if looks_win_prompt {
            let candidate = trimmed[pos + 1..].trim();
            if !candidate.is_empty() {
                return candidate;
            }
        }
    }
    ""
}

/// Smart filter for standalone `cd` commands.
///
/// Accepts ONLY a simple, standalone `cd` invocation (with optional `-L`, `-P`, `--` flags and
/// at most one directory argument, respecting single/double quotes and backslash escapes).
/// Rejects compound/long/scripted commands (`&&`, `||`, `;`, `|`, `&`, redirections, subshells,
/// command substitution, globs, unexpanded `$VARS`, multi-line input, or lines > 256 chars) so
/// commands like `cd /tmp && make && cd -` or `echo "cd /etc"` never trigger false directory syncs.
pub fn parse_smart_cd_command(raw: &str) -> Option<SmartCdTarget> {
    let line = raw.trim();
    if line.is_empty() || line.len() > 256 || line.contains('\n') || line.contains('\r') {
        return None;
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if escaped {
            cur.push(ch);
            in_token = true;
            escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            in_token = true;
            i += 1;
            continue;
        }
        if in_double {
            match ch {
                '"' => {
                    in_double = false;
                }
                '\\' => {
                    if i + 1 < chars.len()
                        && matches!(chars[i + 1], '"' | '\\' | '$' | '`')
                    {
                        escaped = true;
                    } else {
                        cur.push('\\');
                    }
                }
                // Reject command substitution or variable expansion inside double quotes.
                '`' | '$' => return None,
                _ => cur.push(ch),
            }
            in_token = true;
            i += 1;
            continue;
        }

        // Unquoted context
        match ch {
            '\\' => {
                // Keep Windows path separators (`C:\Users`, `..\foo`) literal while still
                // honoring POSIX backslash escapes before spaces/quotes/backslashes.
                if i + 1 < chars.len()
                    && matches!(chars[i + 1], ' ' | '\'' | '"' | '\\')
                {
                    escaped = true;
                } else {
                    cur.push('\\');
                }
                in_token = true;
            }
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            ' ' | '\t' => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            // Reject any shell control operator, pipe, redirection, subshell, substitution,
            // glob wildcard, or variable expansion.
            ';' | '&' | '|' | '>' | '<' | '`' | '$' | '(' | ')' | '{' | '}' | '*' | '?' | '#' => {
                return None;
            }
            _ => {
                cur.push(ch);
                in_token = true;
            }
        }
        i += 1;
    }

    if in_single || in_double || escaped {
        return None;
    }
    if in_token {
        tokens.push(cur);
    }

    let first = tokens.first()?.to_ascii_lowercase();
    if !matches!(first.as_str(), "cd" | "chdir" | "set-location") {
        return None;
    }

    let mut idx = 1;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if tok == "--" {
            idx += 1;
            break;
        }
        if matches!(tok, "-L" | "-P" | "-e" | "-@" | "/d" | "/D") {
            idx += 1;
            continue;
        }
        break;
    }

    let rest = &tokens[idx..];
    match rest.len() {
        0 => Some(SmartCdTarget::Home),
        1 => {
            let arg = rest[0].as_str();
            if arg.is_empty() || arg == "~" {
                Some(SmartCdTarget::Home)
            } else if arg == "-" {
                Some(SmartCdTarget::Previous)
            } else if arg.starts_with('-') && !tokens[..idx].iter().any(|t| t == "--") {
                // Unknown flag like `cd -foo`
                None
            } else {
                Some(SmartCdTarget::Path(arg.to_string()))
            }
        }
        // Multiple positional arguments (e.g. zsh `cd old new` or garbage) — ignore safely.
        _ => None,
    }
}

/// Resolves a [`SmartCdTarget`] into a normalized path (POSIX or Windows) against
/// `current_dir`, `home_dir`, and `prev_dir`.
pub fn resolve_smart_cd_path(
    target: &SmartCdTarget,
    current_dir: &str,
    home_dir: Option<&str>,
    prev_dir: Option<&str>,
) -> Option<String> {
    let is_windows = is_windows_drive_path(current_dir)
        || home_dir.is_some_and(is_windows_drive_path)
        || matches!(target, SmartCdTarget::Path(raw) if is_windows_drive_path(raw));
    if is_windows {
        return resolve_smart_cd_windows(target, current_dir, home_dir, prev_dir);
    }
    match target {
        SmartCdTarget::Home => home_dir.filter(|h| !h.is_empty()).map(normalize_posix_path),
        SmartCdTarget::Previous => prev_dir.filter(|p| !p.is_empty()).map(normalize_posix_path),
        SmartCdTarget::Path(raw) => {
            let expanded = if raw == "~" {
                home_dir?.to_string()
            } else if let Some(suffix) = raw.strip_prefix("~/") {
                let home = home_dir?.trim_end_matches('/');
                format!("{home}/{suffix}")
            } else if raw.starts_with('~') {
                // `~otheruser` — we don't know another user's home directory reliably.
                return None;
            } else if raw.starts_with('/') {
                raw.clone()
            } else {
                let base = if current_dir.is_empty() {
                    home_dir.unwrap_or("/")
                } else {
                    current_dir
                };
                format!("{}/{}", base.trim_end_matches('/'), raw)
            };
            Some(normalize_posix_path(&expanded))
        }
    }
}

fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn resolve_smart_cd_windows(
    target: &SmartCdTarget,
    current_dir: &str,
    home_dir: Option<&str>,
    prev_dir: Option<&str>,
) -> Option<String> {
    match target {
        SmartCdTarget::Home => home_dir.filter(|h| !h.is_empty()).map(normalize_windows_path),
        SmartCdTarget::Previous => prev_dir.filter(|p| !p.is_empty()).map(normalize_windows_path),
        SmartCdTarget::Path(raw) => {
            let expanded = if raw == "~" {
                home_dir?.to_string()
            } else if let Some(suffix) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
            {
                let home = home_dir?.trim_end_matches(['\\', '/']);
                format!("{home}\\{suffix}")
            } else if raw.starts_with('~') {
                return None;
            } else if is_windows_drive_path(raw) {
                raw.clone()
            } else if raw.starts_with('\\') || raw.starts_with('/') {
                let drive = current_dir
                    .get(..2)
                    .filter(|p| is_windows_drive_path(p))
                    .or_else(|| home_dir.and_then(|h| h.get(..2)).filter(|p| is_windows_drive_path(p)))?;
                format!("{drive}{raw}")
            } else {
                let base = if current_dir.is_empty() {
                    home_dir?
                } else {
                    current_dir
                };
                format!("{}\\{raw}", base.trim_end_matches(['\\', '/']))
            };
            Some(normalize_windows_path(&expanded))
        }
    }
}

fn normalize_windows_path(path: &str) -> String {
    let clean = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path);
    let (prefix, rest) = if is_windows_drive_path(clean) {
        let drive = clean[..1].to_ascii_uppercase();
        (format!("{drive}:"), &clean[2..])
    } else {
        (String::new(), clean)
    };
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split(['\\', '/']) {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        format!("{prefix}\\")
    } else if prefix.is_empty() {
        stack.join("\\")
    } else {
        format!("{prefix}\\{}", stack.join("\\"))
    }
}

fn normalize_posix_path(path: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrapeState {
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

const MAX_SCRAPE_LINE: usize = 512;

/// Incremental ANSI-stripping scraper for CLI progress percentages (`apt update`, `apt install`,
/// `rsync --progress`, `scp`, `wget`, `curl -#`, `pip`/`tqdm`, `git`, `docker`, `pacman`, etc.)
/// that do not emit OSC 9;4. Rejects ordinary command output such as `df -h` or log files.
struct ProgressScraper {
    state: ScrapeState,
    line_buf: Vec<u8>,
    in_place: bool,
    percent: Option<u8>,
    updated_at: Option<Instant>,
    pending_attention: Option<TerminalAttention>,
}

impl Default for ProgressScraper {
    fn default() -> Self {
        Self {
            state: ScrapeState::Ground,
            line_buf: Vec::with_capacity(256),
            in_place: false,
            percent: None,
            updated_at: None,
            pending_attention: None,
        }
    }
}

impl ProgressScraper {
    fn clear(&mut self) {
        self.percent = None;
        self.updated_at = None;
    }

    fn feed(&mut self, bytes: &[u8], alt_screen: bool) {
        if alt_screen {
            self.clear();
            self.pending_attention = None;
            self.line_buf.clear();
            self.in_place = false;
            return;
        }
        for &b in bytes {
            match self.state {
                ScrapeState::Ground => match b {
                    0x1b => self.state = ScrapeState::Esc,
                    b'\r' => {
                        self.inspect_current_line(true);
                        self.line_buf.clear();
                        self.in_place = true;
                    }
                    b'\n' => {
                        self.inspect_current_line(true);
                        self.line_buf.clear();
                        self.in_place = false;
                    }
                    0x00..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f => {}
                    _ => {
                        if self.line_buf.len() < MAX_SCRAPE_LINE {
                            self.line_buf.push(b);
                        }
                    }
                },
                ScrapeState::Esc => match b {
                    b'[' => self.state = ScrapeState::Csi,
                    b']' => self.state = ScrapeState::Osc,
                    b'7' | b'8' => {
                        // DECSC / DECRC (used by `apt` around bottom progress bar)
                        self.inspect_current_line(true);
                        self.line_buf.clear();
                        self.in_place = true;
                        self.state = ScrapeState::Ground;
                    }
                    0x1b => self.state = ScrapeState::Esc,
                    _ => self.state = ScrapeState::Ground,
                },
                ScrapeState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        // Cursor positioning (`H`, `f`) or erase line (`K`) marks an in-place update.
                        if matches!(b, b'H' | b'f' | b'K') {
                            self.inspect_current_line(true);
                            self.line_buf.clear();
                            self.in_place = true;
                        }
                        self.state = ScrapeState::Ground;
                    }
                }
                ScrapeState::Osc => {
                    if b == 0x07 {
                        self.state = ScrapeState::Ground;
                    } else if b == 0x1b {
                        self.state = ScrapeState::OscEsc;
                    }
                }
                ScrapeState::OscEsc => {
                    if b == b'\\' {
                        self.state = ScrapeState::Ground;
                    } else if b == b']' {
                        self.state = ScrapeState::Osc;
                    } else {
                        self.state = ScrapeState::Ground;
                    }
                }
            }
        }
        // Also inspect any unterminated line at the end of the chunk (interactive prompts,
        // password prompts, and `\r`-overwritten progress lines).
        self.inspect_current_line(false);
    }

    fn inspect_current_line(&mut self, terminated: bool) {
        if self.line_buf.is_empty() {
            return;
        }
        let line = String::from_utf8_lossy(&self.line_buf);
        if let Some(pct) = extract_inline_progress_percent(&line, self.in_place) {
            self.percent = Some(pct);
            self.updated_at = Some(Instant::now());
            return;
        }
        // Only match errors on completed output lines (never while typing on a prompt line)
        // and never on echoed prompt command lines like `user@host ~ % echo "error: hi"`.
        if terminated && !has_shell_prompt_prefix(&line) && looks_like_terminal_error(&line) {
            self.pending_attention = Some(TerminalAttention::Error);
        } else if !terminated && looks_like_terminal_question(&line) {
            self.pending_attention = Some(TerminalAttention::Question);
        }
    }
}

fn has_shell_prompt_prefix(raw_line: &str) -> bool {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return false;
    }
    for delim in ["$ ", "# ", "% ", "❯ ", "➜ ", "› ", "» ", "λ "] {
        if let Some(pos) = trimmed.find(delim) {
            let prefix = trimmed[..pos].trim();
            // Prompt prefixes are short and typically contain user@host, path, or bracketed info
            // (unlike `zsh: command not found:` or `E: Unable to locate`).
            if !prefix.is_empty()
                && prefix.len() <= 80
                && !prefix.contains("error")
                && !prefix.contains("ERROR")
                && (prefix.contains('@')
                    || prefix.contains('~')
                    || prefix.contains('/')
                    || prefix.starts_with('['))
            {
                return true;
            }
        }
    }
    if let Some(pos) = trimmed.find('>') {
        let prefix = trimmed[..pos].trim();
        if !prefix.is_empty()
            && prefix.len() <= 80
            && (prefix.starts_with("PS ")
                || prefix == "PS"
                || is_windows_drive_path(prefix))
        {
            return true;
        }
    }
    false
}

/// Detects interactive terminal questions / prompts waiting for user input
/// (e.g. `Do you want to continue? [Y/n]`, `[sudo] password for user:`, `(yes/no/[fingerprint])?`,
/// `Proceed?`, `Enter passphrase:`).
pub fn looks_like_terminal_question(raw_line: &str) -> bool {
    let line = raw_line.trim();
    if line.is_empty() || line.len() > 220 || is_idle_shell_prompt(line) {
        return false;
    }
    if extract_inline_progress_percent(line, true).is_some() {
        return false;
    }
    let lower = line.to_ascii_lowercase();

    // High-confidence yes/no confirmation prompts
    for pat in [
        "[y/n]",
        "(y/n)",
        "[yes/no]",
        "(yes/no)",
        "(yes/no/[fingerprint])",
        "do you want to continue",
        "proceed with installation",
        "are you sure",
        "continue?",
        "proceed?",
        "confirm?",
        "press enter to continue",
        "press any key",
    ] {
        if lower.contains(pat) {
            return true;
        }
    }

    // Password / sudo / SSH passphrase / 2FA prompts
    for pat in [
        "[sudo] password",
        "password for ",
        "password:",
        "passphrase for ",
        "enter passphrase",
        "enter password",
        "verification code:",
        "enter pin",
        "passcode:",
        "one-time password",
    ] {
        if lower.contains(pat) {
            return true;
        }
    }

    // Generic interactive question on an unterminated line ending in `?` (excluding URLs)
    if line.ends_with('?') && !lower.contains("http://") && !lower.contains("https://") {
        return true;
    }

    // Interactive prompt ending with `:` using prompt phrasing
    if line.ends_with(':') {
        for lead in [
            "enter ",
            "select ",
            "choose ",
            "specify ",
            "input ",
            "type ",
            "overwrite ",
            "replace ",
        ] {
            if lower.starts_with(lead) || lower.contains(&format!(" {lead}")) {
                return true;
            }
        }
    }

    false
}

/// Detects high-signal CLI / system / build error lines while avoiding false positives on prose.
pub fn looks_like_terminal_error(raw_line: &str) -> bool {
    let line = raw_line.trim();
    if line.is_empty() || line.len() > 300 || is_idle_shell_prompt(line) {
        return false;
    }

    // Case-sensitive anchored prefixes (apt `E: `, npm `ERR!`, make `***`, etc.)
    for prefix in [
        "E: ",
        "ERROR:",
        "ERROR ",
        "FATAL:",
        "FATAL ",
        "fatal:",
        "error:",
        "error[",
        "dpkg: error",
        "npm ERR!",
        "ERR!",
        "make: ***",
        "Traceback (most recent call last):",
        "panic:",
        "FAIL\t",
        "Segmentation fault",
    ] {
        if line.starts_with(prefix) {
            return true;
        }
    }

    // Unmistakable error phrases anywhere in a CLI error line
    let lower = line.to_ascii_lowercase();
    for phrase in [
        ": command not found",
        ": no such file or directory",
        ": permission denied",
        "permission denied (publickey",
        ": connection refused",
        ": connection timed out",
        "host key verification failed",
        "could not resolve hostname",
        "unable to locate package",
        "could not get lock",
        "returned an error code",
        "error: could not compile",
        "error: aborting due to",
        "build failed",
        "compilation failed",
        "panicked at ",
        // Windows PowerShell & CMD error signatures
        "is not recognized as the name of a cmdlet",
        "is not recognized as an internal or external command",
        "fullyqualifiederrorid",
        "cannot find path ",
        "the system cannot find the path specified",
        "the system cannot find the file specified",
        "access is denied.",
        "unable to connect to the remote server",
        "running scripts is disabled on this system",
    ] {
        if lower.contains(phrase) {
            return true;
        }
    }

    false
}

/// Extracts a `0..=100` progress percentage from a terminal progress line while rejecting
/// ordinary output (like `df -h`, `free`, or log lines that merely contain a `%` sign).
pub fn extract_inline_progress_percent(raw_line: &str, in_place: bool) -> Option<u8> {
    let line = raw_line.trim();
    if line.is_empty() || line.len() > 240 || !line.contains('%') {
        return None;
    }

    // 1. `apt` / `apt-get` bottom progress bar: `Progress: [ 45%]` or `Progress: [100%]`
    if let Some(idx) = line.find("Progress:") {
        let after = &line[idx + "Progress:".len()..];
        if let Some(open) = after.find('[')
            && let Some(close) = after[open + 1..].find(']')
        {
            let inside = after[open + 1..open + 1 + close].trim();
            if let Some(pct) = parse_trailing_percent(inside) {
                return Some(pct);
            }
        }
    }

    // 2. `apt update` / `apt install` download line: `45% [Working]`, `62% [3 Packages 12 MB/20 MB 62%]`
    if let Some(pct) = parse_leading_percent_before_bracket(line) {
        return Some(pct);
    }

    // 3. `apt` metadata stage lines: `Reading package lists... 45%`
    for prefix in [
        "Reading package lists...",
        "Building dependency tree...",
        "Reading state information...",
    ] {
        if let Some(rest) = line.strip_prefix(prefix)
            && let Some(pct) = parse_trailing_percent(rest.trim())
        {
            return Some(pct);
        }
    }

    // 4. `git` clone / fetch / checkout progress lines
    for git_stage in [
        "Receiving objects:",
        "Resolving deltas:",
        "Compressing objects:",
        "Counting objects:",
        "Writing objects:",
        "Updating files:",
        "Checking out files:",
    ] {
        if let Some(idx) = line.find(git_stage) {
            let after = &line[idx + git_stage.len()..];
            if let Some(pct) = find_first_percent(after) {
                return Some(pct);
            }
        }
    }

    // 5. Lines with visual progress bar glyphs (`###`, `===`, Unicode blocks `█▓▒░━▏▎▍▌▋▊▉`)
    let has_bar_glyph = line.contains("###")
        || line.contains("===")
        || line.contains("==>")
        || line.contains("-->")
        || line.chars().any(|c| {
            matches!(
                c,
                '█' | '▓' | '▒' | '░' | '━' | '╸' | '▏' | '▎' | '▍' | '▌' | '▋' | '▊' | '▉'
            )
        });
    if has_bar_glyph && let Some(pct) = find_first_percent(line) {
        return Some(pct);
    }

    // 6. In-place (`\r`-overwritten) transfer lines (`rsync --progress`, `scp`, `wget`, `curl`, `pv`)
    if in_place {
        let lower = line.to_ascii_lowercase();
        let has_transfer_cue = lower.contains("b/s")
            || lower.contains("eta")
            || lower.contains("xfr#")
            || lower.contains("it/s")
            || lower.contains("kb ")
            || lower.contains("mb ")
            || lower.contains("gb ")
            || lower.contains("kib")
            || lower.contains("mib")
            || lower.contains("gib")
            || (line.contains('(') && line.contains('/') && line.contains(')'));
        if has_transfer_cue && let Some(pct) = find_first_percent(line) {
            return Some(pct);
        }
    }

    None
}

fn parse_leading_percent_before_bracket(line: &str) -> Option<u8> {
    let pct_idx = line.find('%')?;
    if pct_idx == 0 || pct_idx > 6 {
        return None;
    }
    let after = line[pct_idx + 1..].trim_start();
    if !after.starts_with('[') {
        return None;
    }
    parse_percent_number(&line[..pct_idx])
}

fn parse_trailing_percent(s: &str) -> Option<u8> {
    let before = s.strip_suffix('%')?.trim();
    parse_percent_number(before)
}

fn find_first_percent(s: &str) -> Option<u8> {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'%' {
            continue;
        }
        let mut start = idx;
        while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
            start -= 1;
        }
        if start == idx {
            continue;
        }
        // Reject tokens glued onto an identifier/word like `foo45%`.
        if start > 0 && (bytes[start - 1].is_ascii_alphabetic() || bytes[start - 1] == b'_') {
            continue;
        }
        if let Some(pct) = parse_percent_number(&s[start..idx]) {
            return Some(pct);
        }
    }
    None
}

fn parse_percent_number(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 6 {
        return None;
    }
    if let Ok(v) = trimmed.parse::<u16>() {
        return (v <= 100).then_some(v as u8);
    }
    if let Ok(f) = trimmed.parse::<f32>()
        && f.is_finite()
        && (0.0..=100.0).contains(&f)
    {
        return Some(f.round() as u8);
    }
    None
}

/// Returns `true` when `line` looks like an idle shell prompt waiting for user input
/// (e.g. `nexia@ubuntu:~$`, `[root@box /etc]#`, `~/project ❯`, `nexia@mac ~ %`).
/// Carefully excludes progress lines ending in `<digit>%` or `###`.
pub fn is_idle_shell_prompt(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.len() > 140 {
        return false;
    }
    if trimmed.contains("Progress:") || trimmed.contains("ETA") {
        return false;
    }
    let last = match trimmed.chars().next_back() {
        Some(c) => c,
        None => return false,
    };
    let prev = trimmed.chars().rev().nth(1);
    match last {
        '$' | '❯' | '➜' | '›' | '»' | 'λ' => true,
        '#' => prev != Some('#'),
        '%' => !prev.is_some_and(|c| c.is_ascii_digit()),
        '>' => {
            // Avoid matching ASCII progress arrows like `===>` or `--->`.
            !matches!(prev, Some('=' | '-' | '>'))
                && (trimmed.contains(':') || trimmed.contains('/') || trimmed.contains('~') || trimmed.contains('@'))
        }
        _ => false,
    }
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
    osc: OscScanner,
    scraper: ProgressScraper,
    wheel_remainder: f32,
    cols: usize,
    rows: usize,
    log_file: Option<File>,
    log_path: Option<PathBuf>,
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
                osc: OscScanner::default(),
                scraper: ProgressScraper::default(),
                wheel_remainder: 0.0,
                cols,
                rows,
                log_file: None,
                log_path: None,
            }),
            dirty: AtomicBool::new(true),
            title,
            pty_reply,
        }
    }

    pub fn enable_session_log(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path_buf = path.as_ref().to_path_buf();
        if let Some(parent) = path_buf.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path_buf)?;
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(ref mut prev) = guard.log_file {
                let _ = prev.flush();
            }
            guard.log_file = Some(file);
            guard.log_path = Some(path_buf);
        }
        Ok(())
    }

    pub fn disable_session_log(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut file) = guard.log_file.take() {
                let _ = file.flush();
            }
            guard.log_path = None;
        }
    }

    pub fn is_logging(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.log_file.is_some())
            .unwrap_or(false)
    }

    pub fn log_path(&self) -> Option<PathBuf> {
        self.inner.lock().ok().and_then(|s| s.log_path.clone())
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
            let EngineState {
                term,
                parser,
                osc,
                scraper,
                ..
            } = &mut *state;
            osc.feed(bytes);
            parser.advance(term, bytes);
            let alt = term.mode().contains(TermMode::ALT_SCREEN);
            scraper.feed(bytes, alt);
            // Edge-triggered: clear scraped % only when a fresh prompt or CWD sequence arrived.
            if std::mem::take(&mut osc.just_returned_to_prompt) {
                scraper.clear();
            }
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

    /// Consume trackpad motion locally or return the input requested by the active TUI.
    /// Shift reserves the wheel for the terminal's own scrollback.
    pub fn scroll_wheel(&self, delta_px: f32, cell: CellPoint, shift: bool) -> Option<Vec<u8>> {
        const PX_PER_LINE: f32 = 18.0;
        if !delta_px.is_finite() || delta_px == 0.0 {
            return None;
        }
        let mut state = self.inner.lock().ok()?;
        // Slow trackpad gestures arrive as many sub-line deltas. Don't make a
        // direction change fight the previous gesture's unfinished movement.
        if state.wheel_remainder.signum() != delta_px.signum() {
            state.wheel_remainder = 0.0;
        }
        let pixels = state.wheel_remainder + delta_px;
        state.wheel_remainder = pixels % PX_PER_LINE;
        let lines = (pixels / PX_PER_LINE) as i32;
        if lines == 0 {
            return None;
        }
        let mode = *state.term.mode();
        let up = lines > 0;
        let local = shift || state.term.grid().display_offset() != 0;
        let report = if !local && mode.intersects(TermMode::MOUSE_MODE) {
            let button = if up { 64 } else { 65 };
            let x = cell.col.min(state.cols - 1) + 1;
            let y = cell.row.min(state.rows - 1) + 1;
            if mode.contains(TermMode::SGR_MOUSE) {
                format!("\x1b[<{button};{x};{y}M").into_bytes()
            } else {
                let mut bytes = vec![0x1b, b'[', b'M', 32 + button];
                for coord in [x, y] {
                    if mode.contains(TermMode::UTF8_MOUSE) {
                        let c = char::from_u32(32 + coord.min(2015) as u32)?;
                        bytes.extend_from_slice(c.encode_utf8(&mut [0; 2]).as_bytes());
                    } else {
                        bytes.push(32 + coord.min(223) as u8);
                    }
                }
                bytes
            }
        } else if !local && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let prefix = if mode.contains(TermMode::APP_CURSOR) { b'O' } else { b'[' };
            vec![0x1b, prefix, if up { b'A' } else { b'B' }]
        } else {
            state.term.scroll_display(Scroll::Delta(lines));
            self.dirty.store(true, Ordering::Release);
            return None;
        };
        // Bound the input generated by a single accelerated wheel event.
        Some(report.repeat(lines.unsigned_abs().min(32) as usize))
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

    /// Follow the live cursor on input without erasing history or moving on output.
    pub fn scroll_to_bottom(&self) {
        if let Ok(mut state) = self.inner.lock()
            && state.term.grid().display_offset() != 0
        {
            state.term.scroll_display(Scroll::Bottom);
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

    pub fn is_alt_screen(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.term.mode().contains(TermMode::ALT_SCREEN))
            .unwrap_or(false)
    }

    pub fn take_cwd_update(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut s| s.osc.pending_cwd.take())
    }

    pub fn osc7_seen(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.osc.osc7_seen)
            .unwrap_or(false)
    }

    pub fn osc133_seen(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.osc.osc133_seen)
            .unwrap_or(false)
    }

    pub fn shell_command_running(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.osc.shell_command_running)
            .unwrap_or(false)
    }

    pub fn command_started_at(&self) -> Option<Instant> {
        self.inner
            .lock()
            .ok()
            .and_then(|s| s.osc.command_started_at)
    }

    pub fn osc_progress(&self) -> TerminalProgress {
        self.inner
            .lock()
            .map(|s| s.osc.osc_progress)
            .unwrap_or_default()
    }

    pub fn osc_progress_updated_at(&self) -> Option<Instant> {
        self.inner
            .lock()
            .ok()
            .and_then(|s| s.osc.osc_progress_updated_at)
    }

    pub fn clear_osc_progress(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.osc.osc_progress = TerminalProgress::default();
            state.osc.osc_progress_updated_at = None;
        }
    }

    pub fn scraped_progress(&self) -> Option<(u8, Instant)> {
        self.inner
            .lock()
            .ok()
            .and_then(|s| Some((s.scraper.percent?, s.scraper.updated_at?)))
    }

    pub fn clear_scraped_progress(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.scraper.clear();
        }
    }

    pub fn take_attention_event(&self) -> Option<TerminalAttention> {
        let Ok(mut state) = self.inner.lock() else {
            return None;
        };
        if state.term.mode().contains(TermMode::ALT_SCREEN) {
            state.osc.pending_exit_error = false;
            state.scraper.pending_attention = None;
            return None;
        }
        let exit_err = std::mem::take(&mut state.osc.pending_exit_error);
        let scraped = state.scraper.pending_attention.take();
        if exit_err {
            Some(TerminalAttention::Error)
        } else {
            scraped
        }
    }

    /// Reads the full visible text of the row where the terminal cursor currently sits.
    pub fn cursor_line_text(&self) -> String {
        let Ok(state) = self.inner.lock() else {
            return String::new();
        };
        let content = state.term.renderable_content();
        let line = content.cursor.point.line;
        let grid = state.term.grid();
        let mut s = String::with_capacity(state.cols);
        for c in 0..state.cols {
            let cell = &grid[line][Column(c)];
            if !cell.flags.contains(CellFlags::WIDE_CHAR_SPACER) {
                s.push(cell.c);
            }
        }
        s.trim_end().to_string()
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
        let grid = state.term.grid();
        let mut matches = Vec::new();
        let mut text = String::with_capacity(state.cols);
        let mut spans = Vec::with_capacity(state.cols);
        for row in 0..state.rows {
            let line = &grid[Line(row as i32 - grid.display_offset() as i32)];
            text.clear();
            spans.clear();
            for col in 0..state.cols {
                let cell = &line[Column(col)];
                if cell
                    .flags
                    .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                if case_sensitive {
                    text.push(cell.c);
                } else {
                    text.extend(cell.c.to_lowercase());
                }
                // A match uses UTF-8 byte offsets, while the highlight uses terminal columns.
                let width = if cell.flags.contains(CellFlags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                spans.resize(text.len(), (col, (col + width).min(state.cols)));
            }
            for (start, _) in text.match_indices(&needle) {
                matches.push((row, spans[start].0, spans[start + needle.len() - 1].1));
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
            is_wrap_padding: false,
        };
        let mut cells = vec![default_cell; cols * rows];
        let mut wrapped_rows = vec![false; rows];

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
            if flags.contains(CellFlags::WRAPLINE) {
                wrapped_rows[r] = true;
            }
            let (mut bg, mut is_default_bg) = resolve_bg(cell.bg, theme);
            let mut fg = resolve_color(cell.fg, theme, true, flags.contains(CellFlags::BOLD));
            if flags.contains(CellFlags::DIM) && !is_named_dim_color(cell.fg) {
                fg = dim_color(fg, bg);
            }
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
                is_wrap_padding: flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER),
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
            wrapped_rows,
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

fn is_named_dim_color(color: Color) -> bool {
    matches!(
        color,
        Color::Named(
            NamedColor::DimForeground
                | NamedColor::DimBlack
                | NamedColor::DimRed
                | NamedColor::DimGreen
                | NamedColor::DimYellow
                | NamedColor::DimBlue
                | NamedColor::DimMagenta
                | NamedColor::DimCyan
                | NamedColor::DimWhite
        )
    )
}

/// Blends a foreground color softly toward the background (~48% fg / 52% bg) for SGR 2 (`DIM`),
/// making shell inline predictions (PowerShell 7 PSReadLine, zsh-autosuggestions, fish) clearly
/// distinguishable from typed text on both dark and light themes.
fn dim_color(fg: Rgb, bg: Rgb) -> Rgb {
    let mix = |f: u8, b: u8| -> u8 { ((u16::from(f) * 48 + u16::from(b) * 52) / 100) as u8 };
    Rgb(mix(fg.0, bg.0), mix(fg.1, bg.1), mix(fg.2, bg.2))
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
            NamedColor::Foreground | NamedColor::BrightForeground => theme.fg,
            NamedColor::DimForeground => dim_color(theme.fg, theme.bg),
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
            NamedColor::DimBlack => dim_color(theme.ansi[0], theme.bg),
            NamedColor::DimRed => dim_color(theme.ansi[1], theme.bg),
            NamedColor::DimGreen => dim_color(theme.ansi[2], theme.bg),
            NamedColor::DimYellow => dim_color(theme.ansi[3], theme.bg),
            NamedColor::DimBlue => dim_color(theme.ansi[4], theme.bg),
            NamedColor::DimMagenta => dim_color(theme.ansi[5], theme.bg),
            NamedColor::DimCyan => dim_color(theme.ansi[6], theme.bg),
            NamedColor::DimWhite => dim_color(theme.ansi[7], theme.bg),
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

    #[test]
    fn copy_preserves_soft_wraps_and_explicit_line_breaks() {
        let engine = TerminalEngine::new(5, 5, 100);
        engine.advance(b"abcdefgh\r\nword next");
        let snap = engine.snapshot(&theme_by_id("dark-copper"));
        let sel = TextSelection {
            anchor: CellPoint { row: 3, col: 3 },
            focus: CellPoint { row: 0, col: 0 },
        };
        assert_eq!(snap.extract_text(sel), "abcdefgh\nword next");
    }

    #[test]
    fn wide_glyph_wrap_margin_is_not_part_of_the_preceding_word() {
        let engine = TerminalEngine::new(5, 3, 100);
        engine.advance("abcd你".as_bytes());
        let snap = engine.snapshot(&theme_by_id("dark-copper"));
        assert!(snap.word_bounds_at(0, 4).is_none());
        assert_eq!(snap.word_bounds_at(0, 3).unwrap().focus.col, 3);
        assert_eq!(snap.word_bounds_at(1, 1).unwrap().anchor.col, 0);
        let selection = TextSelection {
            anchor: CellPoint { row: 0, col: 0 },
            focus: CellPoint { row: 1, col: 1 },
        };
        assert_eq!(snap.extract_text(selection), "abcd你");
    }

    #[test]
    fn search_returns_physical_columns_for_wide_text() {
        let engine = TerminalEngine::new(20, 3, 100);
        engine.advance("a你好B日本語".as_bytes());
        assert_eq!(engine.find_visible_matches("你好", true), [(0, 1, 5)]);
        assert_eq!(engine.find_visible_matches("好b日", false), [(0, 3, 8)]);
        assert_eq!(engine.find_visible_matches("日本語", true), [(0, 6, 12)]);
    }

    #[test]
    fn extracts_single_multiline_and_reverse_selections() {
        let engine = TerminalEngine::new(30, 5, 100);
        engine.advance(b"hello world   \r\nsecond line\r\nthird row\r\n");
        let snap = engine.snapshot(&theme_by_id("dark-copper"));

        // Single-line forward selection (with trailing spaces trimmed)
        let single = TextSelection {
            anchor: CellPoint { row: 0, col: 6 },
            focus: CellPoint { row: 0, col: 15 },
        };
        assert!(!single.is_empty());
        assert!(single.contains(0, 6));
        assert!(single.contains(0, 15));
        assert!(!single.contains(0, 5));
        assert_eq!(snap.extract_text(single), "world");

        // Single-cell selection is inclusive and copies 1 character
        let one_char = TextSelection {
            anchor: CellPoint { row: 0, col: 0 },
            focus: CellPoint { row: 0, col: 0 },
        };
        assert!(one_char.is_empty());
        assert!(one_char.contains(0, 0));
        assert_eq!(snap.extract_text(one_char), "h");

        // Multi-line reverse-direction drag (focus < anchor)
        let reverse_multi = TextSelection {
            anchor: CellPoint { row: 2, col: 4 },
            focus: CellPoint { row: 0, col: 6 },
        };
        assert_eq!(
            reverse_multi.normalized(),
            (
                CellPoint { row: 0, col: 6 },
                CellPoint { row: 2, col: 4 }
            )
        );
        assert!(reverse_multi.contains(1, 0));
        assert!(reverse_multi.contains(2, 4));
        assert!(!reverse_multi.contains(2, 5));
        assert_eq!(
            snap.extract_text(reverse_multi),
            "world\nsecond line\nthird"
        );
    }

    #[test]
    fn word_bounds_selects_identifiers_ips_and_paths() {
        let engine = TerminalEngine::new(60, 4, 100);
        engine.advance(b"ssh admin@10.20.30.40:/var/log/app_1-prod.log -p 22\r\n");
        let snap = engine.snapshot(&theme_by_id("dark-copper"));

        // Double-click inside IP/path/user@host token
        let sel = snap.word_bounds_at(0, 12).expect("word expected");
        assert_eq!(
            snap.extract_text(sel),
            "admin@10.20.30.40:/var/log/app_1-prod.log"
        );

        // Double-click on identifier `ssh`
        let ssh_sel = snap.word_bounds_at(0, 1).expect("word expected");
        assert_eq!(
            ssh_sel,
            TextSelection {
                anchor: CellPoint { row: 0, col: 0 },
                focus: CellPoint { row: 0, col: 2 },
            }
        );
        assert_eq!(snap.extract_text(ssh_sel), "ssh");

        // Double-click on whitespace returns None
        assert_eq!(snap.word_bounds_at(0, 3), None);
        // Out of bounds returns None
        assert_eq!(snap.word_bounds_at(10, 0), None);
    }

    #[test]
    fn session_logging_lifecycle_writes_and_closes_file() {
        let engine = TerminalEngine::new(40, 10, 100);
        assert!(!engine.is_logging());
        assert!(engine.log_path().is_none());

        let log_file = std::env::temp_dir().join(format!(
            "termledge-session-log-test-{}.log",
            uuid::Uuid::new_v4()
        ));

        engine
            .enable_session_log(&log_file)
            .expect("enable session log");
        assert!(engine.is_logging());
        assert_eq!(engine.log_path().as_deref(), Some(log_file.as_path()));

        engine.advance(b"first chunk\r\n");
        engine.advance(b"second chunk\r\n");
        engine.disable_session_log();

        assert!(!engine.is_logging());
        assert!(engine.log_path().is_none());

        // Bytes after disabling must not be written
        engine.advance(b"after disable\r\n");

        let contents = std::fs::read(&log_file).expect("read session log");
        assert_eq!(contents, b"first chunk\r\nsecond chunk\r\n");
        let _ = std::fs::remove_file(&log_file);
    }

    #[test]
    fn osc_scanner_parses_cwd_progress_and_shell_integration_across_chunks() {
        let engine = TerminalEngine::new(80, 24, 100);

        // Split OSC 7 across two byte chunks with percent-encoding and ST terminator.
        engine.advance(b"\x1b]7;file://myhost/Users/nexia/My%20");
        assert_eq!(engine.take_cwd_update(), None);
        engine.advance(b"Docs/project\x1b\\");
        assert!(engine.osc7_seen());
        assert_eq!(
            engine.take_cwd_update().as_deref(),
            Some("/Users/nexia/My Docs/project")
        );
        assert_eq!(engine.take_cwd_update(), None);

        // OSC 9;4 progress states (normal, indeterminate, paused, error, hidden)
        engine.advance(b"\x1b]9;4;1;42\x07");
        assert_eq!(
            engine.osc_progress(),
            TerminalProgress {
                kind: ProgressKind::Normal,
                percent: 42
            }
        );
        engine.advance(b"\x1b]9;4;3\x07");
        assert_eq!(engine.osc_progress().kind, ProgressKind::Indeterminate);
        engine.advance(b"\x1b]9;4;4;75\x1b\\");
        assert_eq!(
            engine.osc_progress(),
            TerminalProgress {
                kind: ProgressKind::Paused,
                percent: 75
            }
        );
        engine.advance(b"\x1b]9;4;2\x07");
        assert_eq!(
            engine.osc_progress(),
            TerminalProgress {
                kind: ProgressKind::Error,
                percent: 100
            }
        );

        // OSC 133;C marks command running and clears stale Error progress
        engine.advance(b"\x1b]133;C\x07");
        assert!(engine.osc133_seen());
        assert!(engine.shell_command_running());
        assert_eq!(engine.osc_progress().kind, ProgressKind::Hidden);

        // OSC 133;D;0 marks command finished
        engine.advance(b"\x1b]133;D;0\x07");
        assert!(!engine.shell_command_running());
    }

    #[test]
    fn smart_cd_filter_accepts_simple_cd_and_rejects_compound_commands() {
        // Accepted standalone forms
        assert_eq!(parse_smart_cd_command("cd"), Some(SmartCdTarget::Home));
        assert_eq!(parse_smart_cd_command("  cd ~  "), Some(SmartCdTarget::Home));
        assert_eq!(parse_smart_cd_command("cd -"), Some(SmartCdTarget::Previous));
        assert_eq!(
            parse_smart_cd_command("cd /var/log"),
            Some(SmartCdTarget::Path("/var/log".into()))
        );
        assert_eq!(
            parse_smart_cd_command("cd \"My Folder/sub dir\""),
            Some(SmartCdTarget::Path("My Folder/sub dir".into()))
        );
        assert_eq!(
            parse_smart_cd_command("cd My\\ Folder"),
            Some(SmartCdTarget::Path("My Folder".into()))
        );
        assert_eq!(
            parse_smart_cd_command("cd -P ../build"),
            Some(SmartCdTarget::Path("../build".into()))
        );
        assert_eq!(
            parse_smart_cd_command("cd -- -weird"),
            Some(SmartCdTarget::Path("-weird".into()))
        );

        // Rejected compound / long / scripted commands
        assert_eq!(parse_smart_cd_command("cd /tmp && make && cd -"), None);
        assert_eq!(parse_smart_cd_command("cd /var/log; tail -f syslog"), None);
        assert_eq!(parse_smart_cd_command("cd /tmp || echo fail"), None);
        assert_eq!(parse_smart_cd_command("(cd build && cmake ..)"), None);
        assert_eq!(parse_smart_cd_command("cd /tmp &"), None);
        assert_eq!(parse_smart_cd_command("cd $(mktemp -d)"), None);
        assert_eq!(parse_smart_cd_command("cd \"$HOME/work\""), None);
        assert_eq!(parse_smart_cd_command("cd foo*"), None);
        assert_eq!(parse_smart_cd_command("echo 'cd /etc'"), None);
        assert_eq!(parse_smart_cd_command("cd a b"), None);
        assert_eq!(parse_smart_cd_command("cd /tmp | cat"), None);

        // Prompt extraction + resolution
        assert_eq!(
            extract_command_from_prompt_line("nexia@arch:~/code$ cd ../docs"),
            "cd ../docs"
        );
        assert_eq!(
            extract_command_from_prompt_line("~/code ❯ cd /opt/app"),
            "cd /opt/app"
        );
        assert_eq!(
            resolve_smart_cd_path(
                &SmartCdTarget::Path("../docs".into()),
                "/home/nexia/code",
                Some("/home/nexia"),
                Some("/tmp")
            )
            .as_deref(),
            Some("/home/nexia/docs")
        );
        assert_eq!(
            resolve_smart_cd_path(
                &SmartCdTarget::Path("~/src".into()),
                "/var/log",
                Some("/home/nexia"),
                None
            )
            .as_deref(),
            Some("/home/nexia/src")
        );
        assert_eq!(
            resolve_smart_cd_path(
                &SmartCdTarget::Previous,
                "/var/log",
                Some("/home/nexia"),
                Some("/opt/app")
            )
            .as_deref(),
            Some("/opt/app")
        );
    }

    #[test]
    fn progress_scraper_handles_apt_rsync_curl_git_and_rejects_df() {
        // apt install CSI-positioned bottom bar
        let engine = TerminalEngine::new(80, 24, 100);
        engine.advance(b"\x1b7\x1b[24;0f\x1b[42m\x1b[30mProgress: [ 42%]\x1b[49m\x1b[39m [####......]\x1b8");
        assert_eq!(engine.scraped_progress().map(|(p, _)| p), Some(42));

        // apt update download line
        engine.advance(b"\r68% [3 Packages 12.4 MB/18.2 MB 68%]");
        assert_eq!(engine.scraped_progress().map(|(p, _)| p), Some(68));

        // apt metadata reading line
        assert_eq!(
            extract_inline_progress_percent("Reading package lists... 85%", false),
            Some(85)
        );

        // curl -# / tqdm / wget / git / rsync / scp
        assert_eq!(
            extract_inline_progress_percent("##################### 54.6%", true),
            Some(55)
        );
        assert_eq!(
            extract_inline_progress_percent("Downloading 73%|█████████   | 73/100", true),
            Some(73)
        );
        assert_eq!(
            extract_inline_progress_percent("Receiving objects:  91% (910/1000)", false),
            Some(91)
        );
        assert_eq!(
            extract_inline_progress_percent("  12,345,678  67%   12.3MB/s    0:00:03 (xfr#1)", true),
            Some(67)
        );
        assert_eq!(
            extract_inline_progress_percent("archive.tar.gz   82%   10MB   2.1MB/s   00:02 ETA", true),
            Some(82)
        );

        // Ordinary output like `df -h` or random logs must NOT trigger progress
        assert_eq!(
            extract_inline_progress_percent("/dev/sda1       50G   25G   25G  50% /", false),
            None
        );
        assert_eq!(
            extract_inline_progress_percent("CPU usage is at 80% today", false),
            None
        );

        // Idle prompt detector accepts real prompts and rejects progress output
        assert!(is_idle_shell_prompt("nexia@ubuntu:~$ "));
        assert!(is_idle_shell_prompt("root@server:/etc#"));
        assert!(is_idle_shell_prompt("~/project ❯"));
        assert!(is_idle_shell_prompt("nexia@mac ~ %"));
        assert!(!is_idle_shell_prompt("Progress: [ 45%]"));
        assert!(!is_idle_shell_prompt("Reading package lists... 45%"));
        assert!(!is_idle_shell_prompt("########"));
    }

    #[test]
    fn attention_detector_catches_questions_and_errors_without_false_positives() {
        let engine = TerminalEngine::new(80, 24, 100);

        // apt confirmation question (unterminated interactive line)
        engine.advance(b"Do you want to continue? [Y/n] ");
        assert_eq!(
            engine.take_attention_event(),
            Some(TerminalAttention::Question)
        );
        assert_eq!(engine.take_attention_event(), None);

        // sudo password prompt
        engine.advance(b"\r\n[sudo] password for nexia: ");
        assert_eq!(
            engine.take_attention_event(),
            Some(TerminalAttention::Question)
        );

        // SSH host fingerprint question
        engine.advance(b"\r\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ");
        assert_eq!(
            engine.take_attention_event(),
            Some(TerminalAttention::Question)
        );

        // apt error line
        engine.advance(b"\r\nE: Unable to locate package nonexistent-pkg\r\n");
        assert_eq!(engine.take_attention_event(), Some(TerminalAttention::Error));

        // rustc/cargo error line
        engine.advance(b"error[E0425]: cannot find value `x` in this scope\r\n");
        assert_eq!(engine.take_attention_event(), Some(TerminalAttention::Error));

        // OSC 133;D;1 non-zero exit code -> Error; OSC 133;D;130 (Ctrl-C) -> None; OSC 133;D;0 -> None
        engine.advance(b"\x1b]133;D;1\x07");
        assert_eq!(engine.take_attention_event(), Some(TerminalAttention::Error));
        engine.advance(b"\x1b]133;D;130\x07");
        assert_eq!(engine.take_attention_event(), None);
        engine.advance(b"\x1b]133;D;0\x07");
        assert_eq!(engine.take_attention_event(), None);

        // Normal output, echoed prompt commands, and URLs with `?` must NOT trigger Question or Error
        engine.advance(b"nexia@Ajis-MacBook-Pro ~ % echo \"error: hello\"\r\n");
        assert_eq!(engine.take_attention_event(), None);
        engine.advance(b"PS C:\\Users\\nexia> echo \"error: hello\"\r\n");
        assert_eq!(engine.take_attention_event(), None);
        engine.advance(b"nexia@Ajis-MacBook-Pro ~ % error: typing");
        assert_eq!(engine.take_attention_event(), None);
        engine.advance(b"\r\nFetched https://example.com/pkg?version=1\r\n");
        assert_eq!(engine.take_attention_event(), None);
        engine.advance(b"All 42 packages are up to date.\r\n");
        assert_eq!(engine.take_attention_event(), None);

        // Windows PowerShell & CMD prompt extraction, cd resolution, idle check, and errors
        assert_eq!(
            extract_command_from_prompt_line("PS C:\\Users\\nexia> Start-Sleep 5"),
            "Start-Sleep 5"
        );
        assert_eq!(
            extract_command_from_prompt_line("C:\\Users\\nexia>cd ..\\Public"),
            "cd ..\\Public"
        );
        assert!(is_idle_shell_prompt("PS C:\\Users\\nexia>"));
        assert!(is_idle_shell_prompt("C:\\Users\\nexia>"));
        let win_cd = parse_smart_cd_command("cd ..\\Public").expect("windows cd accepted");
        assert_eq!(
            resolve_smart_cd_path(&win_cd, "C:\\Users\\nexia", Some("C:\\Users\\nexia"), None)
                .as_deref(),
            Some("C:\\Users\\Public")
        );
        let win_drive = parse_smart_cd_command("cd /d D:\\Projects\\app").expect("cmd /d accepted");
        assert_eq!(
            resolve_smart_cd_path(
                &win_drive,
                "C:\\Users\\nexia",
                Some("C:\\Users\\nexia"),
                None
            )
            .as_deref(),
            Some("D:\\Projects\\app")
        );
        engine.advance(
            b"foo : The term 'foo' is not recognized as the name of a cmdlet, function.\r\n",
        );
        assert_eq!(engine.take_attention_event(), Some(TerminalAttention::Error));
        engine.advance(b"'bar' is not recognized as an internal or external command,\r\n");
        assert_eq!(engine.take_attention_event(), Some(TerminalAttention::Error));
    }

    #[test]
    fn dim_sgr2_softens_inline_prediction_and_command_summary_picks_1_or_2_words() {
        let theme = theme_by_id("dark-copper");
        let engine = TerminalEngine::new(60, 4, 100);
        // PowerShell 7 InlinePrediction emits SGR 3;2 (italic + dim) for ghost text
        engine.advance(b"winget \x1b[3;2minstall\x1b[0m");
        let snap = engine.snapshot(&theme);
        // Normal 'w' uses full theme.fg; dimmed 'i' at col 7 is blended softly toward theme.bg
        assert_eq!(snap.cells[0].fg, theme.fg);
        assert!(snap.cells[7].italic);
        assert_ne!(snap.cells[7].fg, theme.fg);
        assert!(snap.cells[7].fg.0 < theme.fg.0 && snap.cells[7].fg.0 > theme.bg.0);

        // Command tab-title summarizer
        assert_eq!(
            summarize_running_command("winget install OpenVPNTechnologies.OpenVPN").as_deref(),
            Some("winget install")
        );
        assert_eq!(
            summarize_running_command("sudo apt install -y nginx").as_deref(),
            Some("apt install")
        );
        assert_eq!(
            summarize_running_command("Start-Sleep 5").as_deref(),
            Some("Start-Sleep")
        );
        assert_eq!(
            summarize_running_command("nvim src/main.rs").as_deref(),
            Some("nvim")
        );
        assert_eq!(
            summarize_running_command("cargo test --workspace").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            summarize_running_command("C:\\Windows\\System32\\ping.exe 1.1.1.1").as_deref(),
            Some("ping")
        );
    }
}
