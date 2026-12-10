//! Scrollback buffer for the serial stream.
//!
//! Incoming bytes are stored as *logical* lines (text between newlines), never
//! as screen rows. Wrapping to the terminal width happens only when the view is
//! rendered, so resizing the terminal re-flows the text instead of losing it.
//!
//! The buffer also contains a small line-oriented terminal emulator: it
//! decodes UTF-8 across read boundaries, handles CR/LF/BS/TAB, SGR colours and
//! the in-line editing sequences that shells use (erase line, delete/insert
//! characters, cursor left/right). Full-screen cursor addressing is ignored.

use std::collections::VecDeque;

use chrono::{DateTime, Local};
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthChar;

/// A line longer than this is broken, so a stream with no newlines cannot
/// grow a single line forever.
const MAX_LINE_CELLS: usize = 16 * 1024;
const MAX_CSI_LEN: usize = 64;
const TAB_STOP: usize = 8;

/// Display attributes of one cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub mods: Modifier,
}

impl Attr {
    pub const PLAIN: Attr = Attr {
        fg: None,
        bg: None,
        mods: Modifier::empty(),
    };
    /// Text typed locally (local echo).
    pub const LOCAL: Attr = Attr {
        fg: Some(Color::Cyan),
        bg: None,
        mods: Modifier::empty(),
    };
    /// Messages from slickom itself.
    pub const SYSTEM: Attr = Attr {
        fg: Some(Color::Yellow),
        bg: None,
        mods: Modifier::ITALIC,
    };

    pub fn style(self) -> Style {
        let mut s = Style::new().add_modifier(self.mods);
        if let Some(fg) = self.fg {
            s = s.fg(fg);
        }
        if let Some(bg) = self.bg {
            s = s.bg(bg);
        }
        s
    }
}

impl Default for Attr {
    fn default() -> Self {
        Attr::PLAIN
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub attr: Attr,
}

impl Cell {
    fn blank() -> Self {
        Cell {
            ch: ' ',
            attr: Attr::PLAIN,
        }
    }

    fn width(&self) -> usize {
        self.ch.width().unwrap_or(1).max(1)
    }
}

#[derive(Clone, Debug)]
pub struct Line {
    pub cells: Vec<Cell>,
    pub time: DateTime<Local>,
}

impl Line {
    fn new() -> Self {
        Line {
            cells: Vec::new(),
            time: Local::now(),
        }
    }

    pub fn text(&self) -> String {
        let s: String = self.cells.iter().map(|c| c.ch).collect();
        s.trim_end().to_string()
    }
}

/// A position in the scrollback: a logical line (by its stable id) and a
/// wrapped row inside it. Ordering is top-to-bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: u64,
    pub row: usize,
}

/// One screen row of the rendered view: cells `start..end` of line `line`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRef {
    pub line: u64,
    pub start: usize,
    pub end: usize,
    /// True for the first row of a logical line (gets the timestamp).
    pub first: bool,
}

#[derive(Debug)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    Csi(String),
    Osc,
    OscEscape,
    /// DCS / SOS / PM / APC strings: swallowed until ST.
    Str,
    StrEscape,
}

pub struct Scrollback {
    lines: VecDeque<Line>,
    /// Number of lines dropped from the front; gives lines stable ids.
    dropped: u64,
    max_lines: usize,
    /// Cursor column (in cells) within the last (active) line.
    col: usize,
    attr: Attr,
    state: State,
    utf8: Vec<u8>,
    /// Completed lines, queued until the app takes them (capture file,
    /// completion vocabulary).
    completed: Vec<Line>,
}

impl Scrollback {
    pub fn new(max_lines: usize) -> Self {
        let mut lines = VecDeque::new();
        lines.push_back(Line::new());
        Scrollback {
            lines,
            dropped: 0,
            max_lines: max_lines.max(1),
            col: 0,
            attr: Attr::PLAIN,
            state: State::Ground,
            utf8: Vec::new(),
            completed: Vec::new(),
        }
    }

    // ----- feeding data -------------------------------------------------

    /// Feed raw bytes received from the device.
    pub fn feed(&mut self, data: &[u8]) {
        for &b in data {
            self.feed_byte(b);
        }
    }

    fn feed_byte(&mut self, b: u8) {
        if self.utf8.is_empty() {
            if b < 0x80 {
                self.process(b as char);
                return;
            }
            if utf8_len(b).is_none() {
                self.process(char::REPLACEMENT_CHARACTER);
                return;
            }
            self.utf8.push(b);
            return;
        }
        if b & 0xC0 != 0x80 {
            // Broken sequence: emit a replacement and reprocess this byte.
            self.utf8.clear();
            self.process(char::REPLACEMENT_CHARACTER);
            self.feed_byte(b);
            return;
        }
        self.utf8.push(b);
        if Some(self.utf8.len()) == utf8_len(self.utf8[0]) {
            let ch = std::str::from_utf8(&self.utf8)
                .ok()
                .and_then(|s| s.chars().next())
                .unwrap_or(char::REPLACEMENT_CHARACTER);
            self.utf8.clear();
            self.process(ch);
        }
    }

    fn process(&mut self, c: char) {
        let state = std::mem::replace(&mut self.state, State::Ground);
        self.state = match state {
            State::Ground => {
                if c == '\x1b' {
                    State::Escape
                } else if is_control(c) {
                    self.control(c);
                    State::Ground
                } else {
                    self.put_char(c, self.attr);
                    State::Ground
                }
            }
            State::Escape => match c {
                '[' => State::Csi(String::new()),
                ']' => State::Osc,
                'P' | 'X' | '^' | '_' => State::Str,
                '\x1b' => State::Escape,
                '\x20'..='\x2f' => State::EscapeIntermediate,
                c if is_control(c) => {
                    self.control(c);
                    State::Escape
                }
                // Any other final byte (ESC 7, ESC c, ...) is ignored.
                _ => State::Ground,
            },
            State::EscapeIntermediate => match c {
                '\x20'..='\x2f' => State::EscapeIntermediate,
                _ => State::Ground,
            },
            State::Csi(mut params) => match c {
                '\x30'..='\x3f' | '\x20'..='\x2f' if params.len() < MAX_CSI_LEN => {
                    params.push(c);
                    State::Csi(params)
                }
                '\x40'..='\x7e' => {
                    self.csi(&params, c);
                    State::Ground
                }
                '\x1b' => State::Escape,
                c if is_control(c) => {
                    self.control(c);
                    State::Csi(params)
                }
                _ => State::Ground,
            },
            State::Osc => match c {
                '\x07' => State::Ground,
                '\x1b' => State::OscEscape,
                _ => State::Osc,
            },
            State::OscEscape | State::StrEscape => State::Ground,
            State::Str => match c {
                '\x1b' => State::StrEscape,
                _ => State::Str,
            },
        };
    }

    fn control(&mut self, c: char) {
        match c {
            '\n' => self.newline(),
            '\r' => self.col = 0,
            '\x08' => self.col = self.col.saturating_sub(1),
            '\t' => self.col = (self.col / TAB_STOP + 1) * TAB_STOP,
            // BEL, NUL, FF, and the rest are ignored.
            _ => {}
        }
    }

    fn csi(&mut self, params: &str, fin: char) {
        if params.starts_with(['?', '>', '<', '=']) {
            return; // private modes (cursor visibility, etc.)
        }
        let nums: Vec<usize> = params
            .split([';', ':'])
            .map(|p| p.parse::<usize>().unwrap_or(0))
            .collect();
        let n = nums.first().copied().unwrap_or(0).max(1);
        let len = self.active().cells.len();
        match fin {
            'm' => self.sgr(&nums),
            'K' => {
                let col = self.col;
                let cells = &mut self.active_mut().cells;
                match nums.first().copied().unwrap_or(0) {
                    0 => cells.truncate(col),
                    1 => {
                        let end = (col + 1).min(cells.len());
                        cells[..end].fill(Cell::blank());
                    }
                    _ => cells.clear(),
                }
            }
            'C' => self.col += n,
            'D' => self.col = self.col.saturating_sub(n),
            'G' => self.col = n - 1,
            'P' => {
                // Delete characters at the cursor.
                if self.col < len {
                    let end = (self.col + n).min(len);
                    let col = self.col;
                    self.active_mut().cells.drain(col..end);
                }
            }
            '@' => {
                // Insert blank characters at the cursor.
                if self.col < len {
                    let col = self.col;
                    let cells = &mut self.active_mut().cells;
                    cells.splice(col..col, std::iter::repeat_n(Cell::blank(), n));
                }
            }
            'X' => {
                // Erase characters (replace with blanks) without moving.
                let end = (self.col + n).min(len);
                if self.col < end {
                    let col = self.col;
                    self.active_mut().cells[col..end].fill(Cell::blank());
                }
            }
            // Cursor addressing, screen erase, scrolling regions...: these only
            // make sense on a fixed screen. Ignoring them keeps the history.
            _ => {}
        }
    }

    fn sgr(&mut self, nums: &[usize]) {
        let mut i = 0;
        if nums.is_empty() {
            self.attr = Attr::PLAIN;
            return;
        }
        while i < nums.len() {
            let a = &mut self.attr;
            match nums[i] {
                0 => *a = Attr::PLAIN,
                1 => a.mods |= Modifier::BOLD,
                2 => a.mods |= Modifier::DIM,
                3 => a.mods |= Modifier::ITALIC,
                4 => a.mods |= Modifier::UNDERLINED,
                5 | 6 => a.mods |= Modifier::SLOW_BLINK,
                7 => a.mods |= Modifier::REVERSED,
                8 => a.mods |= Modifier::HIDDEN,
                9 => a.mods |= Modifier::CROSSED_OUT,
                21 | 22 => a.mods -= Modifier::BOLD | Modifier::DIM,
                23 => a.mods -= Modifier::ITALIC,
                24 => a.mods -= Modifier::UNDERLINED,
                25 => a.mods -= Modifier::SLOW_BLINK,
                27 => a.mods -= Modifier::REVERSED,
                28 => a.mods -= Modifier::HIDDEN,
                29 => a.mods -= Modifier::CROSSED_OUT,
                n @ 30..=37 => a.fg = Some(ansi_color(n - 30)),
                n @ 90..=97 => a.fg = Some(ansi_color(n - 90 + 8)),
                n @ 40..=47 => a.bg = Some(ansi_color(n - 40)),
                n @ 100..=107 => a.bg = Some(ansi_color(n - 100 + 8)),
                39 => a.fg = None,
                49 => a.bg = None,
                38 | 48 => {
                    let fg = nums[i] == 38;
                    let (color, used) = extended_color(&nums[i + 1..]);
                    if let Some(color) = color {
                        if fg {
                            a.fg = Some(color);
                        } else {
                            a.bg = Some(color);
                        }
                    }
                    i += used;
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn put_char(&mut self, c: char, attr: Attr) {
        if c.width().unwrap_or(0) == 0 {
            return; // combining / zero-width characters are not stored
        }
        if self.col >= MAX_LINE_CELLS {
            self.newline();
        }
        let col = self.col;
        let line = self.active_mut();
        if line.cells.is_empty() {
            line.time = Local::now();
        }
        if col >= line.cells.len() {
            line.cells.resize(col, Cell::blank());
            line.cells.push(Cell { ch: c, attr });
        } else {
            line.cells[col] = Cell { ch: c, attr };
        }
        self.col += 1;
    }

    fn newline(&mut self) {
        let done = self.lines.back().cloned().expect("active line");
        self.completed.push(done);
        self.lines.push_back(Line::new());
        self.col = 0;
        self.trim();
    }

    fn trim(&mut self) {
        while self.lines.len() > self.max_lines {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }

    fn active(&self) -> &Line {
        self.lines.back().expect("there is always an active line")
    }

    fn active_mut(&mut self) -> &mut Line {
        self.lines
            .back_mut()
            .expect("there is always an active line")
    }

    /// Echo locally typed text into the active line (not interpreted).
    pub fn echo(&mut self, text: &str) {
        for c in text.chars() {
            match c {
                '\n' => self.newline(),
                '\r' => {}
                '\x08' | '\x7f' => self.col = self.col.saturating_sub(1),
                '\t' => self.control('\t'),
                c if is_control(c) => {}
                c => self.put_char(c, Attr::LOCAL),
            }
        }
    }

    /// Add a message from slickom itself. It goes above the active line, so a
    /// partially received line (e.g. a shell prompt) stays where it is.
    pub fn system(&mut self, msg: &str) {
        self.insert_line(msg, Attr::SYSTEM);
    }

    /// Add a finished line of text above the active line.
    pub fn insert_line(&mut self, msg: &str, attr: Attr) {
        let mut line = Line::new();
        line.cells = msg
            .chars()
            .filter(|c| !is_control(*c))
            .map(|ch| Cell { ch, attr })
            .collect();
        let at = self.lines.len() - 1;
        self.lines.insert(at, line);
        self.trim();
    }

    pub fn clear(&mut self) {
        self.dropped += self.lines.len() as u64;
        self.lines.clear();
        self.lines.push_back(Line::new());
        self.col = 0;
    }

    pub fn take_completed(&mut self) -> Vec<Line> {
        std::mem::take(&mut self.completed)
    }

    // ----- geometry / view ----------------------------------------------

    pub fn first_id(&self) -> u64 {
        self.dropped
    }

    pub fn last_id(&self) -> u64 {
        self.dropped + self.lines.len() as u64 - 1
    }

    pub fn get(&self, id: u64) -> Option<&Line> {
        id.checked_sub(self.dropped)
            .and_then(|i| self.lines.get(i as usize))
    }

    /// Cursor column of the active line, in cells.
    pub fn cursor_col(&self) -> usize {
        self.col
    }

    fn rows_of(&self, id: u64, width: usize) -> usize {
        self.get(id).map_or(1, |l| wrap(&l.cells, width).len())
    }

    /// The last row of the last line.
    pub fn bottom(&self, width: usize) -> Pos {
        let id = self.last_id();
        Pos {
            line: id,
            row: self.rows_of(id, width) - 1,
        }
    }

    pub fn top(&self) -> Pos {
        Pos {
            line: self.first_id(),
            row: 0,
        }
    }

    /// Bring a stored position back into range (lines may have been dropped
    /// or the width may have changed since it was taken).
    pub fn clamp(&self, pos: Pos, width: usize) -> Pos {
        if pos.line < self.first_id() {
            return self.top();
        }
        if pos.line > self.last_id() {
            return self.bottom(width);
        }
        let rows = self.rows_of(pos.line, width);
        Pos {
            line: pos.line,
            row: pos.row.min(rows - 1),
        }
    }

    pub fn up(&self, pos: Pos, mut n: usize, width: usize) -> Pos {
        let mut p = self.clamp(pos, width);
        while n > 0 {
            if p.row > 0 {
                let k = n.min(p.row);
                p.row -= k;
                n -= k;
            } else if p.line > self.first_id() {
                p.line -= 1;
                p.row = self.rows_of(p.line, width) - 1;
                n -= 1;
            } else {
                break;
            }
        }
        p
    }

    pub fn down(&self, pos: Pos, mut n: usize, width: usize) -> Pos {
        let mut p = self.clamp(pos, width);
        while n > 0 {
            let rows = self.rows_of(p.line, width);
            if p.row + 1 < rows {
                let k = n.min(rows - 1 - p.row);
                p.row += k;
                n -= k;
            } else if p.line < self.last_id() {
                p.line += 1;
                p.row = 0;
                n -= 1;
            } else {
                break;
            }
        }
        p
    }

    /// The rows shown on a screen of `height` rows whose bottom row is
    /// `anchor` (or the end of the buffer). Returned top to bottom.
    pub fn visible(&self, anchor: Option<Pos>, width: usize, height: usize) -> Vec<RowRef> {
        if height == 0 {
            return Vec::new();
        }
        let a = anchor.map_or_else(|| self.bottom(width), |p| self.clamp(p, width));
        let row_refs = |id: u64| -> Vec<RowRef> {
            let cells = self.get(id).map_or(&[][..], |l| &l.cells[..]);
            wrap(cells, width)
                .into_iter()
                .enumerate()
                .map(|(i, (start, end))| RowRef {
                    line: id,
                    start,
                    end,
                    first: i == 0,
                })
                .collect()
        };

        // Walk upwards from the anchor.
        let mut out: Vec<RowRef> = Vec::with_capacity(height);
        let mut id = a.line;
        let rows = row_refs(id);
        out.extend(rows[..=a.row].iter().rev().take(height));
        while out.len() < height && id > self.first_id() {
            id -= 1;
            let need = height - out.len();
            out.extend(row_refs(id).into_iter().rev().take(need));
        }
        out.reverse();

        // Not enough history above (e.g. after a resize): fill downwards.
        let (mut id, mut start_row) = (a.line, a.row + 1);
        while out.len() < height {
            let rows = row_refs(id);
            let need = height - out.len();
            out.extend(rows.into_iter().skip(start_row).take(need));
            if id >= self.last_id() {
                break;
            }
            id += 1;
            start_row = 0;
        }
        out
    }
}

/// Split cells into rows of at most `width` display columns.
/// Always returns at least one row (an empty line is one empty row).
pub fn wrap(cells: &[Cell], width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let (mut start, mut w) = (0, 0);
    for (i, c) in cells.iter().enumerate() {
        let cw = c.width();
        if w + cw > width && i > start {
            rows.push((start, i));
            start = i;
            w = 0;
        }
        w += cw;
    }
    rows.push((start, cells.len()));
    rows
}

fn is_control(c: char) -> bool {
    (c as u32) < 0x20 || c == '\x7f' || ('\u{80}'..='\u{9f}').contains(&c)
}

fn utf8_len(lead: u8) -> Option<usize> {
    match lead {
        0xC2..=0xDF => Some(2),
        0xE0..=0xEF => Some(3),
        0xF0..=0xF4 => Some(4),
        _ => None,
    }
}

fn ansi_color(n: usize) -> Color {
    match n {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        _ => Color::White,
    }
}

/// Parse the arguments after SGR 38/48. Returns the colour and how many
/// parameters were consumed.
fn extended_color(rest: &[usize]) -> (Option<Color>, usize) {
    match rest.first() {
        Some(5) => match rest.get(1) {
            Some(&n) => (Some(Color::Indexed(n.min(255) as u8)), 2),
            None => (None, 1),
        },
        Some(2) if rest.len() >= 4 => {
            let c = |v: usize| v.min(255) as u8;
            (Some(Color::Rgb(c(rest[1]), c(rest[2]), c(rest[3]))), 4)
        }
        Some(_) => (None, 1),
        None => (None, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sb: &Scrollback) -> Vec<String> {
        (sb.first_id()..=sb.last_id())
            .map(|i| sb.get(i).unwrap().text())
            .collect()
    }

    fn screen(sb: &Scrollback, anchor: Option<Pos>, w: usize, h: usize) -> Vec<String> {
        sb.visible(anchor, w, h)
            .iter()
            .map(|r| {
                sb.get(r.line).unwrap().cells[r.start..r.end]
                    .iter()
                    .map(|c| c.ch)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn splits_lines_on_lf_and_crlf() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"one\r\ntwo\nthree");
        assert_eq!(texts(&sb), ["one", "two", "three"]);
    }

    #[test]
    fn carriage_return_overwrites() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"progress 10%\rprogress 99%\r\n");
        assert_eq!(texts(&sb), ["progress 99%", ""]);
    }

    #[test]
    fn backspace_and_erase_line() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"abcd\x08\x08\x1b[K");
        assert_eq!(texts(&sb), ["ab"]);
        sb.feed(b"\x1b[2Kxyz");
        assert_eq!(texts(&sb), ["  xyz"]);
    }

    #[test]
    fn shell_style_delete_and_insert() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"hello world\x1b[5D\x1b[1P");
        assert_eq!(texts(&sb), ["hello orld"]);
        sb.feed(b"\x1b[1@W");
        assert_eq!(texts(&sb), ["hello World"]);
    }

    #[test]
    fn sgr_colours_and_reset() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"\x1b[1;31mR\x1b[0mN\x1b[38;5;200mI\x1b[38;2;1;2;3mT");
        let l = sb.get(0).unwrap();
        assert_eq!(l.cells[0].attr.fg, Some(Color::Red));
        assert!(l.cells[0].attr.mods.contains(Modifier::BOLD));
        assert_eq!(l.cells[1].attr, Attr::PLAIN);
        assert_eq!(l.cells[2].attr.fg, Some(Color::Indexed(200)));
        assert_eq!(l.cells[3].attr.fg, Some(Color::Rgb(1, 2, 3)));
    }

    #[test]
    fn strips_unknown_sequences() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"\x1b[2J\x1b[H\x1b[?25l\x1b]0;title\x07\x1b(Bok\x1bPdcs\x1b\\!");
        assert_eq!(texts(&sb), ["ok!"]);
    }

    #[test]
    fn utf8_split_across_reads() {
        let mut sb = Scrollback::new(100);
        let bytes = "čšž €".as_bytes();
        for b in bytes {
            sb.feed(&[*b]);
        }
        assert_eq!(texts(&sb), ["čšž €"]);
        sb.feed(&[0xff, b'a', 0xc3, b'b']);
        assert_eq!(texts(&sb), ["čšž €\u{fffd}a\u{fffd}b"]);
    }

    #[test]
    fn keeps_max_lines() {
        let mut sb = Scrollback::new(3);
        sb.feed(b"1\n2\n3\n4\n5");
        assert_eq!(texts(&sb), ["3", "4", "5"]);
        assert_eq!(sb.first_id(), 2);
    }

    #[test]
    fn system_messages_go_above_partial_line() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"boot\nlogin: ");
        sb.system("*** connected");
        sb.feed(b"root");
        assert_eq!(texts(&sb), ["boot", "*** connected", "login: root"]);
    }

    #[test]
    fn resize_rewraps_without_losing_text() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"0123456789abcdefghij\nshort\n");
        // Narrow: the long line wraps over three rows.
        assert_eq!(
            screen(&sb, None, 8, 5),
            ["01234567", "89abcdef", "ghij", "short", ""]
        );
        // Wide again: everything is back on one row each.
        assert_eq!(
            screen(&sb, None, 40, 3),
            ["0123456789abcdefghij", "short", ""]
        );
    }

    #[test]
    fn wide_chars_wrap_by_display_width() {
        let rows = wrap(
            &"日本語ab"
                .chars()
                .map(|ch| Cell {
                    ch,
                    attr: Attr::PLAIN,
                })
                .collect::<Vec<_>>(),
            5,
        );
        assert_eq!(rows, [(0, 2), (2, 5)]);
    }

    #[test]
    fn anchored_view_is_stable_while_data_arrives() {
        let mut sb = Scrollback::new(100);
        for i in 0..20 {
            sb.feed(format!("line {i}\n").as_bytes());
        }
        let anchor = sb.up(sb.bottom(80), 5, 80);
        let before = screen(&sb, Some(anchor), 80, 3);
        sb.feed(b"more\nand more\n");
        assert_eq!(screen(&sb, Some(anchor), 80, 3), before);
        assert_eq!(before, ["line 13", "line 14", "line 15"]);
    }

    #[test]
    fn view_fills_downwards_near_top() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"a\nb\nc\nd\ne");
        assert_eq!(screen(&sb, Some(sb.top()), 80, 3), ["a", "b", "c"]);
    }

    #[test]
    fn local_echo_is_styled() {
        let mut sb = Scrollback::new(100);
        sb.feed(b"> ");
        sb.echo("ls\n");
        assert_eq!(texts(&sb), ["> ls", ""]);
        assert_eq!(sb.get(0).unwrap().cells[2].attr, Attr::LOCAL);
    }
}
